//! Rounded window corners: with `spitfire.border.radius > 0`, a window's
//! own content is clipped to a rounded rectangle, the way Niri's
//! `clip-to-geometry` does, instead of its square corners showing outside
//! the rounded border.
//!
//! [`Clipped`] wraps one of the window's texture elements (a surface of its
//! toplevel tree, or the backdrop behind it) and draws it with a custom
//! texture shader that fades out everything outside the rounded rectangle.
//! Smithay only lets a custom shader replace the fragment stage, which
//! sees texture coordinates (`v_coords`), so the element passes the
//! inverse of the texture matrix Smithay builds (see its
//! `build_texture_mat`): `p = v_coords * map.xy + map.zw` is the fragment's
//! position in pixels from the element's top-left corner. That keeps the
//! clip independent of the output's own transform and framebuffer
//! orientation.
//!
//! The rectangle is stored relative to the element's own size, so it
//! follows the element through `spitfire.anim`'s rescale and relocate
//! wrappers. Buffers with a rotated or flipped transform aren't clipped
//! (they draw as before); neither are popups, which belong outside.

use smithay::{
    backend::renderer::{
        element::{Element, Id, Kind, RenderElement, UnderlyingStorage},
        gles::{
            GlesError, GlesFrame, GlesRenderer, GlesTexProgram, Uniform, UniformName, UniformType,
        },
        utils::{CommitCounter, DamageSet, OpaqueRegions},
        Renderer,
    },
    utils::{Buffer as BufferCoords, Physical, Point, Rectangle, Scale, Size, Transform},
};

/// A renderer whose frames are GLES frames underneath, so [`Clipped`] can
/// swap in its shader: `GlesRenderer` itself (winit), and the udev
/// backend's `MultiRenderer` (see udev.rs).
pub trait ClipRenderer: Renderer {
    fn clip_gles_renderer(&mut self) -> Option<&mut GlesRenderer>;
    fn clip_gles_frame<'a, 'f, 'b>(
        frame: &'a mut Self::Frame<'f, 'b>,
    ) -> Option<&'a mut GlesFrame<'f, 'b>>;
}

impl ClipRenderer for GlesRenderer {
    fn clip_gles_renderer(&mut self) -> Option<&mut GlesRenderer> {
        Some(self)
    }
    fn clip_gles_frame<'a, 'f, 'b>(
        frame: &'a mut Self::Frame<'f, 'b>,
    ) -> Option<&'a mut GlesFrame<'f, 'b>> {
        Some(frame)
    }
}

const CLIP_FRAG_SHADER: &str = r#"
#version 100

//_DEFINES_

#if defined(EXTERNAL)
#extension GL_OES_EGL_image_external : require
#endif

precision highp float;
#if defined(EXTERNAL)
uniform samplerExternalOES tex;
#else
uniform sampler2D tex;
#endif

uniform float alpha;
varying vec2 v_coords;

#if defined(DEBUG_FLAGS)
uniform float tint;
#endif

// p = v_coords * clip_map.xy + clip_map.zw: pixels from the element's
// top-left corner.
uniform vec4 clip_map;
// The rounded rectangle, in the same pixels: left, top, right, bottom.
uniform vec4 clip_rect;
uniform float clip_radius;

void main() {
    vec4 color = texture2D(tex, v_coords);

#if defined(NO_ALPHA)
    color = vec4(color.rgb, 1.0) * alpha;
#else
    color = color * alpha;
#endif

    vec2 p = v_coords * clip_map.xy + clip_map.zw;
    vec2 inner = clamp(p, clip_rect.xy + clip_radius, clip_rect.zw - clip_radius);
    float d = length(p - inner) - clip_radius;
    color = color * clamp(0.5 - d, 0.0, 1.0);

#if defined(DEBUG_FLAGS)
    if (tint == 1.0)
        color = vec4(0.0, 0.2, 0.0, 0.2) + color * 0.8;
#endif

    gl_FragColor = color;
}
"#;

#[derive(Clone)]
struct ClipProgram(GlesTexProgram);

/// The clip shader for `renderer`'s GL context, compiled on first use.
pub fn clip_program<R: ClipRenderer>(renderer: &mut R) -> Option<GlesTexProgram> {
    let gles = renderer.clip_gles_renderer()?;
    if let Some(program) = gles.egl_context().user_data().get::<ClipProgram>() {
        return Some(program.0.clone());
    }
    let program = gles
        .compile_custom_texture_shader(
            CLIP_FRAG_SHADER,
            &[
                UniformName::new("clip_map", UniformType::_4f),
                UniformName::new("clip_rect", UniformType::_4f),
                UniformName::new("clip_radius", UniformType::_1f),
            ],
        )
        .map_err(|err: GlesError| tracing::warn!(?err, "rounded corners: shader failed to compile"))
        .ok()?;
    gles.egl_context()
        .user_data()
        .insert_if_missing(|| ClipProgram(program.clone()));
    Some(program)
}

/// `inner` drawn clipped to a rounded rectangle. See the module docs.
#[derive(Debug)]
pub struct Clipped<E> {
    inner: E,
    program: GlesTexProgram,
    /// The rectangle relative to the element's geometry when built:
    /// left, top, right, bottom as fractions of its width/height.
    rect: [f64; 4],
    /// Corner radius as a fraction of the element's width when built.
    radius: f64,
    /// The size of the texture `inner` draws, and whether it is stored
    /// upside down (`buffer_y_inverted`).
    tex_size: Size<i32, BufferCoords>,
    y_inverted: bool,
}

impl<E: Element> Clipped<E> {
    /// Wraps `inner`, drawn at `scale`, so it is clipped to `rect` (output
    /// physical coordinates) with corners of `radius` physical pixels.
    pub fn new(
        inner: E,
        program: GlesTexProgram,
        scale: Scale<f64>,
        rect: Rectangle<f64, Physical>,
        radius: f64,
        tex_size: Size<i32, BufferCoords>,
        y_inverted: bool,
    ) -> Self {
        let geo = inner.geometry(scale).to_f64();
        let (w, h) = (geo.size.w.max(1.0), geo.size.h.max(1.0));
        let rect = [
            (rect.loc.x - geo.loc.x) / w,
            (rect.loc.y - geo.loc.y) / h,
            (rect.loc.x + rect.size.w - geo.loc.x) / w,
            (rect.loc.y + rect.size.h - geo.loc.y) / h,
        ];
        Clipped {
            inner,
            program,
            rect,
            radius: radius / w,
            tex_size,
            y_inverted,
        }
    }

    /// The rounded rectangle and radius, in pixels from the top-left of an
    /// element currently `size` big.
    fn rect_px(&self, size: Size<i32, Physical>) -> ([f32; 4], f32) {
        let (w, h) = (size.w as f64, size.h as f64);
        let rect = [
            (self.rect[0] * w) as f32,
            (self.rect[1] * h) as f32,
            (self.rect[2] * w) as f32,
            (self.rect[3] * h) as f32,
        ];
        let radius = (self.radius * w)
            .min((rect[2] - rect[0]) as f64 / 2.0)
            .min((rect[3] - rect[1]) as f64 / 2.0)
            .max(0.0);
        (rect, radius as f32)
    }
}

impl<E: Element> Element for Clipped<E> {
    fn id(&self) -> &Id {
        self.inner.id()
    }
    fn current_commit(&self) -> CommitCounter {
        self.inner.current_commit()
    }
    fn location(&self, scale: Scale<f64>) -> Point<i32, Physical> {
        self.inner.location(scale)
    }
    fn src(&self) -> Rectangle<f64, BufferCoords> {
        self.inner.src()
    }
    fn transform(&self) -> Transform {
        self.inner.transform()
    }
    fn geometry(&self, scale: Scale<f64>) -> Rectangle<i32, Physical> {
        self.inner.geometry(scale)
    }
    fn damage_since(
        &self,
        scale: Scale<f64>,
        commit: Option<CommitCounter>,
    ) -> DamageSet<i32, Physical> {
        self.inner.damage_since(scale, commit)
    }
    /// The inner element's opaque regions minus the corners, which are
    /// now (partly) transparent: otherwise whatever lies behind them would
    /// be skipped as hidden.
    fn opaque_regions(&self, scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        let regions = self.inner.opaque_regions(scale);
        let size = self.geometry(scale).size;
        let (rect, radius) = self.rect_px(size);
        let r = radius.ceil() as i32;
        let (l, t, ri, b) = (
            rect[0].floor() as i32,
            rect[1].floor() as i32,
            rect[2].ceil() as i32,
            rect[3].ceil() as i32,
        );
        let cut: [Rectangle<i32, Physical>; 4] = [
            Rectangle::new((l, t).into(), (r, r).into()),
            Rectangle::new((ri - r, t).into(), (r, r).into()),
            Rectangle::new((l, b - r).into(), (r, r).into()),
            Rectangle::new((ri - r, b - r).into(), (r, r).into()),
        ];
        // Also everything outside the rectangle (client-side shadows).
        let inside = Rectangle::new((l, t).into(), (ri - l, b - t).into());
        regions
            .into_iter()
            .filter_map(|region| region.intersection(inside))
            .flat_map(|region| region.subtract_rects(cut))
            .collect()
    }
    fn alpha(&self) -> f32 {
        self.inner.alpha()
    }
    fn kind(&self) -> Kind {
        self.inner.kind()
    }
}

impl<R, E> RenderElement<R> for Clipped<E>
where
    R: ClipRenderer,
    E: RenderElement<R>,
{
    fn draw(
        &self,
        frame: &mut R::Frame<'_, '_>,
        src: Rectangle<f64, BufferCoords>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
        cache: Option<&smithay::utils::user_data::UserDataMap>,
    ) -> Result<(), R::Error> {
        let transform = self.inner.transform();
        let usable = transform == Transform::Normal
            && !self.tex_size.is_empty()
            && src.size.w > 0.0
            && src.size.h > 0.0
            && !dst.size.is_empty();
        let Some(gles) = R::clip_gles_frame(frame).filter(|_| usable) else {
            return self
                .inner
                .draw(frame, src, dst, damage, opaque_regions, cache);
        };

        // Inverse of Smithay's texture matrix for a Normal transform:
        // v = (p * src.size / dst.size + src.loc) / tex, with v.y flipped
        // for y-inverted buffers.
        let (tw, th) = (self.tex_size.w as f64, self.tex_size.h as f64);
        let ax = tw * dst.size.w as f64 / src.size.w;
        let ay = th * dst.size.h as f64 / src.size.h;
        let bx = -src.loc.x * dst.size.w as f64 / src.size.w;
        let by = -src.loc.y * dst.size.h as f64 / src.size.h;
        let map = if self.y_inverted {
            [ax as f32, -ay as f32, bx as f32, (ay + by) as f32]
        } else {
            [ax as f32, ay as f32, bx as f32, by as f32]
        };
        let (rect, radius) = self.rect_px(dst.size);

        gles.override_default_tex_program(
            self.program.clone(),
            vec![
                Uniform::new("clip_map", map),
                Uniform::new("clip_rect", rect),
                Uniform::new("clip_radius", radius),
            ],
        );
        let result = self.inner.draw(frame, src, dst, damage, &[], cache);
        if let Some(gles) = R::clip_gles_frame(frame) {
            gles.clear_tex_program_override();
        }
        let _ = opaque_regions;
        result
    }

    /// Never scanned out directly: that would skip the clipping shader.
    fn underlying_storage(&self, _renderer: &mut R) -> Option<UnderlyingStorage<'_>> {
        None
    }
}

/// Sets every window's corner radius for this frame: `radius` (from
/// `spitfire.border.radius`), or 0 for a fullscreen window. Called next to
/// `crate::blur::sync_blur_flags`, before building the frame's elements.
pub fn sync_corner_radius(
    space: &smithay::desktop::Space<crate::shell::WindowElement>,
    output: &smithay::output::Output,
    radius: i32,
) {
    let fullscreen = output
        .user_data()
        .get::<crate::shell::FullscreenSurface>()
        .and_then(|f| f.get());
    for window in space.elements_for_output(output) {
        let radius = if fullscreen.as_ref() == Some(window) {
            0
        } else {
            radius.max(0)
        };
        window.decoration_state().corner_radius = radius;
    }
}
