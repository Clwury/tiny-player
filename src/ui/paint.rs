use gpui::{Bounds, ContentMask, Pixels, Window, point, px};

/// Use the same edge snapping as GPUI's image and quad primitives.
pub(crate) fn device_bounds(window: &Window, bounds: Bounds<Pixels>) -> Bounds<i32> {
    let snap = |value| (f32::from(window.pixel_snap(value)) * window.scale_factor()).round() as i32;
    Bounds::from_corners(
        point(snap(bounds.left()), snap(bounds.top())),
        point(snap(bounds.right()), snap(bounds.bottom())),
    )
}

pub(crate) fn device_mask(bounds: Bounds<i32>, scale: f32) -> ContentMask<Pixels> {
    // GPUI floors/ceils mask edges. Move them inside their boundary pixels so
    // division by a fractional scale cannot expand a mask into its neighbor.
    // Rasterized coverage is unchanged: all pixel centers remain inside.
    ContentMask {
        bounds: Bounds::from_corners(
            point(
                px((bounds.left() as f32 + 0.25) / scale),
                px((bounds.top() as f32 + 0.25) / scale),
            ),
            point(
                px((bounds.right() as f32 - 0.25) / scale),
                px((bounds.bottom() as f32 - 0.25) / scale),
            ),
        ),
    }
}

/// GPUI splits rounded quads into a plain interior and masked edge strips.
/// Check that their masks cover each expected device pixel exactly once.
#[cfg(test)]
pub(crate) fn assert_quad_coverage(quads: &[&gpui::Quad], expected: Bounds<gpui::ScaledPixels>) {
    fn pixel_bounds(bounds: Bounds<gpui::ScaledPixels>) -> Bounds<i32> {
        // Masks are half-open and sampled at pixel centers.
        let edge = |p: gpui::ScaledPixels| (p.0 - 0.5).ceil() as i32;
        Bounds::from_corners(bounds.origin.map(edge), bounds.bottom_right().map(edge))
    }

    let expected = pixel_bounds(expected);
    let mut masks = Vec::new();
    let mut area = 0;
    for quad in quads {
        let mask = pixel_bounds(quad.bounds.intersect(&quad.content_mask.bounds));
        if mask.is_empty() {
            continue;
        }
        assert_eq!(mask.intersect(&expected), mask);
        assert!(masks.iter().all(|other| !mask.intersects(other)));
        area += mask.size.width * mask.size.height;
        masks.push(mask);
    }
    assert_eq!(area, expected.size.width * expected.size.height);
}
