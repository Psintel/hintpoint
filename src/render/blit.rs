//! Integer fast paths for axis-aligned rectangles on a premultiplied RGBA8 buffer (the same
//! memory layout as `tiny_skia::Pixmap`), and the swizzle to Wayland `ARGB8888`.
//!
//! These are equivalent to tiny-skia's `fill_rect` without anti-aliasing, but avoid the raster
//! pipeline setup; the overlay is made almost entirely of such rectangles.

/// Blend a straight-alpha RGBA8 color onto a premultiplied RGBA8 rectangle.
///
/// `(x0, y0)` and `(x1, y1)` are opposite corners in buffer pixels; they are clipped to the buffer.
#[allow(clippy::too_many_arguments)]
pub fn blend_rect_solid(
    buf: &mut [u8],
    stride_w: u32,
    buf_h: u32,
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    rgba: [u8; 4],
) {
    let (cx0, cy0, cx1, cy1) = clip(stride_w, buf_h, x0, y0, x1, y1);
    if cx0 >= cx1 || cy0 >= cy1 {
        return;
    }
    let a = u32::from(rgba[3]);
    if a == 0 {
        return;
    }
    if a == 255 {
        write_rect_solid(buf, stride_w, buf_h, cx0, cy0, cx1, cy1, rgba);
        return;
    }

    let inv_a = 255 - a;
    let sr = u32::from(rgba[0]) * a;
    let sg = u32::from(rgba[1]) * a;
    let sb = u32::from(rgba[2]) * a;
    let sa = a * 255;
    let row_bytes = (cx1 - cx0) as usize * 4;
    for y in cy0..cy1 {
        let start = (y * stride_w as i32 + cx0) as usize * 4;
        let row = &mut buf[start..start + row_bytes];
        for px in row.as_chunks_mut::<4>().0 {
            px[0] = div255(sr + u32::from(px[0]) * inv_a);
            px[1] = div255(sg + u32::from(px[1]) * inv_a);
            px[2] = div255(sb + u32::from(px[2]) * inv_a);
            px[3] = div255(sa + u32::from(px[3]) * inv_a);
        }
    }
}

/// Overwrite a rectangle with a premultiplied RGBA8 pixel (no blending).
#[allow(clippy::too_many_arguments)]
pub fn write_rect_solid(
    buf: &mut [u8],
    stride_w: u32,
    buf_h: u32,
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    premul: [u8; 4],
) {
    let (cx0, cy0, cx1, cy1) = clip(stride_w, buf_h, x0, y0, x1, y1);
    if cx0 >= cx1 || cy0 >= cy1 {
        return;
    }
    let row_bytes = (cx1 - cx0) as usize * 4;
    for y in cy0..cy1 {
        let start = (y * stride_w as i32 + cx0) as usize * 4;
        for px in buf[start..start + row_bytes].as_chunks_mut::<4>().0 {
            px.copy_from_slice(&premul);
        }
    }
}

/// One-pixel-wide-or-more axis-aligned outline, drawn as four blended rectangles.
#[allow(clippy::too_many_arguments)]
pub fn stroke_rect_solid(
    buf: &mut [u8],
    stride_w: u32,
    buf_h: u32,
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    border_px: i32,
    rgba: [u8; 4],
) {
    let b = border_px.max(0).min((x1 - x0) / 2).min((y1 - y0) / 2);
    if b == 0 {
        return;
    }
    blend_rect_solid(buf, stride_w, buf_h, x0, y0, x1, y0 + b, rgba);
    blend_rect_solid(buf, stride_w, buf_h, x0, y1 - b, x1, y1, rgba);
    blend_rect_solid(buf, stride_w, buf_h, x0, y0 + b, x0 + b, y1 - b, rgba);
    blend_rect_solid(buf, stride_w, buf_h, x1 - b, y0 + b, x1, y1 - b, rgba);
}

/// Convert premultiplied RGBA bytes (`[R, G, B, A]`) to Wayland `ARGB8888` (`[B, G, R, A]` on
/// little-endian). Large buffers are split across threads.
pub fn rgba_to_argb8888(src: &[u8], dst: &mut [u8]) {
    assert_eq!(src.len(), dst.len());
    assert_eq!(src.len() % 4, 0);

    fn swizzle(src: &[u8], dst: &mut [u8]) {
        for (s, d) in src
            .as_chunks::<4>()
            .0
            .iter()
            .zip(dst.as_chunks_mut::<4>().0)
        {
            // Only R and B swap places; tiny-skia's layout is already native-endian u32.
            let px = u32::from_ne_bytes([s[0], s[1], s[2], s[3]]);
            let out = (px & 0xFF00_FF00) | ((px & 0x00FF_00FF).rotate_left(16));
            d.copy_from_slice(&out.to_ne_bytes());
        }
    }

    const PARALLEL_THRESHOLD: usize = 16 * 1024 * 1024;
    let threads = if src.len() >= PARALLEL_THRESHOLD {
        std::thread::available_parallelism()
            .map(|n| n.get().min(4))
            .unwrap_or(1)
    } else {
        1
    };
    if threads <= 1 {
        swizzle(src, dst);
        return;
    }
    let chunk = src.len().div_ceil(threads);
    std::thread::scope(|s| {
        for (sc, dc) in src.chunks(chunk).zip(dst.chunks_mut(chunk)) {
            s.spawn(move || swizzle(sc, dc));
        }
    });
}

#[inline]
fn clip(stride_w: u32, buf_h: u32, x0: i32, y0: i32, x1: i32, y1: i32) -> (i32, i32, i32, i32) {
    let (w, h) = (stride_w as i32, buf_h as i32);
    (
        x0.clamp(0, w),
        y0.clamp(0, h),
        x1.clamp(0, w),
        y1.clamp(0, h),
    )
}

#[inline]
fn div255(v: u32) -> u8 {
    let t = v + 128;
    ((t + (t >> 8)) >> 8).min(255) as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blend_rect_solid_over_and_opaque() {
        let mut buf = vec![0u8; 2 * 2 * 4];
        // Semi-transparent red (a = 128) over transparent black: premultiplied R = 255*128/255, A = 128.
        blend_rect_solid(&mut buf, 2, 2, 0, 0, 1, 1, [255, 0, 0, 128]);
        assert_eq!(&buf[0..4], &[128, 0, 0, 128]);
        assert_eq!(&buf[4..8], &[0, 0, 0, 0]);

        // Opaque overwrite.
        blend_rect_solid(&mut buf, 2, 2, 1, 1, 2, 2, [10, 20, 30, 255]);
        let idx = (2 + 1) * 4;
        assert_eq!(&buf[idx..idx + 4], &[10, 20, 30, 255]);

        // Fully transparent leaves the buffer untouched, and out-of-bounds rects are clipped.
        blend_rect_solid(&mut buf, 2, 2, -5, -5, 9, 9, [99, 99, 99, 0]);
        assert_eq!(&buf[idx..idx + 4], &[10, 20, 30, 255]);
    }

    #[test]
    fn stroke_rect_solid_draws_only_the_outline() {
        let mut buf = vec![0u8; 4 * 4 * 4];
        stroke_rect_solid(&mut buf, 4, 4, 0, 0, 4, 4, 1, [255, 255, 255, 255]);
        let at = |x: usize, y: usize| buf[(y * 4 + x) * 4 + 3];
        assert_eq!(at(0, 0), 255);
        assert_eq!(at(3, 3), 255);
        assert_eq!(at(2, 0), 255, "top edge");
        assert_eq!(at(0, 2), 255, "left edge");
        assert_eq!(at(1, 1), 0, "interior stays untouched");
        assert_eq!(at(2, 2), 0, "interior stays untouched");
    }

    #[test]
    fn rgba_to_argb8888_swizzle_exact() {
        let src = [0x10u8, 0x20, 0x30, 0xFF, 0x00, 0x11, 0x22, 0x80];
        let mut dst = [0u8; 8];
        rgba_to_argb8888(&src, &mut dst);
        assert_eq!(dst, [0x30, 0x20, 0x10, 0xFF, 0x22, 0x11, 0x00, 0x80]);
    }
}
