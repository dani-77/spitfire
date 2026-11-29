#[cfg(feature = "winit")]
use smithay::backend::renderer::damage::{
    Error as OutputDamageTrackerError, OutputDamageTracker, RenderOutputResult,
};

use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            element::{
                memory::{MemoryRenderBuffer, MemoryRenderBufferRenderElement},
                solid::{SolidColorBuffer, SolidColorRenderElement},
                surface::WaylandSurfaceRenderElement,
                utils::{
                    ConstrainAlign, ConstrainScaleBehavior, CropRenderElement, Relocate,
                    RelocateRenderElement, RescaleRenderElement,
                },
                AsRenderElements, Kind, RenderElement, Wrap,
            },
            Color32F, ImportAll, ImportMem, Renderer,
        },
    },
    desktop::{
        layer_map_for_output,
        space::{
            constrain_space_element, ConstrainBehavior, ConstrainReference, Space, SpaceElement,
            SpaceRenderElements, SurfaceTree,
        },
    },
    input::pointer::{CursorImageAttributes, CursorImageStatus},
    output::Output,
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{IsAlive, Logical, Physical, Point, Rectangle, Scale, Size, Transform},
    wayland::{compositor, shell::wlr_layer::Layer},
};

#[cfg(feature = "debug")]
use crate::drawing::FpsElement;
use crate::{
    anim::AnimatedWindow,
    drawing::{
        PointerElement, PointerRenderElement, CLEAR_COLOR, CLEAR_COLOR_FULLSCREEN,
        CLEAR_COLOR_LOCKED,
    },
    shell::{FullscreenSurface, WindowElement, WindowRenderElement},
    state::DndIcon,
};
use std::sync::Mutex;

use crate::clip::ClipRenderer;

smithay::backend::renderer::element::render_elements! {
    pub CustomRenderElements<R> where
        R: ImportAll + ImportMem;
    Pointer=PointerRenderElement<R>,
    Surface=WaylandSurfaceRenderElement<R>,
    // Solid-color rectangles — shared by spitfire.border and the optional
    // built-in bar (Phase 8), both just stacks of colored rects.
    Solid=SolidColorRenderElement,
    // A whole batch of the bar's bitmap-font glyph rects (one color each),
    // bundled into a single element — see `bar::GlyphBatch`'s docs for why
    // that's not the same as `Solid` above, despite drawing the same kind
    // of rects.
    GlyphBatch=crate::bar::GlyphBatchElement,
    // spitfire.border.radius > 0: the four rounded-corner masks drawn on
    // top of a window's own square corners — see `CornerMaskCache`'s doc
    // comment for why this is a CPU-rasterized memory buffer rather than a
    // GLES pixel shader (the more obvious choice, and what niri/Strata both
    // use — see this fn's own doc comment above `border_elements` for why
    // it doesn't fit here).
    CornerMask=MemoryRenderBufferRenderElement<R>,
    #[cfg(feature = "debug")]
    // Note: We would like to borrow this element instead, but that would introduce
    // a feature-dependent lifetime, which introduces a lot more feature bounds
    // as the whole type changes and we can't have an unused lifetime (for when "debug" is disabled)
    // in the declaration.
    Fps=FpsElement<R::TextureId>,
}

impl<R: Renderer> std::fmt::Debug for CustomRenderElements<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Pointer(arg0) => f.debug_tuple("Pointer").field(arg0).finish(),
            Self::Surface(arg0) => f.debug_tuple("Surface").field(arg0).finish(),
            Self::Solid(arg0) => f.debug_tuple("Solid").field(arg0).finish(),
            Self::GlyphBatch(arg0) => f.debug_tuple("GlyphBatch").field(arg0).finish(),
            Self::CornerMask(arg0) => f.debug_tuple("CornerMask").field(arg0).finish(),
            #[cfg(feature = "debug")]
            Self::Fps(arg0) => f.debug_tuple("Fps").field(arg0).finish(),
            Self::_GenericCatcher(arg0) => f.debug_tuple("_GenericCatcher").field(arg0).finish(),
        }
    }
}

/// Cursor + dnd-icon render elements for `output_geometry` at
/// `pointer_location` — the subset of what a real frame's own
/// `custom_elements` carries that both the real render path *and* a
/// `wlr-screencopy` capture want (see `screencopy.rs`'s doc comment: a
/// capture used to omit these entirely, until 2026-08-14).
///
/// `pointer_image` is `None` in winit.rs (a nested window shows the host
/// compositor's own cursor for `CursorImageStatus::Named`, so
/// `PointerElement`'s buffer is never set there — only `Surface` status
/// ever draws anything) and `Some` in udev.rs (a real DRM/KMS session has
/// no host cursor to fall back on, so a decoded xcursor frame is always
/// supplied).
///
/// Used by winit.rs for its own real frame, and by `screencopy::render_and_copy`
/// (once per pending capture serviced) to fold the pointer into that
/// throwaway render too — udev.rs's real frame keeps its own inline
/// equivalent (predates this helper; not worth the churn of switching it
/// over). Not built once and shared/cloned across those call sites:
/// `CustomRenderElements` isn't `Clone` (some variants wrap smithay render
/// elements that aren't either), so each call re-imports the same
/// already-decoded buffer into a fresh element — cheap, and in keeping with
/// screencopy's own "second throwaway render" design.
///
/// Empty if the pointer isn't currently over `output_geometry`, matching
/// what both backends' real-frame cursor logic already did before this
/// existed as a shared helper.
#[allow(clippy::too_many_arguments)]
pub fn cursor_and_dnd_elements<R>(
    renderer: &mut R,
    output_geometry: Rectangle<i32, Logical>,
    pointer_location: Point<f64, Logical>,
    pointer_image: Option<&MemoryRenderBuffer>,
    pointer_element: &mut PointerElement,
    dnd_icon: Option<&DndIcon>,
    cursor_status: &mut CursorImageStatus,
    scale: Scale<f64>,
) -> Vec<CustomRenderElements<R>>
where
    R: Renderer + ImportAll + ImportMem + crate::clip::ClipRenderer,
    R::TextureId: Clone + Send + 'static,
{
    let mut elements = Vec::new();
    if !output_geometry.to_f64().contains(pointer_location) {
        return elements;
    }

    let cursor_hotspot = if let CursorImageStatus::Surface(ref surface) = cursor_status {
        compositor::with_states(surface, |states| {
            states
                .data_map
                .get::<Mutex<CursorImageAttributes>>()
                .unwrap()
                .lock()
                .unwrap()
                .hotspot
        })
    } else {
        (0, 0).into()
    };
    let cursor_pos = pointer_location - output_geometry.loc.to_f64();

    if let Some(image) = pointer_image {
        pointer_element.set_buffer(image.clone());
    }

    // Reset if the client-set cursor surface died since the last call —
    // same recovery both backends already did inline before this helper.
    let mut reset = false;
    if let CursorImageStatus::Surface(ref surface) = *cursor_status {
        reset = !surface.alive();
    }
    if reset {
        *cursor_status = CursorImageStatus::default_named();
    }
    pointer_element.set_status(cursor_status.clone());

    elements.extend(
        pointer_element.render_elements(
            renderer,
            (cursor_pos - cursor_hotspot.to_f64())
                .to_physical(scale)
                .to_i32_round(),
            scale,
            1.0,
        ),
    );

    if let Some(icon) = dnd_icon {
        let dnd_icon_pos = (cursor_pos + icon.offset.to_f64())
            .to_physical(scale)
            .to_i32_round();
        if icon.surface.alive() {
            elements.extend(AsRenderElements::<R>::render_elements(
                &SurfaceTree::from_surface(&icon.surface),
                renderer,
                dnd_icon_pos,
                scale,
                1.0,
            ));
        }
    }

    elements
}

/// A persistent pool of `SolidColorBuffer`s, indexed positionally and
/// reused frame to frame instead of rebuilt from scratch.
///
/// `SolidColorBuffer::new` mints a brand-new `Id` every time it's called —
/// smithay's damage tracker keys on that `Id` (plus its `CommitCounter`) to
/// tell whether an element is the same one it saw last frame or new
/// content that needs damaging. Call `SolidColorBuffer::new` fresh every
/// frame (as `spitfire.border` and the bar both used to) and every rect
/// looks brand-new every single frame, even when nothing on screen actually
/// changed — which means the output never has zero damage, which means the
/// compositor never stops repainting at the full display refresh rate, even
/// sitting fully idle. Reusing the same buffer (and only touching it via
/// `update`, which no-ops when size/color haven't changed) keeps the same
/// `Id`/`CommitCounter` across frames instead, so an unchanged rect reads as
/// unchanged.
///
/// Used positionally: callers draw rects in the same order each frame
/// (`next`), then call `finish_frame` once done. As long as the *content*
/// at a given position is unchanged from the previous frame, `next` returns
/// the exact same buffer with an unchanged commit — zero damage. If a frame
/// draws fewer rects than the last one, `finish_frame` drops the leftover
/// buffers, correctly damaging whatever they used to cover.
#[derive(Debug, Default)]
pub struct RectCache {
    buffers: Vec<SolidColorBuffer>,
    used: usize,
}

impl RectCache {
    pub(crate) fn next(&mut self, size: Size<i32, Logical>, color: Color32F) -> &SolidColorBuffer {
        match self.buffers.get_mut(self.used) {
            Some(buffer) => buffer.update(size, color),
            None => self.buffers.push(SolidColorBuffer::new(size, color)),
        }
        let buffer = &self.buffers[self.used];
        self.used += 1;
        buffer
    }

    /// Call once after a frame's rects have all been drawn through `next`:
    /// drops any buffers left over from a previous frame that drew more
    /// content than this one did, and resets the cursor for next frame.
    pub fn finish_frame(&mut self) {
        self.buffers.truncate(self.used);
        self.used = 0;
    }
}

/// Converts a config color (as parsed from `spitfire.border.active`/
/// `.inactive` in `config.lua`: `0xTTRRGGBB`, the high byte being
/// transparency, so a plain `0xRRGGBB` is opaque) into the renderer's
/// premultiplied `Color32F`.
pub fn hex_to_color32f(hex: u32) -> Color32F {
    let a = 1.0 - ((hex >> 24) & 0xff) as f32 / 255.0;
    let r = ((hex >> 16) & 0xff) as f32 / 255.0;
    let g = ((hex >> 8) & 0xff) as f32 / 255.0;
    let b = (hex & 0xff) as f32 / 255.0;
    Color32F::new(r * a, g * a, b * a, a)
}

/// A window's current on-screen geometry plus whether it's the focused one
/// — all `border_elements_for` needs to know to draw `spitfire.border`
/// behind that window. Computed by `SpitfireState::border_rects`.
///
/// Carries `window` (rather than being looked up separately) so
/// `output_elements` can draw each window's border in the very same
/// per-window pass as its content, immediately before it — see that
/// function's own comment for why: a border inserted at some fixed point
/// in the render order independent of its window's actual z-order can end
/// up drawn *over* an unrelated window sitting on top of it (found via a
/// floating `spitfire.rule` window overlapping a tiled one's border strip).
pub struct BorderRect {
    pub window: WindowElement,
    pub geometry: Rectangle<i32, smithay::utils::Logical>,
    pub focused: bool,
    /// `spitfire.shadow`, when enabled: drawn behind the window, in the
    /// same per-window pass as its border.
    pub shadow: Option<crate::shadow::ShadowPieces>,
}

/// One of the four corners a `spitfire.border.radius` mask sits at.
/// `corner_mask_bgra` only ever computes the `TopLeft` shape directly — the
/// other three are the same pixels mirrored, via `flips()`.
#[derive(Clone, Copy)]
enum Corner {
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

impl Corner {
    const ALL: [Corner; 4] = [
        Corner::TopLeft,
        Corner::TopRight,
        Corner::BottomLeft,
        Corner::BottomRight,
    ];

    /// (flip_x, flip_y) relative to the canonical `TopLeft` orientation —
    /// see `corner_mask_bgra`'s doc comment.
    fn flips(self) -> (bool, bool) {
        match self {
            Corner::TopLeft => (false, false),
            Corner::TopRight => (true, false),
            Corner::BottomLeft => (false, true),
            Corner::BottomRight => (true, true),
        }
    }
}

/// Smooth 0→1 transition over `[edge0, edge1]`, clamped outside it — the
/// standard GLSL `smoothstep`, used here to antialias `corner_mask_bgra`'s
/// two edges by hand instead of relying on a GPU rasterizer's MSAA (there
/// isn't one in play; this mask is rasterized once on the CPU, not redrawn
/// every frame).
fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Rasterizes one `(radius + width)`-square corner tile, premultiplied
/// `Fourcc::Argb8888` bytes (B,G,R,A in ascending memory order — that
/// fourcc names a little-endian `0xAARRGGBB` word).
///
/// The canonical (`flip_x = flip_y = false`, i.e. `Corner::TopLeft`) shape
/// has its arc centered on the tile's bottom-right corner: within `radius`
/// of that center is fully transparent (the window's own content shows
/// through there undisturbed), beyond `radius + width` is also fully
/// transparent (outside the border ring entirely), and the `width`-thick
/// band in between is `color`. Since `CornerMaskCache` places this tile
/// flush with the window's actual (square) corner and draws it in front of
/// the window (see `border_elements`'s doc comment), that band ends up
/// painting over the small triangular sliver of the window's *own* square
/// corner that pokes out past the rounded inner edge — which is what
/// actually sells the illusion that the window itself is rounded, without
/// the compositor ever clipping the client's real content.
///
/// `flip_x`/`flip_y` mirror this shape to get the other three corners —
/// see `Corner::flips`.
fn corner_mask_bgra(
    radius: i32,
    width: i32,
    color: Color32F,
    flip_x: bool,
    flip_y: bool,
) -> Vec<u8> {
    let tile = (radius + width).max(1);
    let s = tile as f32;
    let inner = radius as f32;
    let outer = (radius + width) as f32;

    let mut bytes = vec![0u8; (tile * tile * 4) as usize];
    for y in 0..tile {
        for x in 0..tile {
            // Pixel centers, so the antialiasing band straddles the true
            // radius instead of being offset by half a pixel.
            let px = x as f32 + 0.5;
            let py = y as f32 + 0.5;
            let dx = if flip_x { s - px } else { px };
            let dy = if flip_y { s - py } else { py };
            let d = ((s - dx).powi(2) + (s - dy).powi(2)).sqrt();

            // 1: inside the outer edge. 0: past it (background shows
            // through). Mirrored for the inner edge, where 1 means "in the
            // border band, not the window-content hole".
            let outer_alpha = 1.0 - smoothstep(0.0, 1.0, d - outer);
            let inner_alpha = 1.0 - smoothstep(0.0, 1.0, inner - d);
            let alpha = outer_alpha.min(inner_alpha).clamp(0.0, 1.0);

            let i = ((y * tile + x) * 4) as usize;
            bytes[i] = (color.b() * alpha * 255.0).round() as u8;
            bytes[i + 1] = (color.g() * alpha * 255.0).round() as u8;
            bytes[i + 2] = (color.r() * alpha * 255.0).round() as u8;
            // `color` is premultiplied, so its RGB already carries its
            // own alpha; only the alpha channel needs it applied here.
            bytes[i + 3] = (color.a() * alpha * 255.0).round() as u8;
        }
    }
    bytes
}

/// The 8 rounded-corner mask buffers `spitfire.border.radius` needs (one
/// per `Corner`, times active/inactive), rebuilt only when `radius`,
/// `width`, or either color actually changes — e.g. after
/// `spitfire.reload()` picks up an edited `spitfire.border` table. Baking
/// these once and reusing the same `MemoryRenderBuffer`s frame to frame
/// matters for the same reason `RectCache` reuses `SolidColorBuffer`s (see
/// its own doc comment): a fresh buffer every frame never damage-tracks as
/// "unchanged", which would keep the compositor repainting at full refresh
/// rate forever, even sitting idle.
///
/// Why a CPU-rasterized memory buffer instead of a GLES pixel shader (the
/// more obvious choice — and what both niri and Strata actually use for
/// this): `border_elements` is generic over the renderer (`R: Renderer +
/// ImportAll + ImportMem`), shared verbatim by the winit backend (`R =
/// GlesRenderer` directly) and the udev/DRM backend (`R = UdevRenderer`, a
/// `MultiRenderer` wrapping possibly multiple GPUs' `GlesRenderer`s).
/// Smithay's `PixelShaderElement` only implements `RenderElement` for a
/// concrete `GlesRenderer`/`GlowRenderer`, not generically over `R` — and
/// bridging that gap (via `render_elements!`'s `as <GlesRenderer>` syntax)
/// needs `R: AsMut<GlesRenderer>`, which `UdevRenderer` has but plain
/// `GlesRenderer` itself doesn't (there's no `impl AsMut<GlesRenderer> for
/// GlesRenderer` in smithay, and orphan rules block adding one here) — so
/// the same bound can't satisfy both backends at once without either
/// forking this function in two or wrapping winit's renderer in a
/// single-arm `MultiRenderer` just to get the impl. `MemoryRenderBuffer`/
/// `MemoryRenderBufferRenderElement<R>`, by contrast, are already generic
/// over `R` (see `drawing::PointerRenderElement`, which renders the cursor
/// through the exact same buffer type in both backends today) — no
/// GPU-side shader compilation, no cross-backend generics fighting, at the
/// cost of only being able to round a fixed radius baked in at
/// construction rather than sampling one continuously in a shader (a
/// non-issue here: `spitfire.border.radius` is one global config value,
/// not something that varies per frame).
#[derive(Default)]
pub struct CornerMaskCache {
    key: Option<(i32, i32, Color32F, Color32F)>,
    // Indexed like `Corner::ALL`.
    active: Option<[MemoryRenderBuffer; 4]>,
    inactive: Option<[MemoryRenderBuffer; 4]>,
}

impl CornerMaskCache {
    fn ensure(
        &mut self,
        radius: i32,
        width: i32,
        active_color: Color32F,
        inactive_color: Color32F,
    ) {
        let key = (radius, width, active_color, inactive_color);
        if self.key == Some(key) {
            return;
        }
        self.key = Some(key);
        let build = |color: Color32F| {
            Corner::ALL.map(|corner| {
                let (flip_x, flip_y) = corner.flips();
                let tile = (radius + width).max(1);
                let bytes = corner_mask_bgra(radius, width, color, flip_x, flip_y);
                MemoryRenderBuffer::from_slice(
                    &bytes,
                    Fourcc::Argb8888,
                    (tile, tile),
                    1,
                    Transform::Normal,
                    None,
                )
            })
        };
        self.active = Some(build(active_color));
        self.inactive = Some(build(inactive_color));
    }

    fn mask(&self, focused: bool, corner: Corner) -> &MemoryRenderBuffer {
        let set = if focused {
            &self.active
        } else {
            &self.inactive
        };
        &set.as_ref()
            .expect("CornerMaskCache::ensure not called before mask")[corner as usize]
    }
}

/// Builds `spitfire.border`'s ring around each entry in `borders` —
/// dwm-style, without the layout engine needing to reserve any space for
/// it. With `radius <= 0` (the default) this is four thin solid-color
/// strips (top/bottom/left/right) that never overlap the window's own
/// footprint at all, so where they land in the render order doesn't
/// matter: a single rect placed behind relies on the window's own (opaque)
/// element correctly punching a window-shaped hole through it via the
/// renderer's occlusion tracking, and in practice that undersized the
/// visible region to nothing.
///
/// With `radius > 0` (`spitfire.border.radius`), the same four strips get
/// trimmed shorter by `radius` at each end, and the resulting gaps at the
/// four corners are filled by `CornerMaskCache`'s masks — which *do*
/// overlap the window's own square corners, and are drawn on top of them
/// (see `output_elements`: each window's border is drawn immediately before
/// its own content, in the very same per-window pass). That overlap is
/// exactly what makes an otherwise perfectly square client surface read as
/// rounded, without the compositor ever clipping the client's actual
/// content — see `corner_mask_bgra`'s doc comment for the mechanics.
///
/// Draws just the one `b` — `output_elements` calls this once per window,
/// interleaved with that window's own content, rather than batching every
/// window's border into one pass the way this used to work (see this
/// module's changelog-style comment on `BorderRect` for why: a
/// window-order-independent batch can't respect *other* windows' z-order,
/// and this can). `radius` is expected pre-clamped by the caller — clamping
/// it per-window here instead (against just `b`'s own size) would make
/// `corner_masks`' cache key (which bakes in `radius`) change window to
/// window, defeating its whole point.
#[allow(clippy::too_many_arguments)]
pub fn border_elements_for<R>(
    b: &BorderRect,
    width: i32,
    radius: i32,
    active_color: Color32F,
    inactive_color: Color32F,
    output_scale: Scale<f64>,
    cache: &mut RectCache,
    corner_masks: &mut CornerMaskCache,
    renderer: &mut R,
) -> Vec<CustomRenderElements<R>>
where
    R: Renderer + ImportAll + ImportMem + crate::clip::ClipRenderer,
    R::TextureId: Send + Clone + 'static,
{
    if width <= 0 {
        return Vec::new();
    }

    let mut elements = Vec::new();
    let g = b.geometry;

    if radius > 0 {
        corner_masks.ensure(radius, width, active_color, inactive_color);
        let corners = [
            (Corner::TopLeft, (g.loc.x - width, g.loc.y - width)),
            (
                Corner::TopRight,
                (g.loc.x + g.size.w - radius, g.loc.y - width),
            ),
            (
                Corner::BottomLeft,
                (g.loc.x - width, g.loc.y + g.size.h - radius),
            ),
            (
                Corner::BottomRight,
                (g.loc.x + g.size.w - radius, g.loc.y + g.size.h - radius),
            ),
        ];
        for (corner, loc) in corners {
            let loc: Point<i32, Logical> = loc.into();
            let physical_loc: Point<f64, Physical> = loc.to_f64().to_physical(output_scale);
            let mask = corner_masks.mask(b.focused, corner);
            let element = MemoryRenderBufferRenderElement::from_buffer(
                renderer,
                physical_loc,
                mask,
                None,
                None,
                None,
                Kind::Unspecified,
            )
            .expect("failed to upload spitfire.border.radius corner mask");
            elements.push(CustomRenderElements::CornerMask(element));
        }
    }

    let color = if b.focused {
        active_color
    } else {
        inactive_color
    };
    // Four strips forming a hollow ring around `g`, each `width` thick. With
    // `radius == 0` they meet flush at the corners; with `radius > 0`
    // they're trimmed `radius` shorter at each end that meets a corner mask
    // (see this fn's doc comment) — either way, none overlap `g` itself.
    let strips = [
        // top
        Rectangle::new(
            (g.loc.x - width + radius, g.loc.y - width).into(),
            (g.size.w + width * 2 - radius * 2, width).into(),
        ),
        // bottom
        Rectangle::new(
            (g.loc.x - width + radius, g.loc.y + g.size.h).into(),
            (g.size.w + width * 2 - radius * 2, width).into(),
        ),
        // left
        Rectangle::new(
            (g.loc.x - width, g.loc.y + radius).into(),
            (width, g.size.h - radius * 2).into(),
        ),
        // right
        Rectangle::new(
            (g.loc.x + g.size.w, g.loc.y + radius).into(),
            (width, g.size.h - radius * 2).into(),
        ),
    ];
    let strip_elements = strips
        .into_iter()
        .filter(|strip: &Rectangle<i32, smithay::utils::Logical>| {
            strip.size.w > 0 && strip.size.h > 0
        })
        .map(|strip| {
            let buffer = cache.next(strip.size, color);
            let loc: Point<i32, Physical> =
                strip.loc.to_f64().to_physical(output_scale).to_i32_round();
            CustomRenderElements::Solid(SolidColorRenderElement::from_buffer(
                buffer,
                loc,
                output_scale,
                1.0,
                Kind::Unspecified,
            ))
        });
    elements.extend(strip_elements);
    elements
}

smithay::backend::renderer::element::render_elements! {
    pub OutputRenderElements<R, E> where R: ImportAll + ImportMem + ClipRenderer;
    Space=SpaceRenderElements<R, E>,
    Window=Wrap<E>,
    Custom=CustomRenderElements<R>,
    // The alt-tab-style window preview grid (`space_preview_elements`),
    // built by smithay's own `constrain_space_element` — safe to keep using
    // its `CropRenderElement`-wrapping chain as-is: `ConstrainScaleBehavior
    // ::Fit` always keeps content within bounds, which doesn't provoke the
    // crop bug the `Anim` variant below exists to avoid (see
    // `constrain_space_element_no_crop`'s doc comment).
    Preview=CropRenderElement<RelocateRenderElement<RescaleRenderElement<WindowRenderElement<R>>>>,
    // A window mid open-scale ("pop") or move/resize tween (spitfire.anim,
    // see `output_elements`), built by `constrain_space_element_no_crop`
    // rather than smithay's `constrain_space_element` above — same wrapped
    // type minus the outer `CropRenderElement`, so it needs its own variant
    // (`render_elements!` derives one `From<T>` impl per inner type; reusing
    // `Preview`'s type here would conflict with the arm above).
    Anim=RelocateRenderElement<RescaleRenderElement<WindowRenderElement<R>>>,
    // `spitfire.rule({ blur = true })`'s backdrop — a plain CPU-readback
    // `MemoryRenderBuffer`, not a GPU `TextureRenderElement`, and not
    // folded into `CustomRenderElements` above despite being structurally
    // identical to that enum's own `CornerMask` variant: `render_elements!`
    // derives one `From<T>` impl per inner type, so a second variant
    // wrapping the exact same `MemoryRenderBufferRenderElement<R>` would
    // conflict — same reason `Preview`/`Anim` above can't share a variant
    // either. See `crate::blur`'s doc comment for why this is CPU-readback
    // at all rather than a texture handle passed straight through: `R`'s
    // own `TextureId` differs per backend (`GlesTexture` for winit,
    // `MultiTexture` for udev), and nothing converts an arbitrary
    // already-rendered `GlesTexture` into the latter outside real buffer
    // import — going through `ImportMem` (already generic over both
    // backends, exactly like `CornerMask`) sidesteps that entirely.
    Blur=MemoryRenderBufferRenderElement<R>,
}

impl<
        R: Renderer + ImportAll + ImportMem + crate::clip::ClipRenderer,
        E: RenderElement<R> + std::fmt::Debug,
    > std::fmt::Debug for OutputRenderElements<R, E>
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Space(arg0) => f.debug_tuple("Space").field(arg0).finish(),
            Self::Window(arg0) => f.debug_tuple("Window").field(arg0).finish(),
            Self::Custom(arg0) => f.debug_tuple("Custom").field(arg0).finish(),
            Self::Preview(arg0) => f.debug_tuple("Preview").field(arg0).finish(),
            Self::Blur(arg0) => f.debug_tuple("Blur").field(arg0).finish(),
            Self::Anim(arg0) => f.debug_tuple("Anim").field(arg0).finish(),
            Self::_GenericCatcher(arg0) => f.debug_tuple("_GenericCatcher").field(arg0).finish(),
        }
    }
}

pub fn space_preview_elements<'a, R, C>(
    renderer: &'a mut R,
    space: &'a Space<WindowElement>,
    output: &'a Output,
) -> impl Iterator<Item = C> + 'a
where
    R: Renderer + ImportAll + ImportMem + crate::clip::ClipRenderer,
    R::TextureId: Send + Clone + 'static,
    C: From<CropRenderElement<RelocateRenderElement<RescaleRenderElement<WindowRenderElement<R>>>>>
        + 'a,
{
    let constrain_behavior = ConstrainBehavior {
        reference: ConstrainReference::BoundingBox,
        behavior: ConstrainScaleBehavior::Fit,
        align: ConstrainAlign::CENTER,
    };

    let preview_padding = 10;

    let elements_on_space = space.elements_for_output(output).count();
    let output_scale = output.current_scale().fractional_scale();
    let output_transform = output.current_transform();
    let output_size = output
        .current_mode()
        .map(|mode| {
            output_transform
                .transform_size(mode.size)
                .to_f64()
                .to_logical(output_scale)
        })
        .unwrap_or_default();

    let max_elements_per_row = 4;
    let elements_per_row = usize::min(elements_on_space, max_elements_per_row);
    let rows = f64::ceil(elements_on_space as f64 / elements_per_row as f64);

    let preview_size = Size::from((
        f64::round(output_size.w / elements_per_row as f64) as i32 - preview_padding * 2,
        f64::round(output_size.h / rows) as i32 - preview_padding * 2,
    ));

    space
        .elements_for_output(output)
        .enumerate()
        .flat_map(move |(element_index, window)| {
            let column = element_index % elements_per_row;
            let row = element_index / elements_per_row;
            let preview_location = Point::from((
                preview_padding + (preview_padding + preview_size.w) * column as i32,
                preview_padding + (preview_padding + preview_size.h) * row as i32,
            ));
            let constrain = Rectangle::new(preview_location, preview_size);
            constrain_space_element(
                renderer,
                window,
                preview_location,
                1.0,
                output_scale,
                constrain,
                constrain_behavior,
            )
        })
}

pub(crate) fn overview_elements<R>(
    output: &Output,
    renderer: &mut R,
    custom_elements: impl IntoIterator<Item = CustomRenderElements<R>>,
    scene: &crate::overview::Scene,
    accent: Color32F,
    cache: &mut RectCache,
) -> (
    Vec<OutputRenderElements<R, WindowRenderElement<R>>>,
    Color32F,
)
where
    R: Renderer + ImportAll + ImportMem + crate::clip::ClipRenderer,
    R::TextureId: Send + Clone + 'static,
{
    let scale: Scale<f64> = output.current_scale().fractional_scale().into();
    let mut elements: Vec<_> = custom_elements
        .into_iter()
        .map(OutputRenderElements::from)
        .collect();
    elements.extend(layer_shell_elements(
        renderer,
        output,
        scale,
        &[Layer::Top, Layer::Overlay],
        &[],
    ));

    let mut render_preview = |preview: &crate::overview::PreviewWindow, clip| {
        let origin = preview.origin.to_physical_precise_round(scale);
        let tree: Vec<WindowRenderElement<R>> =
            preview
                .window
                .render_elements(renderer, Point::default(), scale, 1.0);
        tree.into_iter().filter_map(move |element| {
            let scaled = RescaleRenderElement::from_element(element, Point::default(), scene.zoom);
            let moved = RelocateRenderElement::from_element(scaled, origin, Relocate::Relative);
            CropRenderElement::from_element(moved, scale, clip).map(OutputRenderElements::Preview)
        })
    };
    if let Some(preview) = &scene.dragged {
        elements.extend(render_preview(
            preview,
            scene.viewport.to_physical_precise_round(scale),
        ));
    }

    let mut solid = |rect: Rectangle<i32, Logical>, color| {
        let buffer = cache.next(rect.size, color);
        OutputRenderElements::Custom(CustomRenderElements::Solid(
            SolidColorRenderElement::from_buffer(
                buffer,
                rect.loc.to_physical_precise_round(scale),
                scale,
                1.0,
                Kind::Unspecified,
            ),
        ))
    };
    for card in &scene.cards {
        let Some(visible) = card
            .rect
            .intersection(scene.viewport)
            .filter(|rect| !rect.is_empty())
        else {
            continue;
        };
        let clip = visible.to_physical_precise_round(scale);
        for preview in &card.windows {
            elements.extend(render_preview(preview, clip));
        }

        elements.push(solid(visible, Color32F::new(0.09, 0.10, 0.13, 1.0)));
        let width = if card.selected || card.highlighted {
            3
        } else {
            1
        };
        let frame = Rectangle::new(
            card.rect.loc - Point::from((width, width)),
            card.rect.size + Size::from((2 * width, 2 * width)),
        );
        if let Some(frame) = frame
            .intersection(scene.viewport)
            .filter(|rect| !rect.is_empty())
        {
            let color = if card.selected || card.highlighted {
                accent
            } else {
                Color32F::new(0.33, 0.36, 0.43, 1.0)
            };
            elements.push(solid(frame, color));
        }
    }

    elements.push(solid(scene.viewport, Color32F::new(0.0, 0.0, 0.0, 0.55)));
    cache.finish_frame();
    elements.extend(layer_shell_elements(
        renderer,
        output,
        scale,
        &[Layer::Bottom, Layer::Background],
        &[],
    ));
    (elements, CLEAR_COLOR_FULLSCREEN)
}

/// Render elements for the `wlr-layer-shell-v1` surfaces on `output` whose
/// `Layer` is in `bands` — e.g. `[Top, Overlay]` for the always-in-front
/// band (an on-screen keyboard, a panel), or `[Bottom, Background]` for the
/// always-behind band (a wallpaper client). A line-for-line copy of the
/// layer-iteration half of smithay's own `space_render_elements`
/// (`desktop::space::mod.rs`) — same `layer_map_for_output`/
/// `layer_geometry`/`AsRenderElements::render_elements` calls — split into
/// two independently-callable passes instead of one so `output_elements`'s
/// per-window loop can be interleaved *between* them: upper band first
/// (stays in front of every window), then every window's own border+content
/// in stacking order, then this called again for the lower band (stays
/// behind every window).
///
/// Getting this wrong is not cosmetic: an earlier version of the per-window
/// interleave (and, briefly, this one before a careful re-read caught it)
/// instead took smithay's already-flattened `space_render_elements` output
/// and kept every `SpaceRenderElements::Surface` entry regardless of which
/// band it came from, pushing all of them — upper *and* lower — before any
/// window content. That puts a background/wallpaper layer-shell client in
/// front of every window, which reads as "nothing I open ever shows up" —
/// the window is there, rendering, just permanently hidden behind the
/// wallpaper. Never caught in nested-`--winit` testing because that
/// environment never had a background layer-shell client running to expose
/// it.
pub(crate) fn layer_shell_elements<R>(
    renderer: &mut R,
    output: &Output,
    output_scale: Scale<f64>,
    bands: &[Layer],
    blur_backdrops: &[crate::blur::BlurBackdrop],
) -> Vec<OutputRenderElements<R, WindowRenderElement<R>>>
where
    R: Renderer + ImportAll + ImportMem + crate::clip::ClipRenderer,
    R::TextureId: Send + Clone + 'static,
{
    let layer_map = layer_map_for_output(output);
    let mut elements = Vec::new();
    for surface in layer_map
        .layers()
        .rev()
        .filter(|surface| bands.contains(&surface.layer()))
    {
        let Some(geo) = layer_map.layer_geometry(surface) else {
            continue;
        };
        elements.extend(
            AsRenderElements::<R>::render_elements::<WaylandSurfaceRenderElement<R>>(
                surface,
                renderer,
                geo.loc.to_physical_precise_round(output_scale),
                output_scale,
                1.0,
            )
            .into_iter()
            .map(|e| OutputRenderElements::from(SpaceRenderElements::Surface(e))),
        );
        // ext-background-effect-v1 blur (see `crate::blur`'s layer
        // section): pushed right after the surface's own elements, so in
        // this front-to-back order it lands just behind them.
        let target = crate::blur::BlurTarget::Layer(surface.wl_surface().clone());
        if let Some(b) = blur_backdrops.iter().find(|b| b.target == target) {
            if let Ok(element) = MemoryRenderBufferRenderElement::from_buffer(
                renderer,
                b.physical_loc.to_f64(),
                &b.buffer,
                None,
                None,
                Some(b.logical_size),
                Kind::Unspecified,
            ) {
                elements.push(OutputRenderElements::Blur(element));
            }
        }
        // spitfire.shadow.layers: behind the surface and its blur.
        if let Some(pieces) = crate::shadow::layer_shadow(output, surface.wl_surface()) {
            elements.extend(
                crate::shadow::shadow_elements(&pieces, output_scale, None, renderer)
                    .into_iter()
                    .map(OutputRenderElements::from),
            );
        }
    }
    elements
}

/// A line-for-line copy of smithay's own `constrain_space_element` chain
/// (`desktop::space::utils::constrain_space_element` →
/// `backend::renderer::element::utils::elements::{constrain_as_render_elements,
/// constrain_render_elements}`) — same scale/offset math throughout — except
/// the final step never wraps the result in `CropRenderElement`.
///
/// That crop step is where `spitfire.anim`'s per-window path used to lose a
/// window's content permanently: `CropRenderElement::from_element` computes
/// the overlap between the crop rect and the *already rescaled* element's own
/// geometry via a second, independent `to_physical_precise_round` pass, and
/// on some scale factors (fractional `spitfire.output.scale` especially —
/// this was first caught live on a non-1.0 scale) that can round the two
/// rects to a pixel-off, non-overlapping pair. `from_element` then returns
/// `None` for that frame — and since `OutputDamageTracker` still records the
/// (empty) draw as "this window's commit is handled", no later frame ever
/// had a reason to redraw it, so the window stayed blank forever after
/// (`feh`, GIMP — see `output_elements`'s call site for the full bisection).
///
/// `RescaleRenderElement`/`RelocateRenderElement` are both infallible
/// (`Element`, unlike `CropRenderElement`, has no `Option` in its
/// constructor), so dropping the crop step makes "never silently render
/// nothing" true by construction here, not just true in practice. Only used
/// for `spitfire.anim`'s `Stretch`+`Geometry`+`CENTER` case, where the
/// rescaled reference lands on `constrain` exactly anyway (mod float
/// rounding) — cropping there was never adding real clipping, only the risk
/// above. `space_preview_elements` above keeps using the real
/// `constrain_space_element` (its `Fit` behavior needs `CropRenderElement`'s
/// clipping semantics far less than it needs *this* function's guarantee,
/// and doesn't hit the failure mode this exists to avoid).
#[allow(clippy::too_many_arguments)]
fn constrain_space_element_no_crop<R, E, C>(
    renderer: &mut R,
    element: &E,
    location: impl Into<Point<i32, Logical>>,
    alpha: f32,
    scale: impl Into<Scale<f64>>,
    constrain: Rectangle<i32, Logical>,
    behavior: ConstrainBehavior,
) -> impl Iterator<Item = C>
where
    R: Renderer,
    E: SpaceElement + AsRenderElements<R>,
    C: From<RelocateRenderElement<RescaleRenderElement<<E as AsRenderElements<R>>::RenderElement>>>,
{
    let location = location.into();
    let scale = scale.into();

    let scale_reference = match behavior.reference {
        ConstrainReference::BoundingBox => element.bbox(),
        ConstrainReference::Geometry => element.geometry(),
    };

    let render_origin: Point<i32, Physical> =
        (location - scale_reference.loc).to_physical_precise_round(scale);
    let constrain_phys: Rectangle<i32, Physical> = constrain.to_physical_precise_round(scale);
    let reference_phys: Rectangle<i32, Physical> = scale_reference.to_physical_precise_round(scale);

    let elements: Vec<<E as AsRenderElements<R>>::RenderElement> =
        AsRenderElements::<R>::render_elements(element, renderer, render_origin, scale, alpha);

    let element_scale = match behavior.behavior {
        ConstrainScaleBehavior::Fit => {
            let reference = reference_phys.to_f64();
            let size = constrain_phys.size.to_f64();
            let element_scale: Scale<f64> = size / reference.size;
            Scale::from(f64::min(element_scale.x, element_scale.y))
        }
        ConstrainScaleBehavior::Zoom => {
            let reference = reference_phys.to_f64();
            let size = constrain_phys.size.to_f64();
            let element_scale: Scale<f64> = size / reference.size;
            Scale::from(f64::max(element_scale.x, element_scale.y))
        }
        ConstrainScaleBehavior::Stretch => {
            let reference = reference_phys.to_f64();
            let size = constrain_phys.size.to_f64();
            size / reference.size
        }
        ConstrainScaleBehavior::CutOff => Scale::from(1.0),
    };

    let scaled_reference = reference_phys.to_f64().upscale(element_scale);

    let align = behavior.align;
    let top_offset: f64 = if align.contains(ConstrainAlign::TOP | ConstrainAlign::BOTTOM) {
        (constrain_phys.size.h as f64 - scaled_reference.size.h) / 2f64
    } else if align.contains(ConstrainAlign::BOTTOM) {
        constrain_phys.size.h as f64 - scaled_reference.size.h
    } else {
        0f64
    };
    let left_offset: f64 = if align.contains(ConstrainAlign::LEFT | ConstrainAlign::RIGHT) {
        (constrain_phys.size.w as f64 - scaled_reference.size.w) / 2f64
    } else if align.contains(ConstrainAlign::RIGHT) {
        constrain_phys.size.w as f64 - scaled_reference.size.w
    } else {
        0f64
    };
    let align_offset: Point<f64, Physical> = (left_offset, top_offset).into();

    let reference_offset =
        reference_phys.loc.to_f64() - Point::from((scaled_reference.loc.x, scaled_reference.loc.y));
    let offset = (reference_offset + align_offset).to_i32_round();

    elements
        .into_iter()
        .map(move |e| RescaleRenderElement::from_element(e, render_origin, element_scale))
        .map(move |e| RelocateRenderElement::from_element(e, offset, Relocate::Relative))
        .map(C::from)
}

/// How the session lock affects one output's frame.
#[derive(Clone, Copy, Debug)]
pub enum LockView<'a> {
    /// Not locked: the normal desktop.
    Unlocked,
    /// Locked: only this output's own lock surface, or — while the output
    /// has none yet — nothing but the opaque locked clear colour.
    Locked(Option<&'a WlSurface>),
}

impl<'a> LockView<'a> {
    pub fn new(locked: bool, lock_surface: Option<&'a WlSurface>) -> Self {
        if locked {
            Self::Locked(lock_surface)
        } else {
            Self::Unlocked
        }
    }

    pub fn is_locked(self) -> bool {
        matches!(self, Self::Locked(_))
    }

    pub fn surface(self) -> Option<&'a WlSurface> {
        match self {
            Self::Locked(surface) => surface,
            Self::Unlocked => None,
        }
    }
}

/// `hidden_windows`: windows skipped entirely from this render — no
/// content, no border, nothing left in their place but whatever's behind
/// them. Always `&[]` for the real on-screen frame (winit.rs/udev.rs); only
/// `crate::screencopy`'s throwaway capture render populates it, from
/// `spitfire.rule({ hide_from_capture = true })` matches — see
/// `spitfire_config::WindowRule`'s doc comment. Also reused (aimed the
/// other way) by `crate::blur`'s own throwaway backdrop-capture render —
/// see that module's doc comment.
///
/// `blur_backdrops`: the opposite direction — a per-window blurred-behind
/// buffer to draw immediately behind that window's own content (never its
/// border, which stays in front — see the push order below). Always `&[]`
/// except the real on-screen frame's own call, built fresh every frame by
/// `crate::blur::blur_backdrops`; screencopy/ext_screencopy captures don't
/// populate this yet (see `crate::blur`'s doc comment on that gap).
#[profiling::function]
#[allow(clippy::too_many_arguments)]
pub fn output_elements<R>(
    output: &Output,
    space: &Space<WindowElement>,
    custom_elements: impl IntoIterator<Item = CustomRenderElements<R>>,
    renderer: &mut R,
    show_window_preview: bool,
    lock_view: LockView<'_>,
    borders: &[BorderRect],
    border_width: i32,
    border_radius: i32,
    border_active: Color32F,
    border_inactive: Color32F,
    border_cache: &mut RectCache,
    corner_masks: &mut CornerMaskCache,
    anims: &[AnimatedWindow],
    hidden_windows: &[WindowElement],
    blur_backdrops: &[crate::blur::BlurBackdrop],
) -> (
    Vec<OutputRenderElements<R, WindowRenderElement<R>>>,
    Color32F,
)
where
    R: Renderer + ImportAll + ImportMem + crate::clip::ClipRenderer,
    R::TextureId: Send + Clone + 'static,
{
    if let LockView::Locked(lock_surface) = lock_view {
        // Session locked (Phase 4, ext-session-lock-v1): render only this
        // output's lock surface, covering the whole output over an opaque
        // black backdrop — or just the backdrop while the output has no
        // lock surface yet. Nothing else — not even a fullscreen app
        // underneath — should ever be visible while locked. `custom_elements`
        // (the cursor) still gets drawn, so the pointer stays visible.
        let scale = output.current_scale().fractional_scale().into();
        let mut elements: Vec<OutputRenderElements<R, WindowRenderElement<R>>> = custom_elements
            .into_iter()
            .map(OutputRenderElements::from)
            .collect();
        if let Some(surface) = lock_surface {
            let lock_elements: Vec<CustomRenderElements<R>> =
                AsRenderElements::<R>::render_elements(
                    &SurfaceTree::from_surface(surface),
                    renderer,
                    (0, 0).into(),
                    scale,
                    1.0,
                );
            elements.extend(lock_elements.into_iter().map(OutputRenderElements::from));
        }
        return (elements, CLEAR_COLOR_LOCKED);
    }

    if let Some(window) = output
        .user_data()
        .get::<FullscreenSurface>()
        .and_then(|f| f.mapped_window(space))
    {
        let scale: Scale<f64> = output.current_scale().fractional_scale().into();
        let window_render_elements: Vec<WindowRenderElement<R>> =
            if hidden_windows.contains(&window) {
                Vec::new()
            } else {
                AsRenderElements::<R>::render_elements(&window, renderer, (0, 0).into(), scale, 1.0)
            };

        // Besides the fullscreen window itself, only what has to stay
        // visible over it: the overlay layer (notifications, OSDs, a
        // launcher) and X11 override-redirect windows (the menus and
        // tooltips an XWayland app opens, its own fullscreen one
        // included). Like sway, the top layer (bars) stays hidden. Front to
        // back: the first element pushed is the topmost one drawn.
        // `surface_under` routes the pointer in the same order.
        let layer_map = layer_map_for_output(output);
        let overlay_elements: Vec<CustomRenderElements<R>> = layer_map
            .layers_on(Layer::Overlay)
            .rev()
            .filter_map(|layer| layer_map.layer_geometry(layer).map(|geo| (geo.loc, layer)))
            .flat_map(|(loc, layer)| {
                AsRenderElements::<R>::render_elements::<CustomRenderElements<R>>(
                    layer,
                    renderer,
                    loc.to_physical_precise_round(scale),
                    scale,
                    1.0,
                )
            })
            .collect();
        drop(layer_map);
        let output_loc = space
            .output_geometry(output)
            .map(|g| g.loc)
            .unwrap_or_default();
        let unmanaged_windows: Vec<WindowElement> = space
            .elements_for_output(output)
            .rev()
            .filter(|w| w.is_override_redirect() && *w != &window)
            .cloned()
            .collect();
        let unmanaged_elements: Vec<WindowRenderElement<R>> = unmanaged_windows
            .iter()
            .filter_map(|w| {
                let loc = space.element_location(w)? - w.geometry().loc - output_loc;
                Some(AsRenderElements::<R>::render_elements::<
                    WindowRenderElement<R>,
                >(
                    w,
                    renderer,
                    loc.to_physical_precise_round(scale),
                    scale,
                    1.0,
                ))
            })
            .flatten()
            .collect();

        let elements = custom_elements
            .into_iter()
            .map(OutputRenderElements::from)
            .chain(overlay_elements.into_iter().map(OutputRenderElements::from))
            .chain(
                unmanaged_elements
                    .into_iter()
                    .chain(window_render_elements)
                    .map(|e| OutputRenderElements::Window(Wrap::from(e))),
            )
            .collect::<Vec<_>>();
        (elements, CLEAR_COLOR_FULLSCREEN)
    } else {
        let mut output_render_elements = custom_elements
            .into_iter()
            .map(OutputRenderElements::from)
            .collect::<Vec<_>>();

        if show_window_preview && space.elements_for_output(output).count() > 0 {
            output_render_elements.extend(space_preview_elements(renderer, space, output));
        }

        let output_scale: Scale<f64> = output.current_scale().fractional_scale().into();

        // Clamped once, globally (not per-window inside the loop below) —
        // the radius is baked into `corner_masks`' cache key, so letting it
        // vary window to window would thrash that cache for no reason.
        let max_radius = borders
            .iter()
            .map(|b| b.geometry.size.w.min(b.geometry.size.h) / 2)
            .min()
            .unwrap_or(0);
        let border_radius = if border_width > 0 {
            border_radius.clamp(0, max_radius.max(0))
        } else {
            0
        };

        let layer_shadows = output
            .user_data()
            .get::<crate::shadow::LayerShadows>()
            .is_some_and(|s| !s.0.borrow().is_empty());
        if anims.is_empty()
            && border_width <= 0
            && hidden_windows.is_empty()
            && blur_backdrops.is_empty()
            && !layer_shadows
            && borders.iter().all(|b| b.shadow.is_none())
        {
            // Byte-for-byte the pre-spitfire.anim/pre-border-interleave
            // path when there's nothing to animate and no border to draw —
            // idle stays exactly zero-damage, see `RectCache`'s doc comment
            // for why that matters. A non-empty `hidden_windows`/
            // `blur_backdrops` also routes through the per-window loop
            // below instead — `space_render_elements` has no way to skip
            // or augment one window out of the blanket call, but the loop
            // already visits (and can now skip, or add a blur backdrop
            // behind) windows one at a time.
            let space_elements = smithay::desktop::space::space_render_elements::<
                _,
                WindowElement,
                _,
            >(renderer, [space], output, 1.0)
            .expect("output without mode?");
            output_render_elements
                .extend(space_elements.into_iter().map(OutputRenderElements::Space));
        } else {
            // spitfire.border and/or spitfire.anim: either needs a
            // per-window pass instead of the blanket `space_render_elements`
            // call the idle branch above uses — border, so each window's
            // outline can be interleaved immediately in front of its own
            // content instead of one global batch always in front of every
            // window (see the per-window loop below for why that was
            // wrong); anim, for the reasons `constrain_space_element_no_crop`'s
            // doc comment covers. Layer-shell surfaces still need to be in
            // the mix alongside the window ones, split into an upper band
            // (pushed here, before any window — stays in front of every
            // window) and a lower band (pushed after the loop below —
            // stays behind every window) via `layer_shell_elements` — see
            // its own doc comment for why that split can't just be "keep
            // every `SpaceRenderElements::Surface` from the blanket call".
            output_render_elements.extend(layer_shell_elements(
                renderer,
                output,
                output_scale,
                &[Layer::Top, Layer::Overlay],
                blur_backdrops,
            ));

            let output_geo = space.output_geometry(output).unwrap_or_default();
            let behavior = ConstrainBehavior {
                reference: ConstrainReference::Geometry,
                behavior: ConstrainScaleBehavior::Stretch,
                align: ConstrainAlign::CENTER,
            };
            for window in space.elements_for_output(output).rev() {
                // spitfire.rule({ hide_from_capture = true }) — skip this
                // window entirely (no content, no border, nothing left in
                // its place) for a capture render. Always empty for the
                // real on-screen frame — see `hidden_windows`'s own doc
                // comment above.
                if hidden_windows.contains(window) {
                    continue;
                }

                // Border first (spitfire.border, if this window has one) —
                // pushed in front of *this* window's own content (needed so
                // a nonzero radius's corner mask actually covers the
                // window's own square corners, not the other way around),
                // but as part of *this* window's turn in the top-to-bottom
                // loop — so once a window further down the stack takes its
                // turn afterward, both this window's content *and* its
                // border already sit in front of that, correctly. Fixes a
                // real bug: the old code inserted every window's border in
                // one batch at the very front of the whole render, always —
                // correct only as long as a border genuinely never overlaps
                // anything but its own window's square corners, which
                // stopped being true the moment some *other* window (in
                // practice, a floating popup) sat on top of a tiled
                // window's border strip. Confirmed via a zoomed `grim`
                // capture at the time: a floating popup overlapping the
                // seam between two tiled windows showed a tiled window's
                // border strip cutting straight across it, on top, despite
                // the popup being the actually-focused, actually-topmost
                // window.
                if let Some(b) = borders.iter().find(|b| &b.window == window) {
                    let border_elements = border_elements_for::<R>(
                        b,
                        border_width,
                        border_radius,
                        border_active,
                        border_inactive,
                        output_scale,
                        border_cache,
                        corner_masks,
                        renderer,
                    );
                    output_render_elements
                        .extend(border_elements.into_iter().map(OutputRenderElements::from));
                }

                if let Some(anim) = anims.iter().find(|a| &a.window == window) {
                    let elements = constrain_space_element_no_crop(
                        renderer,
                        window,
                        anim.target.loc,
                        anim.alpha,
                        output_scale,
                        anim.target,
                        behavior,
                    );
                    output_render_elements.extend(elements.map(OutputRenderElements::Anim));
                } else {
                    // Same physical-location formula `Space`'s own internal
                    // element wrapper uses (smithay's `desktop::space::mod.rs`,
                    // `InnerElement::render_location`), `output_geo` included
                    // for when this crate grows multi-output — so a
                    // non-animating window renders identically to the
                    // blanket-call path above, even on a frame where some
                    // *other* window is animating.
                    let Some(loc) = space.element_location(window) else {
                        continue;
                    };
                    let render_loc = (loc - SpaceElement::geometry(window).loc) - output_geo.loc;
                    let elements: Vec<WindowRenderElement<R>> =
                        AsRenderElements::<R>::render_elements(
                            window,
                            renderer,
                            render_loc.to_physical_precise_round(output_scale),
                            output_scale,
                            1.0,
                        );
                    output_render_elements.extend(
                        elements
                            .into_iter()
                            .map(|e| OutputRenderElements::Window(Wrap::from(e))),
                    );
                }

                // spitfire.rule({ blur = true }) — pushed *after* this
                // window's own content above (border, then content, then
                // this), so in the front-to-back push order every other
                // element in this loop already relies on, it lands behind
                // that content (translucent parts blend over it) but still
                // in front of whatever the next iteration down the stack
                // pushes. See `crate::blur`'s doc comment for how `buffer`
                // got built.
                if let Some(b) = blur_backdrops.iter().find(
                    |b| matches!(&b.target, crate::blur::BlurTarget::Window(w) if w == window),
                ) {
                    if let Ok(element) = MemoryRenderBufferRenderElement::from_buffer(
                        renderer,
                        b.physical_loc.to_f64(),
                        &b.buffer,
                        None,
                        None,
                        Some(b.logical_size),
                        Kind::Unspecified,
                    ) {
                        output_render_elements.push(OutputRenderElements::Blur(element));
                    }
                }

                // spitfire.shadow: behind everything else of this window's.
                if let Some(pieces) = borders
                    .iter()
                    .find(|b| &b.window == window)
                    .and_then(|b| b.shadow.as_ref())
                {
                    let elements = crate::shadow::shadow_elements(
                        pieces,
                        output_scale,
                        Some(&mut *border_cache),
                        renderer,
                    );
                    output_render_elements
                        .extend(elements.into_iter().map(OutputRenderElements::from));
                }
            }

            // Lower band (`Layer::Bottom`/`Background`, e.g. a wallpaper
            // client) — pushed last, so it lands behind every window's
            // content and border above, not in front of them.
            output_render_elements.extend(layer_shell_elements(
                renderer,
                output,
                output_scale,
                &[Layer::Bottom, Layer::Background],
                &[],
            ));
        }
        // Unconditional regardless of which branch above ran — even a frame
        // that drew zero border elements (border disabled, or the idle fast
        // path) needs this to reclaim any buffers a *previous* frame with
        // borders left behind (`spitfire.border.width` can change live via
        // `spitfire.reload()`).
        border_cache.finish_frame();

        (output_render_elements, CLEAR_COLOR)
    }
}

#[allow(clippy::too_many_arguments)]
#[cfg(feature = "winit")]
pub(crate) fn render_output<'a, 'd, R>(
    output: &'a Output,
    space: &'a Space<WindowElement>,
    custom_elements: impl IntoIterator<Item = CustomRenderElements<R>>,
    renderer: &'a mut R,
    framebuffer: &'a mut R::Framebuffer<'_>,
    damage_tracker: &'d mut OutputDamageTracker,
    age: usize,
    show_window_preview: bool,
    lock_view: LockView<'_>,
    overview: Option<&crate::overview::Scene>,
    borders: &[BorderRect],
    border_width: i32,
    border_radius: i32,
    border_active: Color32F,
    border_inactive: Color32F,
    border_cache: &mut RectCache,
    corner_masks: &mut CornerMaskCache,
    anims: &[AnimatedWindow],
    blur_backdrops: &[crate::blur::BlurBackdrop],
) -> Result<RenderOutputResult<'d>, OutputDamageTrackerError<R::Error>>
where
    R: Renderer + ImportAll + ImportMem + crate::clip::ClipRenderer,
    R::TextureId: Send + Clone + 'static,
{
    let (elements, clear_color) = if let Some(scene) = overview.filter(|_| !lock_view.is_locked()) {
        overview_elements(
            output,
            renderer,
            custom_elements,
            scene,
            border_active,
            border_cache,
        )
    } else {
        output_elements(
            output,
            space,
            custom_elements,
            renderer,
            show_window_preview,
            lock_view,
            borders,
            border_width,
            border_radius,
            border_active,
            border_inactive,
            border_cache,
            corner_masks,
            anims,
            // The real on-screen frame never hides a window — only
            // `crate::screencopy`'s own direct `output_elements` call populates
            // this, from `hide_from_capture` rule matches.
            &[],
            blur_backdrops,
        )
    };
    damage_tracker.render_output(renderer, framebuffer, age, &elements, clear_color)
}
