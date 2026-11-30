use crate::Rect;

/// The scrolling layout ("paper", Niri's default): every window is a
/// full-height column, `widths[i]` of the area wide (a fraction), side by
/// side on a strip that can run past the area's edges. `view` is how far
/// the strip is scrolled (logical pixels from its start to the area's
/// left edge); it moves only as much as needed to show the `focused`
/// column whole, as Niri's `center-focused-column "never"`, and goes back
/// to 0 when everything fits.
///
/// Columns outside the view get rectangles outside the area; whoever
/// places them decides what that means (spitfire just maps them there,
/// off screen).
pub fn arrange(
    widths: &[f64],
    area: Rect,
    gap_outer: i32,
    gap_inner: i32,
    focused: Option<usize>,
    view: &mut i32,
) -> Vec<Rect> {
    if widths.is_empty() {
        *view = 0;
        return Vec::new();
    }
    let area = area.shrink(gap_outer);
    // A fraction of the area, so that columns whose fractions add up to 1
    // fill it exactly, gaps included.
    let width = |frac: f64| {
        let frac = frac.clamp(0.05, 1.0);
        ((frac * (area.w + gap_inner) as f64).round() as i32 - gap_inner).max(1)
    };
    let mut starts = Vec::with_capacity(widths.len());
    let mut x = 0;
    for &frac in widths {
        starts.push(x);
        x += width(frac) + gap_inner;
    }
    let strip = x - gap_inner;

    if strip <= area.w {
        *view = 0;
    } else {
        if let Some(i) = focused.filter(|&i| i < widths.len()) {
            let (left, right) = (starts[i], starts[i] + width(widths[i]));
            if left < *view {
                *view = left;
            } else if right > *view + area.w {
                *view = right - area.w;
            }
        }
        *view = (*view).clamp(0, strip - area.w);
    }

    widths
        .iter()
        .zip(&starts)
        .map(|(&frac, &start)| Rect::new(area.x + start - *view, area.y, width(frac), area.h))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn area() -> Rect {
        Rect::new(0, 0, 1000, 600)
    }

    #[test]
    fn two_halves_fill_the_area_exactly() {
        let mut view = 0;
        let rects = arrange(&[0.5, 0.5], area(), 0, 10, Some(0), &mut view);
        assert_eq!(rects[0], Rect::new(0, 0, 495, 600));
        assert_eq!(rects[1], Rect::new(505, 0, 495, 600));
        assert_eq!(view, 0);
    }

    #[test]
    fn focusing_a_column_off_to_the_right_scrolls_just_enough() {
        let mut view = 0;
        let rects = arrange(&[0.5, 0.5, 0.5], area(), 0, 10, Some(2), &mut view);
        // The third column ends exactly at the area's right edge.
        assert_eq!(rects[2].x + rects[2].w, 1000);
        assert_eq!(view, 505);
        // The first is now (partly) off to the left.
        assert!(rects[0].x < 0);
    }

    #[test]
    fn the_view_stays_put_while_the_focused_column_is_visible() {
        let mut view = 505;
        arrange(&[0.5, 0.5, 0.5], area(), 0, 10, Some(1), &mut view);
        assert_eq!(view, 505);
        arrange(&[0.5, 0.5, 0.5], area(), 0, 10, Some(0), &mut view);
        assert_eq!(view, 0);
    }

    #[test]
    fn everything_fitting_resets_the_view() {
        let mut view = 300;
        arrange(&[0.3, 0.3], area(), 0, 10, Some(1), &mut view);
        assert_eq!(view, 0);
    }

    #[test]
    fn outer_gap_insets_the_strip() {
        let mut view = 0;
        let rects = arrange(&[1.0], area(), 8, 10, Some(0), &mut view);
        assert_eq!(rects[0], Rect::new(8, 8, 984, 584));
    }
}
