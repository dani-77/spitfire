//! Built-in screenshots, as Niri has them: `spitfirectl screenshot screen |
//! window | region` captures the output, the focused window, or a region
//! picked on screen, saves a PNG to `~/Pictures/Screenshots` (or a given
//! path), puts it on the clipboard, and answers with the file's path — no
//! grim, slurp or wl-copy involved.
//!
//! The flow:
//!
//! 1. `request_screenshot` (from the IPC) turns the request into a [`Job`]
//!    for one output, or, for `region`, first opens the selection overlay
//!    ([`RegionSelect`]): the output dims, a drag draws the rectangle, and
//!    releasing the button (or Enter) takes it; Escape cancels.
//! 2. The render loop picks the job up in `crate::screencopy`'s
//!    `service_pending_captures`, which already renders an output offscreen
//!    for screencopy clients, and hands back the output's pixels.
//! 3. [`SpitfireState::finish_screenshots`] crops them, and a thread encodes
//!    and writes the PNG, so the compositor never waits on it.
//! 4. Back on the event loop the PNG becomes the clipboard selection and
//!    the IPC client gets the path (the connection was kept open until
//!    then).

use std::{
    io::Write,
    os::unix::net::UnixStream,
    path::PathBuf,
    sync::{Arc, Mutex},
};

use smithay::{
    backend::renderer::{element::Kind, Color32F, ImportAll, ImportMem, Renderer},
    input::pointer::CursorImageStatus,
    output::Output,
    reexports::calloop::channel,
    utils::{Logical, Physical, Point, Rectangle, Scale, Size, Transform},
    wayland::selection::data_device::set_data_device_selection,
};
use spitfire_ipc::Response;
use tracing::{info, warn};

use crate::{
    focus::KeyboardFocusTarget,
    render::{CustomRenderElements, RectCache},
    shell::WindowElement,
    state::{Backend, SpitfireState},
};

/// What a screenshot request asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShotKind {
    Screen,
    Window,
    Region,
}

impl ShotKind {
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "screen" | "output" => Some(ShotKind::Screen),
            "window" => Some(ShotKind::Window),
            "region" | "selection" | "area" => Some(ShotKind::Region),
            _ => None,
        }
    }
}

/// One screenshot waiting for the render loop: `output`'s pixels, cropped
/// to `region` (output-local logical coordinates) if given.
pub struct Job {
    pub output: Output,
    pub region: Option<Rectangle<i32, Logical>>,
    pub pointer: bool,
    path: PathBuf,
    reply: Option<UnixStream>,
}

/// An output's pixels, rendered for a [`Job`]: BGRA (`Argb8888` in memory),
/// `size` physical pixels, as the output is transformed on screen.
pub struct Captured {
    pub job: Job,
    pub result: Result<(Vec<u8>, Size<i32, Physical>), String>,
}

/// The region selection overlay, while the user picks a rectangle.
pub struct RegionSelect {
    output: Output,
    anchor: Option<Point<f64, Logical>>,
    current: Point<f64, Logical>,
    pointer: bool,
    path: PathBuf,
    reply: Option<UnixStream>,
}

impl RegionSelect {
    /// The selected rectangle, in global logical coordinates.
    fn rect(&self) -> Option<Rectangle<i32, Logical>> {
        let anchor = self.anchor?;
        let (x0, x1) = (anchor.x.min(self.current.x), anchor.x.max(self.current.x));
        let (y0, y1) = (anchor.y.min(self.current.y), anchor.y.max(self.current.y));
        let rect = Rectangle::<f64, Logical>::new((x0, y0).into(), (x1 - x0, y1 - y0).into());
        let rect = rect.to_i32_round();
        (rect.size.w > 0 && rect.size.h > 0).then_some(rect)
    }
}

/// A finished screenshot, back from the encoding thread.
struct Done {
    path: PathBuf,
    png: Result<Arc<[u8]>, String>,
    reply: Option<UnixStream>,
}

/// Screenshot state kept in `SpitfireState`.
#[derive(Default)]
pub struct ScreenshotState {
    pub select: Option<RegionSelect>,
    rects: Mutex<RectCache>,
    done: Option<channel::Sender<Done>>,
}

impl std::fmt::Debug for ScreenshotState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScreenshotState")
            .field("selecting", &self.select.is_some())
            .finish_non_exhaustive()
    }
}

/// The user's pictures folder, from `XDG_PICTURES_DIR` in
/// `user-dirs.dirs` (localized, e.g. `~/Imagens`), else `~/Pictures`.
fn pictures_dir() -> PathBuf {
    let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_else(|| "/".into()));
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home.join(".config"));
    let from_file = std::fs::read_to_string(config.join("user-dirs.dirs"))
        .ok()
        .and_then(|text| {
            text.lines().find_map(|line| {
                let value = line.trim().strip_prefix("XDG_PICTURES_DIR=")?;
                let value = value.trim_matches('"');
                let path = match value.strip_prefix("$HOME") {
                    Some(rest) => home.join(rest.trim_start_matches('/')),
                    None => PathBuf::from(value),
                };
                // "$HOME/" alone means the feature is off for this folder.
                (path.is_absolute() && path != home).then_some(path)
            })
        });
    from_file.unwrap_or_else(|| home.join("Pictures"))
}

/// `<pictures>/Screenshots/Screenshot from 2026-11-30 01-02-03.png`, named
/// as Niri names them, in the user's (localized) pictures folder.
fn default_path() -> PathBuf {
    let dir = pictures_dir().join("Screenshots");
    // SAFETY: plain libc calls on values we own; localtime_r is reentrant.
    let stamp = unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&now, &mut tm);
        format!(
            "{:04}-{:02}-{:02} {:02}-{:02}-{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec
        )
    };
    dir.join(format!("Screenshot from {stamp}.png"))
}

fn reply(stream: Option<UnixStream>, response: Response) {
    if let Some(mut stream) = stream {
        if let Err(err) = spitfire_ipc::write_message(&mut stream, &response) {
            warn!(%err, "screenshot: could not answer the IPC client");
        }
    }
}

impl<BackendData: Backend + 'static> SpitfireState<BackendData> {
    /// Starts a screenshot; `reply` (the IPC connection) gets the file's
    /// path, or an error, once it's done.
    pub fn request_screenshot(
        &mut self,
        kind: ShotKind,
        pointer: bool,
        path: Option<String>,
        reply_to: Option<UnixStream>,
    ) {
        if self.locked {
            reply(reply_to, Response::err("the session is locked"));
            return;
        }
        if self.screenshot_state.select.is_some() {
            reply(
                reply_to,
                Response::err("a region is already being selected"),
            );
            return;
        }
        let path = path.map(PathBuf::from).unwrap_or_else(default_path);
        let location = self.pointer.current_location();
        let Some(output) = self
            .space
            .output_under(location)
            .next()
            .or_else(|| self.space.outputs().next())
            .cloned()
        else {
            reply(reply_to, Response::err("no output"));
            return;
        };
        let output_loc = self
            .space
            .output_geometry(&output)
            .map(|g| g.loc)
            .unwrap_or_default();

        match kind {
            ShotKind::Screen => self.queue_screenshot(Job {
                output,
                region: None,
                pointer,
                path,
                reply: reply_to,
            }),
            ShotKind::Window => {
                let focused = match self.seat.get_keyboard().and_then(|kb| kb.current_focus()) {
                    Some(KeyboardFocusTarget::Window(w)) => Some(WindowElement(w)),
                    _ => None,
                };
                let Some(geometry) = focused.and_then(|w| self.space.element_geometry(&w)) else {
                    reply(reply_to, Response::err("no focused window"));
                    return;
                };
                let output = self
                    .space
                    .outputs()
                    .find(|o| {
                        self.space
                            .output_geometry(o)
                            .is_some_and(|g| g.overlaps(geometry))
                    })
                    .cloned()
                    .unwrap_or(output);
                let output_loc = self
                    .space
                    .output_geometry(&output)
                    .map(|g| g.loc)
                    .unwrap_or_default();
                self.queue_screenshot(Job {
                    output,
                    region: Some(Rectangle::new(geometry.loc - output_loc, geometry.size)),
                    pointer,
                    path,
                    reply: reply_to,
                });
            }
            ShotKind::Region => {
                let _ = output_loc;
                self.screenshot_state.select = Some(RegionSelect {
                    output,
                    anchor: None,
                    current: location,
                    pointer,
                    path,
                    reply: reply_to,
                });
                self.cursor_status =
                    CursorImageStatus::Named(smithay::input::pointer::CursorIcon::Crosshair);
                self.redraw_all_outputs();
            }
        }
    }

    fn queue_screenshot(&mut self, job: Job) {
        self.screencopy_state.screenshot_jobs.push(job);
        self.redraw_all_outputs();
    }

    fn redraw_all_outputs(&mut self) {
        let outputs: Vec<Output> = self.space.outputs().cloned().collect();
        for output in outputs {
            self.backend_data.reset_buffers(&output);
        }
    }

    /// Whether the region selection overlay is up: pointer and keyboard
    /// input go to it.
    pub fn selecting_region(&self) -> bool {
        self.screenshot_state.select.is_some()
    }

    /// Pointer moved while selecting: follow it.
    pub fn region_select_motion(&mut self, location: Point<f64, Logical>) {
        if let Some(select) = self.screenshot_state.select.as_mut() {
            select.current = location;
        }
    }

    /// A button while selecting: press starts the rectangle, release takes
    /// it (or, for a click with no drag, keeps waiting).
    pub fn region_select_button(&mut self, pressed: bool) {
        let location = self.pointer.current_location();
        let Some(select) = self.screenshot_state.select.as_mut() else {
            return;
        };
        select.current = location;
        if pressed {
            select.anchor = Some(location);
        } else if select.rect().is_some() {
            self.region_select_finish(true);
        } else {
            select.anchor = None;
        }
    }

    /// Enter (`take`) or Escape (cancel).
    pub fn region_select_finish(&mut self, take: bool) {
        let Some(select) = self.screenshot_state.select.take() else {
            return;
        };
        self.cursor_status = CursorImageStatus::default_named();
        self.redraw_all_outputs();
        let rect = select.rect().filter(|_| take);
        let Some(rect) = rect else {
            reply(select.reply, Response::err("cancelled"));
            return;
        };
        let output_loc = self
            .space
            .output_geometry(&select.output)
            .map(|g| g.loc)
            .unwrap_or_default();
        self.queue_screenshot(Job {
            output: select.output,
            region: Some(Rectangle::new(rect.loc - output_loc, rect.size)),
            pointer: select.pointer,
            path: select.path,
            reply: select.reply,
        });
    }

    /// The selection overlay for `output`: the output dimmed outside the
    /// selected rectangle, which gets a thin white frame. Empty when not
    /// selecting.
    pub fn region_select_elements<R>(
        &self,
        output: &Output,
        scale: Scale<f64>,
    ) -> Vec<CustomRenderElements<R>>
    where
        R: Renderer + ImportAll + ImportMem,
        R::TextureId: Clone + 'static,
    {
        let Some(select) = self.screenshot_state.select.as_ref() else {
            return Vec::new();
        };
        if &select.output != output {
            return Vec::new();
        }
        let Some(output_geo) = self.space.output_geometry(output) else {
            return Vec::new();
        };
        let dim = Color32F::new(0.0, 0.0, 0.0, 0.45);
        let frame = Color32F::new(0.9, 0.9, 0.9, 0.9);
        let whole: Rectangle<i32, Logical> = Rectangle::from_size(output_geo.size);
        let mut pieces: Vec<(Rectangle<i32, Logical>, Color32F)> = Vec::new();
        match select.rect() {
            Some(rect) => {
                let rect = Rectangle::new(rect.loc - output_geo.loc, rect.size);
                for part in whole.subtract_rect(rect) {
                    pieces.push((part, dim));
                }
                let (x, y, w, h) = (rect.loc.x, rect.loc.y, rect.size.w, rect.size.h);
                pieces.push((
                    Rectangle::new((x - 1, y - 1).into(), (w + 2, 1).into()),
                    frame,
                ));
                pieces.push((
                    Rectangle::new((x - 1, y + h).into(), (w + 2, 1).into()),
                    frame,
                ));
                pieces.push((Rectangle::new((x - 1, y).into(), (1, h).into()), frame));
                pieces.push((Rectangle::new((x + w, y).into(), (1, h).into()), frame));
            }
            None => pieces.push((whole, dim)),
        }
        let mut rects = self.screenshot_state.rects.lock().unwrap();
        let elements = pieces
            .into_iter()
            .filter(|(r, _)| r.size.w > 0 && r.size.h > 0)
            .map(|(r, color)| {
                let buffer = rects.next(r.size, color);
                CustomRenderElements::Solid(
                    smithay::backend::renderer::element::solid::SolidColorRenderElement::from_buffer(
                        buffer,
                        r.loc.to_f64().to_physical(scale).to_i32_round(),
                        scale,
                        1.0,
                        Kind::Unspecified,
                    ),
                )
            })
            .collect();
        rects.finish_frame();
        elements
    }

    /// Takes the outputs' pixels the render loop captured, and hands each
    /// to a thread that crops, encodes and saves it. Call once per loop
    /// iteration.
    pub fn finish_screenshots(&mut self) {
        if self.screencopy_state.screenshot_frames.is_empty() {
            return;
        }
        let sender = match &self.screenshot_state.done {
            Some(sender) => sender.clone(),
            None => {
                let (sender, receiver) = channel::channel::<Done>();
                let inserted = self.handle.insert_source(receiver, |event, _, state| {
                    if let channel::Event::Msg(done) = event {
                        state.screenshot_done(done);
                    }
                });
                if let Err(err) = inserted {
                    warn!(%err, "screenshot: could not watch the encoding threads");
                    return;
                }
                self.screenshot_state.done = Some(sender.clone());
                sender
            }
        };
        for captured in std::mem::take(&mut self.screencopy_state.screenshot_frames) {
            let Captured { job, result } = captured;
            let scale = job.output.current_scale().fractional_scale();
            let transform = job.output.current_transform();
            let sender = sender.clone();
            std::thread::spawn(move || {
                let png = result.and_then(|(bytes, size)| {
                    encode(&bytes, size, transform, scale, job.region).and_then(|png| {
                        if let Some(dir) = job.path.parent() {
                            std::fs::create_dir_all(dir)
                                .map_err(|err| format!("{}: {err}", dir.display()))?;
                        }
                        std::fs::File::create(&job.path)
                            .and_then(|mut file| file.write_all(&png))
                            .map_err(|err| format!("{}: {err}", job.path.display()))?;
                        Ok(Arc::<[u8]>::from(png))
                    })
                });
                let _ = sender.send(Done {
                    path: job.path,
                    png,
                    reply: job.reply,
                });
            });
        }
    }

    fn screenshot_done(&mut self, done: Done) {
        match done.png {
            Ok(png) => {
                info!(path = %done.path.display(), "Screenshot saved");
                set_data_device_selection(
                    &self.display_handle,
                    &self.seat,
                    vec!["image/png".to_string()],
                    Some(png),
                );
                reply(
                    done.reply,
                    Response::ok_data(serde_json::json!({ "path": done.path })),
                );
            }
            Err(err) => {
                warn!(%err, "Screenshot failed");
                reply(done.reply, Response::err(err));
            }
        }
    }
}

/// Crops `bytes` (BGRA, `size` physical pixels as rendered with
/// `transform`) to `region` (output-local logical, at `scale`) and encodes
/// it as PNG.
fn encode(
    bytes: &[u8],
    size: Size<i32, Physical>,
    transform: Transform,
    scale: f64,
    region: Option<Rectangle<i32, Logical>>,
) -> Result<Vec<u8>, String> {
    let (w, h) = (size.w.max(0) as usize, size.h.max(0) as usize);
    if bytes.len() < w * h * 4 {
        return Err("captured image is too small".into());
    }
    // The offscreen render keeps the output's transform; undo the one the
    // nested window uses (a vertical flip) so the file reads upright.
    let flipped = transform == Transform::Flipped180;
    let pixel = |x: usize, y: usize| {
        let y = if flipped { h - 1 - y } else { y };
        let i = (y * w + x) * 4;
        [bytes[i + 2], bytes[i + 1], bytes[i], bytes[i + 3]]
    };
    let rect = match region {
        Some(r) => {
            let x0 = ((r.loc.x as f64) * scale).round().max(0.0) as usize;
            let y0 = ((r.loc.y as f64) * scale).round().max(0.0) as usize;
            let x1 = (((r.loc.x + r.size.w) as f64) * scale).round().max(0.0) as usize;
            let y1 = (((r.loc.y + r.size.h) as f64) * scale).round().max(0.0) as usize;
            (x0.min(w), y0.min(h), x1.min(w), y1.min(h))
        }
        None => (0, 0, w, h),
    };
    let (x0, y0, x1, y1) = rect;
    if x1 <= x0 || y1 <= y0 {
        return Err("the region is outside the output".into());
    }
    let (cw, ch) = (x1 - x0, y1 - y0);
    let mut rgba = Vec::with_capacity(cw * ch * 4);
    for y in y0..y1 {
        for x in x0..x1 {
            rgba.extend_from_slice(&pixel(x, y));
        }
    }
    let mut png = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut png, cw as u32, ch as u32);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        let mut writer = encoder.write_header().map_err(|err| err.to_string())?;
        writer
            .write_image_data(&rgba)
            .map_err(|err| err.to_string())?;
    }
    Ok(png)
}
