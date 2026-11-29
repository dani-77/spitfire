//! `spitfire.rule({ blur = true })` — a frosted-glass backdrop rendered
//! right behind a window's own content, so a window with real per-pixel
//! alpha in its own buffer (a terminal with `background_opacity`/`opacity`
//! set, a launcher like rofi/wofi) shows a blurred version of whatever's
//! behind it through the translucent parts, instead of the sharp original.
//!
//! wasp gets this "for free" from SceneFX, a drop-in wlroots scene-graph
//! replacement (see the roadmap this item comes from). spitfire has no such
//! layer — this is a hand-rolled two-pass separable GLES Gaussian blur,
//! wired into `render::output_elements`'s existing per-window loop rather
//! than a scene-graph feature. Real screen only for now: `screencopy.rs`/
//! `ext_screencopy.rs` don't call into this module, so a capture currently
//! shows a `blur = true` window as if the rule weren't set (a known,
//! documented gap, not a bug — reproducing this for captures too would mean
//! computing a second backdrop during every capture, which none of the
//! existing capture call sites do today for anything render-cost-shaped
//! like this).
//!
//! ## Pipeline, once per frame a `blur = true` window is visible
//!
//! 1. [`blur_windows_for_output`] — which of this output's windows actually
//!    need a backdrop this frame (rule match, alive, mapped, not the
//!    fullscreen surface). Empty is the overwhelmingly common case (nobody
//!    using `blur`, or nothing currently blurred is on screen) and short-
//!    circuits everything below — no GL work at all when it is.
//! 2. Caller re-invokes `render::output_elements` with those windows passed
//!    as `hidden_windows` — same trick `crate::screencopy` already uses for
//!    `hide_from_capture`, just aimed the other way (excluding only the
//!    windows *about to get* a blur backdrop, keeping every other window,
//!    border, and layer-shell surface in the list) — producing the exact
//!    element set that should show up blurred behind them.
//! 3. [`capture_backdrop`] renders that element list into an offscreen
//!    `GlesTexture` the size of the whole output — generic over the
//!    backend's own renderer type (`R`, `GlesRenderer` for winit,
//!    `UdevRenderer` for udev), reusing the exact `Offscreen<GlesTexture>`+
//!    `Bind<GlesTexture>` pattern `crate::screencopy`'s own offscreen
//!    captures already rely on, for the same reason (see that module's
//!    `service_pending_captures` doc comment on why the target is always a
//!    concrete `GlesTexture`, never `R::TextureId` itself).
//! 4. [`blur_backdrops`] does the actual shader work — for each window,
//!    crop the backdrop texture to that window's own on-screen rect (with
//!    natural bleed from neighboring background, sampled straight out of
//!    the full backdrop texture, not clamped to the window's own edges —
//!    see its own doc comment), then two GLES passes (horizontal, then
//!    vertical) of a separable Gaussian, and reads the result back to a
//!    `MemoryRenderBuffer` per window.
//! 5. Caller re-invokes `render::output_elements` a *second* time, this
//!    time for real (no `hidden_windows`), passing the `Vec<BlurBackdrop>`
//!    from step 4 as its new `blur_backdrops` param — the per-window loop
//!    there pushes each one as a plain `MemoryRenderBufferRenderElement`
//!    immediately behind that window's own content (see that fn's own
//!    comment for the exact push-order reasoning).
//! 6. Caller forces a full redraw for that same real frame (winit.rs:
//!    `age = 0` passed to `render_output` instead of the real buffer age;
//!    udev.rs: see the known-gap note left where it *would* call
//!    `DrmCompositor::reset_buffer_ages`). Found the hard way, live: a
//!    brand-new `MemoryRenderBuffer` (a brand-new `Id`) every frame, at a
//!    screen position that hasn't necessarily moved, isn't on its own
//!    enough to guarantee the region actually gets repainted rather than
//!    left showing whatever the *previous* frame had there — the window's
//!    own real alpha blending was compositing correctly, just against
//!    stale (pre-blur, sharp) framebuffer content instead of this frame's
//!    backdrop. `buffer_age()`-based partial redraw has no way to know a
//!    *content* change happened here that should count as damage, only
//!    that some element's identity changed.
//!
//! Step 3's shader work needs `GlesRenderer`'s own inherent methods
//! (`compile_custom_texture_shader`, `render_texture_from_to` with a custom
//! program) — none of that exists on the generic `Renderer`/`Frame` traits,
//! so unlike steps 2/3 this genuinely can't stay generic over `R`. For
//! winit `R` already *is* `GlesRenderer`, nothing to convert. For udev `R`
//! is `MultiRenderer`, which has its own `AsMut<GlesRenderer>` (used to
//! reach the real per-GPU renderer for exactly this kind of thing) — but
//! plain `GlesRenderer` has no `impl AsMut<GlesRenderer> for GlesRenderer`
//! to lean on for the winit case (`render::CornerMaskCache`'s doc comment
//! hit this same gap first, choosing a CPU-rasterized buffer instead of a
//! GLES shader for exactly this reason). Blur can't dodge needing the real
//! shader entry points the way border corners did, so each backend's own
//! render loop is expected to get `&mut GlesRenderer` however it can
//! (winit.rs: already has it; udev.rs: `renderer.as_mut()`) and call
//! [`blur_backdrops`] with that directly, rather than this module trying to
//! abstract the difference away itself.
//!
//! **Real hardware (`--udev`)**: confirmed working live on the user's own
//! real single-GPU session the same day this landed — genuine blur, not
//! just the opaque-backdrop bug from before the second fix above. The
//! `--winit`-side stale-framebuffer fix (`age = 0`) still has no `--udev`
//! equivalent wired up (see `udev.rs`'s own doc comment, right where the
//! call would go, for the reachability gap), so
//! this is "hasn't been observed to matter in one real session", not a
//! structural guarantee. The multi-GPU case specifically remains
//! unverified either way: whether `MultiRenderer`'s `Offscreen<
//! GlesTexture>` (used for the whole-output backdrop capture) and its
//! `AsMut<GlesRenderer>` (used for the shader passes) resolve to the
//! *same* GPU context, so a `GlesTexture` made via one is safely sampled
//! from the other — true on single-GPU by construction, untested on real
//! multi-GPU.

use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            damage::OutputDamageTracker,
            element::memory::MemoryRenderBuffer,
            gles::{
                GlesError, GlesRenderer, GlesTexProgram, GlesTexture, Uniform, UniformName,
                UniformType,
            },
            Bind, Color32F, ImportAll, ImportMem, Offscreen, Renderer,
        },
    },
    desktop::{layer_map_for_output, space::Space},
    output::Output,
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{Buffer as BufferCoord, IsAlive, Physical, Rectangle, Scale, Size, Transform},
    wayland::{
        background_effect::BackgroundEffectSurfaceCachedState,
        compositor::{with_states, RectangleKind, RegionAttributes},
        shell::wlr_layer::Layer,
    },
};

use crate::{
    render::OutputRenderElements,
    shell::{FullscreenSurface, WindowElement, WindowRenderElement},
};
use spitfire_config::WindowRule;

/// `//_DEFINES_` is smithay's own placeholder line — `GlesRenderer::
/// compile_custom_texture_shader` replaces it with the real `#define`s for
/// the `EXTERNAL`/`NO_ALPHA`/`DEBUG_FLAGS` variants it compiles from this
/// one source (see that fn's own doc comment). `blur_step` is the one
/// uniform this shader adds beyond the standard `tex`/`alpha`/`v_coords`
/// every custom texture shader gets for free — a texture-space UV offset
/// *per tap*, already carrying both the blur radius and which axis this
/// pass runs along (see `blur_backdrops`'s horizontal/vertical calls). The
/// Gaussian weight itself is computed in-shader from a fixed sigma tied to
/// the (also fixed) 15-tap spread, not from a `radius` uniform — spreading
/// `blur_step` further apart already widens the effective blur without the
/// shader needing to know the pixel radius at all.
const BLUR_FRAG_SHADER: &str = r#"
#version 100

//_DEFINES_

#if defined(EXTERNAL)
#extension GL_OES_EGL_image_external : require
#endif

precision mediump float;
#if defined(EXTERNAL)
uniform samplerExternalOES tex;
#else
uniform sampler2D tex;
#endif

uniform float alpha;
uniform vec2 blur_step;
varying vec2 v_coords;

void main() {
    vec4 sum = vec4(0.0);
    float wsum = 0.0;
    for (int i = 0; i < 15; i++) {
        float x = float(i) - 7.0;
        // sigma == 3.0 (2*sigma^2 == 18.0) — a fixed shape across the fixed
        // 15-tap spread; `blur_step`'s own magnitude is what actually
        // controls how wide the blur reads on screen.
        float w = exp(-(x * x) / 18.0);
        vec4 s = texture2D(tex, v_coords + blur_step * x);
#if defined(NO_ALPHA)
        s = vec4(s.rgb, 1.0);
#endif
        sum += s * w;
        wsum += w;
    }
    gl_FragColor = (sum / wsum) * alpha;
}
"#;

/// Compiled once per `GlesRenderer` context and reused every frame after —
/// see `ensure_program`. Lives on `SpitfireState` (both backends): for
/// winit that's one persistent context for the whole session; for udev it
/// rides along with whichever GPU `AsMut<GlesRenderer>` keeps resolving to
/// (see this module's own doc comment for the untested-on-real-multi-GPU
/// caveat). If the context is ever lost and recreated from under a cached
/// program handle, the failure mode is the same class of already-known,
/// already-tracked risk as `egl-context-loss-second-offscreen-capture` —
/// not something this module tries to detect or recover from itself.
#[derive(Debug, Default)]
pub struct BlurState {
    program: Option<GlesTexProgram>,
}

fn ensure_program<'a>(
    gles: &mut GlesRenderer,
    state: &'a mut BlurState,
) -> Result<&'a GlesTexProgram, GlesError> {
    if state.program.is_none() {
        let program = gles.compile_custom_texture_shader(
            BLUR_FRAG_SHADER,
            &[UniformName::new("blur_step", UniformType::_2f)],
        )?;
        state.program = Some(program);
    }
    Ok(state.program.as_ref().expect("just set above"))
}

/// One window's blurred backdrop, ready to feed straight into
/// `render::output_elements`'s `blur_backdrops` param. `physical_loc`/
/// `logical_size` describe where and how big to draw `buffer` — `buffer`'s
/// own raw pixel dimensions are physical (device) pixels (see
/// `blur_backdrops`), so `logical_size` is passed to
/// `MemoryRenderBufferRenderElement::from_buffer`'s `size` override rather
/// than left to that fn's own scale-1 default, which would otherwise
/// double-apply the output scale on top of pixels that already have it
/// baked in.
pub struct BlurBackdrop {
    pub target: BlurTarget,
    pub buffer: MemoryRenderBuffer,
    pub physical_loc: smithay::utils::Point<i32, Physical>,
    pub logical_size: Size<i32, smithay::utils::Logical>,
}

/// What a [`BlurBackdrop`] is drawn behind: a window with a
/// `spitfire.rule({ blur = true })`, or a layer-shell surface that asked
/// for blur through `ext-background-effect-v1` (see the layer section at
/// the end of this module).
#[derive(Debug, Clone, PartialEq)]
pub enum BlurTarget {
    Window(WindowElement),
    Layer(WlSurface),
}

/// Which of `output`'s windows currently need a blur backdrop this frame —
/// `spitfire.rule({ blur = true })` matches that are alive, actually mapped
/// on `output`'s space, and not the one window rendered by output_elements'
/// separate fullscreen branch (which bypasses the per-window loop
/// `blur_backdrops` elements get pushed into entirely, so a backdrop
/// computed for it would just be wasted GL work — same reasoning
/// `hide_from_capture` doesn't special-case fullscreen either, except here
/// it actually matters for cost, not just correctness).
///
/// Empty in the common case (no `blur = true` rule, or nothing currently
/// matching one is on screen) — every caller treats that as "skip the rest
/// of this module's pipeline entirely, zero extra GL work", which is the
/// whole reason this exists as its own cheap up-front check.
pub fn blur_windows_for_output(
    rules: &[WindowRule],
    space: &Space<WindowElement>,
    output: &Output,
) -> Vec<WindowElement> {
    if output
        .user_data()
        .get::<FullscreenSurface>()
        .and_then(|f| f.mapped_window(space))
        .is_some()
    {
        return Vec::new();
    }
    space
        .elements_for_output(output)
        .filter(|window| {
            rules
                .iter()
                .any(|rule| rule.blur && rule.matches(window.app_id().as_deref()))
        })
        .cloned()
        .collect()
}

/// Syncs every window on `output` (not just `blur_windows`) with whether
/// it's currently one of them — `WindowElement::render_elements` reads
/// this back (`WindowState::blur`, shell/ssd.rs) to decide whether to skip
/// its own opaque backdrop. Has to touch every window, not just the ones
/// currently in `blur_windows`: a window that *was* blurred and lost the
/// rule (`spitfire.reload()` editing it out) needs its flag cleared back
/// to `false`, or it would keep skipping its backdrop — showing raw
/// desktop through its own translucency again — forever after, the exact
/// bug `WindowState::backdrop` exists to prevent in the first place.
/// Called once per frame, right before building this frame's real render
/// elements — cheap even at `blur_windows` empty (a handful of `bool`
/// writes, no GL work), so unlike the rest of this module's pipeline it's
/// not worth gating behind an early return.
///
/// Also syncs `WindowState::no_backdrop` from `spitfire.rule({ backdrop =
/// false })`, read in the same place for the same reason.
pub fn sync_blur_flags(
    rules: &[WindowRule],
    space: &Space<WindowElement>,
    output: &Output,
    blur_windows: &[WindowElement],
) {
    for window in space.elements_for_output(output) {
        let no_backdrop = {
            let app_id = window.app_id();
            rules
                .iter()
                .any(|rule| rule.no_backdrop && rule.matches(app_id.as_deref()))
        };
        let mut state = window.decoration_state();
        state.blur = blur_windows.contains(window);
        state.no_backdrop = no_backdrop;
    }
}

/// Renders `elements` (the whole output, minus whichever windows are about
/// to get a blur backdrop — see this module's own doc comment, step 2) into
/// an offscreen `GlesTexture` the size of `output`'s own mode, and hands
/// back the texture plus its physical size. `None` on any failure (no
/// current mode, GL error) — callers treat that the same as "no blur
/// windows this frame": skip the rest of the pipeline for this frame rather
/// than propagate an error up through the real render path over what's
/// fundamentally an optional visual extra.
///
/// Generic over `R` exactly like `crate::screencopy::render_and_copy` —
/// the offscreen *target* is a fixed concrete `GlesTexture` (`Offscreen<
/// GlesTexture>`/`Bind<GlesTexture>`, implemented by `MultiRenderer` too,
/// not just `GlesRenderer` directly) so this works unchanged on both
/// backends, while `elements` stays typed by `R::TextureId` so each
/// window's real client buffer gets imported correctly for whichever GPU
/// `R` actually is.
pub fn capture_backdrop<R>(
    renderer: &mut R,
    output: &Output,
    elements: &[OutputRenderElements<R, WindowRenderElement<R>>],
    scale: Scale<f64>,
) -> Option<(GlesTexture, Size<i32, Physical>)>
where
    R: Renderer
        + ImportAll
        + ImportMem
        + crate::clip::ClipRenderer
        + Offscreen<GlesTexture>
        + Bind<GlesTexture>,
    R::TextureId: Send + Clone + 'static,
{
    let mode = output.current_mode()?;
    let size: Size<i32, Physical> = mode.size;
    let texture_size: Size<i32, BufferCoord> = (size.w, size.h).into();

    let mut texture = renderer
        .create_buffer(Fourcc::Argb8888, texture_size)
        .ok()?;
    let mut target = renderer.bind(&mut texture).ok()?;

    let mut damage_tracker = OutputDamageTracker::new(size, scale, Transform::Normal);
    damage_tracker
        .render_output(
            renderer,
            &mut target,
            0,
            elements,
            crate::drawing::CLEAR_COLOR,
        )
        .ok()?;
    drop(target);

    Some((texture, size))
}

/// Crops `backdrop` to each of `blur_windows`' own on-screen rect and runs
/// the two-pass separable Gaussian on it — see this module's doc comment
/// for the overall pipeline and why this step specifically needs a
/// concrete `&mut GlesRenderer` rather than staying generic.
///
/// The horizontal pass samples straight out of `backdrop` (the *whole*
/// output, not pre-cropped) with the destination sized to just the
/// window's rect — `render_texture_from_to`'s own src/dest mapping does
/// the cropping, and critically, sampling `blur_step * x` for the taps
/// nearest a window's edge naturally reads a few pixels of whatever's
/// *outside* that window's own bounds too (still well within `backdrop`,
/// which covers the full output). That's deliberate: it's what makes the
/// blur read as "the background bleeding through/around the window" rather
/// than the window's edge itself smearing into flat color. The vertical
/// pass, sampling the (now window-sized) intermediate texture instead,
/// doesn't get that same margin — GLES's default edge-clamping quietly
/// repeats the nearest already-blurred edge pixel there instead, a minor,
/// accepted asymmetry rather than carrying padding through both passes.
#[allow(clippy::too_many_arguments)]
pub fn blur_backdrops(
    gles: &mut GlesRenderer,
    state: &mut BlurState,
    backdrop: &GlesTexture,
    backdrop_size: Size<i32, Physical>,
    space: &Space<WindowElement>,
    output: &Output,
    blur_windows: &[WindowElement],
    radius: i32,
    scale: Scale<f64>,
) -> Vec<BlurBackdrop> {
    if blur_windows.is_empty() || radius <= 0 {
        return Vec::new();
    }
    let Ok(program) = ensure_program(gles, state).cloned() else {
        return Vec::new();
    };

    let output_geo = space.output_geometry(output).unwrap_or_default();
    let backdrop_bounds: Rectangle<i32, Physical> = Rectangle::from_size(backdrop_size);

    let mut results = Vec::with_capacity(blur_windows.len());
    for window in blur_windows {
        if !window.alive() {
            continue;
        }
        let Some(geo) = space.element_geometry(window) else {
            continue;
        };
        let rect: Rectangle<i32, Physical> =
            Rectangle::new(geo.loc - output_geo.loc, geo.size).to_physical_precise_round(scale);
        let Some(clipped) = rect.intersection(backdrop_bounds) else {
            continue;
        };
        if clipped.size.w <= 0 || clipped.size.h <= 0 {
            continue;
        }

        let Some(bytes) = blur_one(gles, &program, backdrop, backdrop_size, clipped, radius) else {
            continue;
        };
        let buffer = MemoryRenderBuffer::from_slice(
            &bytes,
            Fourcc::Argb8888,
            (clipped.size.w, clipped.size.h),
            1,
            Transform::Normal,
            None,
        );

        results.push(BlurBackdrop {
            target: BlurTarget::Window(window.clone()),
            buffer,
            physical_loc: clipped.loc,
            logical_size: clipped.size.to_f64().to_logical(scale).to_i32_round(),
        });
    }
    results
}

/// The actual two-pass render for one window's already-clipped rect — split
/// out of `blur_backdrops` just so the `?`-heavy GL sequence (any failure
/// here just skips this one window's backdrop, not the whole frame) doesn't
/// have to fight that fn's per-window loop control flow.
fn blur_one(
    gles: &mut GlesRenderer,
    program: &GlesTexProgram,
    backdrop: &GlesTexture,
    backdrop_size: Size<i32, Physical>,
    clipped: Rectangle<i32, Physical>,
    radius: i32,
) -> Option<Vec<u8>> {
    use smithay::backend::renderer::{ExportMem, Frame};

    let size = clipped.size;
    let dst = Rectangle::from_size(size);
    let damage = [dst];
    let region: Rectangle<i32, BufferCoord> =
        Rectangle::new((0, 0).into(), (size.w, size.h).into());

    // Pass 1 (horizontal): backdrop -> tmp, cropped to `clipped`, stepping
    // in `backdrop`'s own texel space (see this module's doc comment on why
    // that's deliberate — it lets the blur bleed in neighboring background
    // beyond the window's own edge on this pass).
    let mut tmp: GlesTexture = gles
        .create_buffer(Fourcc::Argb8888, (size.w, size.h).into())
        .ok()?;
    let mut target = gles.bind(&mut tmp).ok()?;
    {
        let mut frame = gles.render(&mut target, size, Transform::Normal).ok()?;
        frame.clear(Color32F::TRANSPARENT, &[dst]).ok()?;
        let src: Rectangle<f64, BufferCoord> = Rectangle::new(
            (clipped.loc.x as f64, clipped.loc.y as f64).into(),
            (size.w as f64, size.h as f64).into(),
        );
        let step_x = (radius as f32 / 7.0) / backdrop_size.w.max(1) as f32;
        frame
            .render_texture_from_to(
                backdrop,
                src,
                dst,
                &damage,
                &[],
                Transform::Normal,
                1.0,
                Some(program),
                &[Uniform::new("blur_step", (step_x, 0.0f32))],
            )
            .ok()?;
        let _ = frame.finish().ok()?;
    }
    drop(target);

    // Pass 2 (vertical): tmp -> blurred, same size, stepping in `tmp`'s own
    // (window-rect-sized) texel space this time — see this fn's doc comment
    // on the resulting edge-clamp asymmetry. Read back to CPU straight out
    // of the same binding once this pass finishes — same "bind once, render,
    // then copy_framebuffer from that same target" shape
    // `ext_screencopy::render_window_and_copy` already uses.
    let mut blurred: GlesTexture = gles
        .create_buffer(Fourcc::Argb8888, (size.w, size.h).into())
        .ok()?;
    let mut target = gles.bind(&mut blurred).ok()?;
    {
        let mut frame = gles.render(&mut target, size, Transform::Normal).ok()?;
        frame.clear(Color32F::TRANSPARENT, &[dst]).ok()?;
        let src: Rectangle<f64, BufferCoord> =
            Rectangle::new((0.0, 0.0).into(), (size.w as f64, size.h as f64).into());
        let step_y = (radius as f32 / 7.0) / size.h.max(1) as f32;
        frame
            .render_texture_from_to(
                &tmp,
                src,
                dst,
                &damage,
                &[],
                Transform::Normal,
                1.0,
                Some(program),
                &[Uniform::new("blur_step", (0.0f32, step_y))],
            )
            .ok()?;
        let _ = frame.finish().ok()?;
    }

    let mapping = gles
        .copy_framebuffer(&target, region, Fourcc::Argb8888)
        .ok()?;
    Some(gles.map_texture(&mapping).ok()?.to_vec())
}

// ── Layer-shell blur (`ext-background-effect-v1`) ─────────────────────────
//
// pmMac's bar, dock and panels ask for blur behind them through
// `ext-background-effect-v1`, and they stay on screen all the time. The
// window pipeline above re-renders and re-blurs the whole output every
// frame a blurred window is visible, which for an always-visible panel
// would mean never going idle. Layer surfaces instead get "x-ray" blur:
// the output's background band (`Layer::Background`/`Layer::Bottom`, where
// the wallpaper lives) is blurred once and cached per output, and each
// surface shows the part of that cached picture under its blur region.
// The cache is rebuilt only when a background-band surface commits
// (`SpitfireState::backdrop_generation`), the output changes size, or the
// blur radius changes; a surface's own cut-out is rebuilt only when it
// moves or changes its region. Windows never show through, the same
// trade-off Niri's x-ray blur makes.

/// One layer surface that wants blur this frame: the surface, its
/// output-relative logical geometry, and its blur region (surface-local).
pub struct BlurredLayer {
    surface: WlSurface,
    geometry: Rectangle<i32, smithay::utils::Logical>,
    region: RegionAttributes,
}

/// The upper-band layer surfaces on `output` with a non-empty blur region.
/// Cheap; empty unless something asked for blur.
pub fn blurred_layers(output: &Output) -> Vec<BlurredLayer> {
    let map = layer_map_for_output(output);
    map.layers()
        .filter(|layer| matches!(layer.layer(), Layer::Top | Layer::Overlay))
        .filter_map(|layer| {
            let surface = layer.wl_surface().clone();
            let region = with_states(&surface, |states| {
                states
                    .cached_state
                    .get::<BackgroundEffectSurfaceCachedState>()
                    .current()
                    .blur_region
                    .clone()
            })?;
            region
                .rects
                .iter()
                .any(|(kind, _)| matches!(kind, RectangleKind::Add))
                .then_some(())?;
            Some(BlurredLayer {
                surface,
                geometry: map.layer_geometry(layer)?,
                region,
            })
        })
        .collect()
}

struct LayerCutout {
    surface: WlSurface,
    geometry: Rectangle<i32, smithay::utils::Logical>,
    rects: Vec<(bool, Rectangle<i32, smithay::utils::Logical>)>,
    physical_loc: smithay::utils::Point<i32, Physical>,
    logical_size: Size<i32, smithay::utils::Logical>,
    buffer: MemoryRenderBuffer,
}

/// Per-output cache for layer blur, kept in the output's user data.
#[derive(Default)]
pub struct LayerBlurCache {
    key: Option<(u64, Size<i32, Physical>, i32, u64)>,
    blurred: Vec<u8>,
    size: Size<i32, Physical>,
    cutouts: Vec<LayerCutout>,
}

impl LayerBlurCache {
    /// Whether the blurred background must be rebuilt before
    /// [`LayerBlurCache::backdrops`] can be used.
    pub fn is_stale(&self, generation: u64, output: &Output, radius: i32) -> bool {
        self.key != layer_cache_key(generation, output, radius)
    }

    /// Replaces the blurred background with `backdrop` (the output's
    /// background band, rendered by the caller), blurred by `radius`.
    #[allow(clippy::too_many_arguments)]
    pub fn rebuild(
        &mut self,
        gles: &mut GlesRenderer,
        state: &mut BlurState,
        backdrop: &GlesTexture,
        backdrop_size: Size<i32, Physical>,
        generation: u64,
        output: &Output,
        radius: i32,
    ) {
        self.key = layer_cache_key(generation, output, radius);
        self.cutouts.clear();
        self.blurred.clear();
        self.size = backdrop_size;
        let Ok(program) = ensure_program(gles, state).cloned() else {
            return;
        };
        if let Some(bytes) = blur_one(
            gles,
            &program,
            backdrop,
            backdrop_size,
            Rectangle::from_size(backdrop_size),
            radius,
        ) {
            self.blurred = bytes;
        }
    }

    /// One backdrop per layer in `layers`, cut out of the cached blurred
    /// background and masked to the layer's blur region. Unchanged
    /// cut-outs are reused, so their render elements keep their identity
    /// and cause no damage.
    pub fn backdrops(&mut self, layers: &[BlurredLayer], scale: Scale<f64>) -> Vec<BlurBackdrop> {
        let stride = self.size.w as usize * 4;
        if self.blurred.len() != stride * self.size.h as usize {
            return Vec::new();
        }
        self.cutouts
            .retain(|c| layers.iter().any(|l| l.surface == c.surface));
        let bounds: Rectangle<i32, Physical> = Rectangle::from_size(self.size);
        let mut backdrops = Vec::with_capacity(layers.len());
        for layer in layers {
            let index = self.cutouts.iter().position(|c| c.surface == layer.surface);
            let fresh = index.is_some_and(|i| {
                let c = &self.cutouts[i];
                c.geometry == layer.geometry && c.rects == region_key(&layer.region)
            });
            let index = if fresh {
                index.unwrap()
            } else {
                if let Some(i) = index {
                    self.cutouts.remove(i);
                }
                let Some(cutout) = self.cut(layer, scale, bounds, stride) else {
                    continue;
                };
                self.cutouts.push(cutout);
                self.cutouts.len() - 1
            };
            let c = &self.cutouts[index];
            backdrops.push(BlurBackdrop {
                target: BlurTarget::Layer(c.surface.clone()),
                buffer: c.buffer.clone(),
                physical_loc: c.physical_loc,
                logical_size: c.logical_size,
            });
        }
        backdrops
    }

    fn cut(
        &self,
        layer: &BlurredLayer,
        scale: Scale<f64>,
        bounds: Rectangle<i32, Physical>,
        stride: usize,
    ) -> Option<LayerCutout> {
        // Bounding box of the region's added rectangles, in output
        // logical coordinates.
        let added = layer
            .region
            .rects
            .iter()
            .filter(|(kind, _)| matches!(kind, RectangleKind::Add))
            .map(|(_, rect)| *rect);
        let local = added.reduce(|a, b| a.merge(b))?;
        let logical = Rectangle::new(local.loc + layer.geometry.loc, local.size);
        let rect = logical
            .to_physical_precise_round(scale)
            .intersection(bounds)?;
        if rect.size.w <= 0 || rect.size.h <= 0 {
            return None;
        }

        let width = rect.size.w as usize;
        let mut bytes = vec![0u8; width * rect.size.h as usize * 4];
        for y in 0..rect.size.h {
            for x in 0..rect.size.w {
                // Pixel centre, back in surface-local logical coordinates.
                let px = rect.loc.x + x;
                let py = rect.loc.y + y;
                let point = smithay::utils::Point::<f64, smithay::utils::Logical>::from((
                    (px as f64 + 0.5) / scale.x - layer.geometry.loc.x as f64,
                    (py as f64 + 0.5) / scale.y - layer.geometry.loc.y as f64,
                ));
                if !layer.region.contains(point.to_i32_floor()) {
                    continue;
                }
                let src = py as usize * stride + px as usize * 4;
                let dst = (y as usize * width + x as usize) * 4;
                bytes[dst..dst + 4].copy_from_slice(&self.blurred[src..src + 4]);
            }
        }

        Some(LayerCutout {
            surface: layer.surface.clone(),
            geometry: layer.geometry,
            rects: region_key(&layer.region),
            physical_loc: rect.loc,
            logical_size: rect.size.to_f64().to_logical(scale).to_i32_round(),
            buffer: MemoryRenderBuffer::from_slice(
                &bytes,
                Fourcc::Argb8888,
                (rect.size.w, rect.size.h),
                1,
                Transform::Normal,
                None,
            ),
        })
    }
}

/// A region's rectangles in a comparable form (`RectangleKind` has no
/// `PartialEq`): `true` for added, `false` for subtracted.
fn region_key(region: &RegionAttributes) -> Vec<(bool, Rectangle<i32, smithay::utils::Logical>)> {
    region
        .rects
        .iter()
        .map(|(kind, rect)| (matches!(kind, RectangleKind::Add), *rect))
        .collect()
}

/// The layer blur backdrops the last real frame used on `output`, for a
/// capture (`crate::screencopy`) to show the same frosted panels as the
/// screen. Never rebuilds the cache: empty if no frame built it yet.
pub fn cached_layer_backdrops(output: &Output) -> Vec<BlurBackdrop> {
    let layers = blurred_layers(output);
    if layers.is_empty() {
        return Vec::new();
    }
    let Some(cache) = output
        .user_data()
        .get::<std::cell::RefCell<LayerBlurCache>>()
    else {
        return Vec::new();
    };
    let scale = Scale::from(output.current_scale().fractional_scale());
    cache.borrow_mut().backdrops(&layers, scale)
}

fn layer_cache_key(
    generation: u64,
    output: &Output,
    radius: i32,
) -> Option<(u64, Size<i32, Physical>, i32, u64)> {
    let size = output.current_mode()?.size;
    let scale = output.current_scale().fractional_scale().to_bits();
    Some((generation, size, radius, scale))
}
