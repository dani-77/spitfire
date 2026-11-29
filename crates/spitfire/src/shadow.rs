//! `spitfire.shadow` — soft drop shadows behind windows and under chosen
//! layer-shell surfaces (pmMac's popups and OSD, for instance).
//!
//! A shadow is a rounded rectangle blurred with a Gaussian. Computing that
//! for every window size would be wasteful, so it's drawn as a nine-slice:
//! one small tile — the blurred shadow of a rounded rectangle just big
//! enough for its corners and a straight stretch in between — is built on
//! the CPU once per (corner radius, softness, color) and cached. Each
//! shadow then draws the tile's four corners as they are, its one-pixel
//! edge rows/columns stretched along the sides, and a solid rectangle in
//! the middle. Resizing a window never rebuilds anything.
//!
//! `softness` is the blur radius, as in Niri and CSS (`sigma = softness /
//! 2`); `spread` grows the shadow past the window; the offset moves it.

use std::cell::RefCell;

use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            element::{memory::MemoryRenderBuffer, memory::MemoryRenderBufferRenderElement, Kind},
            Color32F, ImportAll, ImportMem, Renderer,
        },
    },
    desktop::layer_map_for_output,
    output::Output,
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{Logical, Physical, Point, Rectangle, Scale, Transform},
};
use spitfire_config::{LayerShadow, ShadowSpec};

use crate::render::{hex_to_color32f, CustomRenderElements, RectCache};

/// Everything needed to draw one shadow.
#[derive(Debug, Clone)]
pub struct ShadowPieces {
    tile: MemoryRenderBuffer,
    /// Corner size, in tile pixels (logical pixels).
    corner: i32,
    /// The whole shadow, blur included, in output logical coordinates.
    rect: Rectangle<i32, Logical>,
    /// The fully covered middle's color (premultiplied).
    color: Color32F,
    /// What casts the shadow, in output logical coordinates, and its
    /// corner radius.
    caster: Rectangle<i32, Logical>,
    caster_radius: i32,
}

type TileKey = (i32, i32, u32);

/// Built tiles, keyed by (corner radius, softness, color). A handful at
/// most: tiled/floating, focused/unfocused, and each layer rule.
#[derive(Debug, Default)]
pub struct ShadowCache {
    tiles: RefCell<Vec<(TileKey, MemoryRenderBuffer, i32)>>,
}

impl ShadowCache {
    /// The shadow for something occupying `geometry` (output logical
    /// coordinates) with corners of `radius`, or `None` if it would be
    /// invisible.
    pub fn pieces(
        &self,
        geometry: Rectangle<i32, Logical>,
        radius: i32,
        spec: &ShadowSpec,
        color: u32,
    ) -> Option<ShadowPieces> {
        let color32 = hex_to_color32f(color);
        if color32.a() <= 0.0 || geometry.size.w <= 0 || geometry.size.h <= 0 {
            return None;
        }
        let spread = spec.spread;
        let radius = (radius + spread).max(0);
        let softness = spec.softness.max(0);
        let key = (radius, softness, color);

        let mut tiles = self.tiles.borrow_mut();
        let (tile, corner) = match tiles.iter().find(|(k, _, _)| *k == key) {
            Some((_, tile, corner)) => (tile.clone(), *corner),
            None => {
                let (bytes, side, corner) = build_tile(radius, softness, color32);
                let tile = MemoryRenderBuffer::from_slice(
                    &bytes,
                    Fourcc::Argb8888,
                    (side, side),
                    1,
                    Transform::Normal,
                    None,
                );
                if tiles.len() >= 16 {
                    tiles.remove(0);
                }
                tiles.push((key, tile.clone(), corner));
                (tile, corner)
            }
        };

        // The shape casting the shadow: the window grown by `spread` and
        // moved by the offset. The blur reaches `softness` beyond it.
        let shape: Rectangle<i32, Logical> = Rectangle::new(
            (
                geometry.loc.x - spread + spec.offset_x,
                geometry.loc.y - spread + spec.offset_y,
            )
                .into(),
            (geometry.size.w + 2 * spread, geometry.size.h + 2 * spread).into(),
        );
        if shape.size.w <= 0 || shape.size.h <= 0 {
            return None;
        }
        let rect: Rectangle<i32, Logical> = Rectangle::new(
            (shape.loc.x - softness, shape.loc.y - softness).into(),
            (shape.size.w + 2 * softness, shape.size.h + 2 * softness).into(),
        );
        Some(ShadowPieces {
            tile,
            corner,
            rect,
            color: color32,
            caster: geometry,
            caster_radius: (radius - spread).max(0),
        })
    }
}

/// The nine-slice tile: a `(radius + 2 * softness) * 2 + 1` square holding
/// the blurred shadow of a rounded rectangle inset by `softness`, so its
/// corners hold the whole corner falloff and its middle row/column the
/// straight edge's. Returns BGRA bytes, the side, and the corner size.
fn build_tile(radius: i32, softness: i32, color: Color32F) -> (Vec<u8>, i32, i32) {
    let corner = radius + 2 * softness;
    let side = corner * 2 + 1;
    let n = side as usize;

    // The unblurred shape, antialiased.
    let lo = softness as f32;
    let hi = (side - softness) as f32;
    let r = radius as f32;
    let mut alpha = vec![0f32; n * n];
    for y in 0..n {
        for x in 0..n {
            let px = x as f32 + 0.5;
            let py = y as f32 + 0.5;
            // Distance outside the rounded rectangle (negative inside).
            let cx = px.clamp(lo + r, hi - r);
            let cy = py.clamp(lo + r, hi - r);
            let d = ((px - cx).powi(2) + (py - cy).powi(2)).sqrt() - r;
            alpha[y * n + x] = (0.5 - d).clamp(0.0, 1.0);
        }
    }

    // Separable Gaussian, sigma = softness / 2.
    if softness > 0 {
        let sigma = softness as f32 / 2.0;
        let reach = (sigma * 3.0).ceil() as i32;
        let kernel: Vec<f32> = (-reach..=reach)
            .map(|i| (-(i * i) as f32 / (2.0 * sigma * sigma)).exp())
            .collect();
        let sum: f32 = kernel.iter().sum();
        let kernel: Vec<f32> = kernel.iter().map(|k| k / sum).collect();
        let blur = |src: &[f32], horizontal: bool| -> Vec<f32> {
            let mut out = vec![0f32; n * n];
            for y in 0..n {
                for x in 0..n {
                    let mut acc = 0.0;
                    for (k, weight) in kernel.iter().enumerate() {
                        let o = k as i32 - reach;
                        let (sx, sy) = if horizontal {
                            (x as i32 + o, y as i32)
                        } else {
                            (x as i32, y as i32 + o)
                        };
                        if sx >= 0 && sy >= 0 && (sx as usize) < n && (sy as usize) < n {
                            acc += weight * src[sy as usize * n + sx as usize];
                        }
                    }
                    out[y * n + x] = acc;
                }
            }
            out
        };
        alpha = blur(&blur(&alpha, true), false);
    }

    let mut bytes = vec![0u8; n * n * 4];
    for (i, a) in alpha.iter().enumerate() {
        let a = a.clamp(0.0, 1.0);
        bytes[i * 4] = (color.b() * a * 255.0).round() as u8;
        bytes[i * 4 + 1] = (color.g() * a * 255.0).round() as u8;
        bytes[i * 4 + 2] = (color.r() * a * 255.0).round() as u8;
        bytes[i * 4 + 3] = (color.a() * a * 255.0).round() as u8;
    }
    (bytes, side, corner)
}

/// The render elements for `pieces`, in no particular order among
/// themselves (they don't overlap). Only the parts outside the caster are
/// drawn, as Niri does, so translucent windows and panels don't show a
/// dark shadow through them. `rects` provides the fully covered middle's
/// solid buffer, as for borders; without it the middle is never drawn.
pub fn shadow_elements<R>(
    pieces: &ShadowPieces,
    output_scale: Scale<f64>,
    rects: Option<&mut RectCache>,
    renderer: &mut R,
) -> Vec<CustomRenderElements<R>>
where
    R: Renderer + ImportAll + ImportMem,
    R::TextureId: Send + Clone + 'static,
{
    let rect = pieces.rect;
    // A shadow smaller than two corners: shrink the corners to fit.
    let c = pieces.corner.min(rect.size.w / 2).min(rect.size.h / 2);
    if c <= 0 {
        return Vec::new();
    }
    let side = pieces.corner * 2 + 1;
    let far = (side - c) as f64;
    let c_f = c as f64;
    let mid = pieces.corner as f64;
    let inner_w = rect.size.w - 2 * c;
    let inner_h = rect.size.h - 2 * c;

    // (source in the tile, destination in output logical coordinates)
    let mut slices: Vec<(Rectangle<f64, Logical>, Rectangle<i32, Logical>)> = vec![
        // corners
        (
            Rectangle::new((0.0, 0.0).into(), (c_f, c_f).into()),
            Rectangle::new(rect.loc, (c, c).into()),
        ),
        (
            Rectangle::new((far, 0.0).into(), (c_f, c_f).into()),
            Rectangle::new(
                (rect.loc.x + rect.size.w - c, rect.loc.y).into(),
                (c, c).into(),
            ),
        ),
        (
            Rectangle::new((0.0, far).into(), (c_f, c_f).into()),
            Rectangle::new(
                (rect.loc.x, rect.loc.y + rect.size.h - c).into(),
                (c, c).into(),
            ),
        ),
        (
            Rectangle::new((far, far).into(), (c_f, c_f).into()),
            Rectangle::new(
                (rect.loc.x + rect.size.w - c, rect.loc.y + rect.size.h - c).into(),
                (c, c).into(),
            ),
        ),
    ];
    if inner_w > 0 {
        slices.push((
            Rectangle::new((mid, 0.0).into(), (1.0, c_f).into()),
            Rectangle::new((rect.loc.x + c, rect.loc.y).into(), (inner_w, c).into()),
        ));
        slices.push((
            Rectangle::new((mid, far).into(), (1.0, c_f).into()),
            Rectangle::new(
                (rect.loc.x + c, rect.loc.y + rect.size.h - c).into(),
                (inner_w, c).into(),
            ),
        ));
    }
    if inner_h > 0 {
        slices.push((
            Rectangle::new((0.0, mid).into(), (c_f, 1.0).into()),
            Rectangle::new((rect.loc.x, rect.loc.y + c).into(), (c, inner_h).into()),
        ));
        slices.push((
            Rectangle::new((far, mid).into(), (c_f, 1.0).into()),
            Rectangle::new(
                (rect.loc.x + rect.size.w - c, rect.loc.y + c).into(),
                (c, inner_h).into(),
            ),
        ));
    }

    // Nothing is drawn behind the caster itself, as with Niri's
    // shadows: a translucent window or panel would show it through. Only
    // outside its rounded corners, where the caster is transparent, does
    // the shadow reach inside its rectangle: one strip per row follows the
    // arc there.
    let r = pieces
        .caster_radius
        .min(pieces.caster.size.w / 2)
        .min(pieces.caster.size.h / 2);
    let cr = pieces.caster;
    let mut corner_strips: Vec<Rectangle<i32, Logical>> = Vec::new();
    for y in 0..r {
        // How far the arc is from the caster's side on this row.
        let dy = r as f64 - y as f64 - 0.5;
        let w = (r as f64 - (r as f64 * r as f64 - dy * dy).max(0.0).sqrt()).round() as i32;
        if w <= 0 {
            continue;
        }
        let top = cr.loc.y + y;
        let bottom = cr.loc.y + cr.size.h - 1 - y;
        let left = cr.loc.x;
        let right = cr.loc.x + cr.size.w - w;
        for (x, y) in [(left, top), (right, top), (left, bottom), (right, bottom)] {
            corner_strips.push(Rectangle::new((x, y).into(), (w, 1).into()));
        }
    }
    let outside = |dst: Rectangle<i32, Logical>| -> Vec<Rectangle<i32, Logical>> {
        let mut parts: Vec<Rectangle<i32, Logical>> = dst
            .subtract_rect(cr)
            .into_iter()
            .filter(|part| part.size.w > 0 && part.size.h > 0)
            .collect();
        parts.extend(
            corner_strips
                .iter()
                .filter_map(|strip| strip.intersection(dst)),
        );
        parts
    };

    let mut elements = Vec::with_capacity(slices.len() + 1);
    for (src, dst) in slices {
        let fx = src.size.w / dst.size.w.max(1) as f64;
        let fy = src.size.h / dst.size.h.max(1) as f64;
        for part in outside(dst) {
            let part_src: Rectangle<f64, Logical> = Rectangle::new(
                (
                    src.loc.x + (part.loc.x - dst.loc.x) as f64 * fx,
                    src.loc.y + (part.loc.y - dst.loc.y) as f64 * fy,
                )
                    .into(),
                (part.size.w as f64 * fx, part.size.h as f64 * fy).into(),
            );
            let loc: Point<f64, Physical> = part.loc.to_f64().to_physical(output_scale);
            if let Ok(element) = MemoryRenderBufferRenderElement::from_buffer(
                renderer,
                loc,
                &pieces.tile,
                None,
                Some(part_src),
                Some(part.size),
                Kind::Unspecified,
            ) {
                elements.push(CustomRenderElements::CornerMask(element));
            }
        }
    }
    let middle: Rectangle<i32, Logical> = Rectangle::new(
        (rect.loc.x + c, rect.loc.y + c).into(),
        (inner_w, inner_h).into(),
    );
    if let (Some(rects), true) = (rects, inner_w > 0 && inner_h > 0) {
        for part in outside(middle) {
            let buffer = rects.next(part.size, pieces.color);
            let loc: Point<i32, Physical> =
                part.loc.to_f64().to_physical(output_scale).to_i32_round();
            elements.push(CustomRenderElements::Solid(
                smithay::backend::renderer::element::solid::SolidColorRenderElement::from_buffer(
                    buffer,
                    loc,
                    output_scale,
                    1.0,
                    Kind::Unspecified,
                ),
            ));
        }
    }
    elements
}

/// Shadows under this output's layer surfaces, by `spitfire.shadow.layers`
/// rule. Kept in the output's user data by the render loops
/// (`update_layer_shadows`) and read by `render::layer_shell_elements`.
#[derive(Debug, Default)]
pub struct LayerShadows(pub RefCell<Vec<(WlSurface, ShadowPieces)>>);

/// Recomputes `output`'s layer shadows from `rules`.
pub fn update_layer_shadows(output: &Output, rules: &[LayerShadow], cache: &ShadowCache) {
    output.user_data().insert_if_missing(LayerShadows::default);
    let shadows = output.user_data().get::<LayerShadows>().unwrap();
    let mut shadows = shadows.0.borrow_mut();
    shadows.clear();
    if rules.is_empty() {
        return;
    }
    let map = layer_map_for_output(output);
    for layer in map.layers() {
        let Some(rule) = rules.iter().find(|r| r.namespace == layer.namespace()) else {
            continue;
        };
        let Some(geometry) = map.layer_geometry(layer) else {
            continue;
        };
        if let Some(pieces) = cache.pieces(geometry, rule.radius, &rule.spec, rule.spec.color) {
            shadows.push((layer.wl_surface().clone(), pieces));
        }
    }
}

/// `output`'s current layer shadow for `surface`, if any.
pub fn layer_shadow(output: &Output, surface: &WlSurface) -> Option<ShadowPieces> {
    let shadows = output.user_data().get::<LayerShadows>()?;
    let shadows = shadows.0.borrow();
    shadows
        .iter()
        .find(|(s, _)| s == surface)
        .map(|(_, p)| p.clone())
}
