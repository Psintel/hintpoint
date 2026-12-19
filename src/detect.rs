//! Region detection from a captured frame (spec §5, M4.2): downsample, split the colors into
//! buckets, find the background, and carve out the connected non-background areas as
//! rectangular regions. Pure arithmetic, no ML, linear in the pixel count.
//!
//! The input is a BGRA capture frame in an output's buffer pixels; the output regions are in
//! global logical coordinates, built from the output's origin and the downsample factor.

use crate::layout::Output;
use crate::region::Rect;

/// Split a color into its quantization bucket: the top 4 bits of each channel (16 levels per
/// channel) — enough to tell UI shades apart, coarse enough to survive anti-aliasing.
fn bucket(bgr: [u8; 3]) -> u32 {
    ((bgr[0] as u32 >> 4) << 8) | ((bgr[1] as u32 >> 4) << 4) | (bgr[2] as u32 >> 4)
}

/// Regions found on one output, in global logical coordinates, ranked by area (largest first).
///
/// `downsample` is how many buffer pixels one detection cell spans (8 covers a 3840px-wide
/// buffer with 480 columns — well inside the 4–8× the spec asks for).
pub fn detect_regions(
    pixels: &[u8],
    width: u32,
    height: u32,
    stride: u32,
    output: &Output,
    downsample: u32,
) -> Vec<Rect> {
    let downsample = downsample.max(1);
    let cell_bgr = |cx: u32, cy: u32| -> [u8; 3] {
        // Average the cell's pixels; the stride bounds every row access.
        let (mut b, mut g, mut r) = (0u32, 0u32, 0u32);
        let x0 = cx * downsample;
        let y0 = cy * downsample;
        let x1 = x0 + downsample;
        let y1 = y0 + downsample;
        let mut count = 0u32;
        for y in y0..y1.min(height) {
            for x in x0..x1.min(width) {
                let px = &pixels[(y * stride) as usize + (x * 4) as usize..][..3];
                b += px[0] as u32;
                g += px[1] as u32;
                r += px[2] as u32;
                count += 1;
            }
        }
        if count == 0 {
            return [0, 0, 0];
        }
        [(b / count) as u8, (g / count) as u8, (r / count) as u8]
    };

    let cols = ((width / downsample).max(1)) as usize;
    let rows = ((height / downsample).max(1)) as usize;
    let mut buckets = vec![0u32; cols * rows];
    for cy in 0..rows {
        for cx in 0..cols {
            buckets[cy * cols + cx] = bucket(cell_bgr(cx as u32, cy as u32));
        }
    }

    // A cell is a boundary cell when any 4-neighbor holds a different bucket: window borders,
    // panel edges and text all light up, the inside of a flat-colored surface stays quiet.
    let boundary = |cell: usize| -> bool {
        let cx = (cell % cols) as i32;
        let cy = (cell / cols) as i32;
        let here = buckets[cell];
        for (dx, dy) in [(-1i32, 0i32), (1, 0), (0, -1), (0, 1)] {
            let (nx, ny) = (cx + dx, cy + dy);
            if nx < 0 || ny < 0 || nx >= cols as i32 || ny >= rows as i32 {
                continue;
            }
            if buckets[ny as usize * cols + nx as usize] != here {
                return true;
            }
        }
        false
    };

    // Two kinds of candidates: boundary components (window outlines, text blocks) and the
    // pockets of quiet area they enclose (flat window interiors, images).
    let mut is_boundary: Vec<bool> = (0..cols * rows).map(boundary).collect();

    // Flood the quiet cells reachable from the screen edges: everything quiet that remains is
    // enclosed by boundary cells — a pocket inside some element.
    let mut outside = vec![false; cols * rows];
    let mut stack: Vec<usize> = (0..cols)
        .chain((1..rows.saturating_sub(1)).map(|y| y * cols))
        .chain((rows.saturating_sub(1)) * cols..cols * rows.saturating_sub(1))
        .chain((1..rows.saturating_sub(1)).map(|y| y * cols + cols - 1))
        .filter(|&cell| !is_boundary[cell])
        .collect();
    while let Some(cell) = stack.pop() {
        if outside[cell] {
            continue;
        }
        outside[cell] = true;
        let cx = cell % cols;
        let cy = cell / cols;
        for (dx, dy) in [(-1i32, 0i32), (1, 0), (0, -1), (0, 1)] {
            let (nx, ny) = (cx as i32 + dx, cy as i32 + dy);
            if nx < 0 || ny < 0 || nx >= cols as i32 || ny >= rows as i32 {
                continue;
            }
            let neighbor = ny as usize * cols + nx as usize;
            if !outside[neighbor] && !is_boundary[neighbor] {
                stack.push(neighbor);
            }
        }
    }

    // Quiet pockets: connected areas of enclosed quiet cells.
    let mut pockets: Vec<(u32, u32, u32, u32)> = Vec::new();
    for start in 0..cols * rows {
        if outside[start] || is_boundary[start] {
            continue;
        }
        let (mut x0, mut y0, mut x1, mut y1) = (
            (start % cols) as u32,
            (start / cols) as u32,
            (start % cols) as u32,
            (start / cols) as u32,
        );
        let mut flood = vec![start];
        while let Some(cell) = flood.pop() {
            let cx = cell % cols;
            let cy = cell / cols;
            x0 = x0.min(cx as u32);
            y0 = y0.min(cy as u32);
            x1 = x1.max(cx as u32);
            y1 = y1.max(cy as u32);
            for (dx, dy) in [(-1i32, 0i32), (1, 0), (0, -1), (0, 1)] {
                let (nx, ny) = (cx as i32 + dx, cy as i32 + dy);
                if nx < 0 || ny < 0 || nx >= cols as i32 || ny >= rows as i32 {
                    continue;
                }
                let neighbor = ny as usize * cols + nx as usize;
                if !outside[neighbor] && !is_boundary[neighbor] {
                    outside[neighbor] = true; // visited
                    flood.push(neighbor);
                }
            }
        }
        // Grow the pocket by the ring of boundary cells around it (their bbox frames it).
        pockets.push((x0.saturating_sub(1), y0.saturating_sub(1), x1 + 2, y1 + 2));
    }

    // Connected components (4-neighbor flood fill) of boundary cells; each component's
    // bounding box is a candidate region.
    let mut labels = vec![0u32; cols * rows];
    let mut regions: Vec<(u32, u32, u32, u32)> = Vec::new(); // x0, y0, x1, y1 in cells
    for start in 0..cols * rows {
        if labels[start] != 0 || !is_boundary[start] {
            continue;
        }
        let mut stack = vec![start];
        let (mut x0, mut y0, mut x1, mut y1) = (
            (start % cols) as u32,
            (start / cols) as u32,
            (start % cols) as u32,
            (start / cols) as u32,
        );
        labels[start] = regions.len() as u32 + 1;
        while let Some(cell) = stack.pop() {
            let cx = cell % cols;
            let cy = cell / cols;
            x0 = x0.min(cx as u32);
            y0 = y0.min(cy as u32);
            x1 = x1.max(cx as u32);
            y1 = y1.max(cy as u32);
            for (dx, dy) in [(-1i32, 0i32), (1, 0), (0, -1), (0, 1)] {
                let (nx, ny) = (cx as i32 + dx, cy as i32 + dy);
                if nx < 0 || ny < 0 || nx >= cols as i32 || ny >= rows as i32 {
                    continue;
                }
                let neighbor = ny as usize * cols + nx as usize;
                if labels[neighbor] == 0 && is_boundary[neighbor] {
                    labels[neighbor] = labels[start];
                    stack.push(neighbor);
                }
            }
        }
        regions.push((x0, y0, x1 + 1, y1 + 1));
    }
    let _ = &mut is_boundary;

    // Both candidate kinds join the pool: boundary outlines (windows, text blocks) and the
    // quiet pockets they enclose (flat interiors, images).
    regions.extend(pockets);
    // Drop specks: a real element spans at least 5x5 detection cells (~40x40 px at the usual
    // density); smaller ones are cursor or text noise.
    regions.retain(|&(x0, y0, x1, y1)| (x1 - x0) >= 5 && (y1 - y0) >= 5);

    // Merge overlapping, touching or nearby regions (±2 cells) until nothing merges: window
    // decorations, text panels and toolbars flood-fill into many strips that belong together.
    let mut merged: Vec<(u32, u32, u32, u32)> = regions;
    loop {
        let mut changed = false;
        let mut next: Vec<(u32, u32, u32, u32)> = Vec::new();
        merged.sort_by(|a, b| {
            let area = |r: &(u32, u32, u32, u32)| (r.2 - r.0) * (r.3 - r.1);
            area(b).cmp(&area(a))
        });
        for candidate in merged {
            let grown = (
                candidate.0.saturating_sub(2),
                candidate.1.saturating_sub(2),
                candidate.2 + 2,
                candidate.3 + 2,
            );
            let hit = next
                .iter_mut()
                .find(|m| candidate.0 < m.2 && grown.2 > m.0 && candidate.1 < m.3 && grown.3 > m.1);
            match hit {
                Some(m) => {
                    changed = true;
                    m.0 = m.0.min(candidate.0);
                    m.1 = m.1.min(candidate.1);
                    m.2 = m.2.max(candidate.2);
                    m.3 = m.3.max(candidate.3);
                }
                None => next.push(candidate),
            }
        }
        merged = next;
        if !changed {
            break;
        }
    }

    // Cells back to buffer pixels, then to global logical coordinates. Rects are padded half a
    // cell outward and clamped to the output, and clicks snap inside them anyway (invariant I1).
    let scale = output.render_scale();
    let to_gl = |v: u32| f64::from(v * downsample) / scale;
    merged
        .into_iter()
        .map(|(x0, y0, x1, y1)| {
            let x = output.logical_rect.x + to_gl(x0).max(0.0);
            let y = output.logical_rect.y + to_gl(y0).max(0.0);
            let right = (to_gl(x1) + 1.0).min(output.logical_rect.width);
            let bottom = (to_gl(y1) + 1.0).min(output.logical_rect.height);
            Rect::new(x, y, (right - x).max(24.0), (bottom - y).max(24.0))
        })
        .collect()
}

// ----- edge-based element detection ---------------------------------------------

/// Luma of one BGR pixel.
fn luma(bgr: [u8; 3]) -> u8 {
    let (b, g, r) = (f64::from(bgr[0]), f64::from(bgr[1]), f64::from(bgr[2]));
    (0.299 * r + 0.587 * g + 0.114 * b).round() as u8
}

/// Detect clickable elements by their edges (the wl-kbptr style, implemented from scratch):
/// grayscale, Canny edges, a dilation that fuses an icon's strokes and its label into one
/// blob, then the blobs' boxes, filtered to plausible click targets. This finds buttons and
/// menu rows that have no fill of their own — flat icons and text on any background.
///
/// The frame is an output's buffer pixels; the returned rects are in global logical
/// coordinates, sorted in reading order.
pub fn detect_buttons(
    pixels: &[u8],
    width: u32,
    height: u32,
    stride: u32,
    output: &Output,
) -> Vec<Rect> {
    // Work at half the buffer resolution: half the pixels for Canny, and a 4K screen stays
    // quick. `ds` divides detection pixels into logical ones.
    let ds = 2.0f64.min(output.render_scale() * 2.0);
    let (dw, dh) = (
        (width as f64 / 2.0).max(1.0) as u32,
        (height as f64 / 2.0).max(1.0) as u32,
    );
    let dstride = dw * 4;
    let mut down = vec![0u8; (dstride * dh) as usize];
    for y in 0..dh {
        let sy = (y * 2).min(height - 1);
        for x in 0..dw {
            let sx = (x * 2).min(width - 1);
            let src = &pixels[(sy * stride) as usize + (sx * 4) as usize..][..3];
            let dst = (y * dstride + x * 4) as usize;
            down[dst..dst + 3].copy_from_slice(src);
            down[dst + 3] = 0xff;
        }
    }
    let _ = ds;

    // Grayscale.
    let mut gray = vec![0u8; (dw * dh) as usize];
    for y in 0..dh {
        for x in 0..dw {
            let px = &down[(y * dstride + x * 4) as usize..][..3];
            gray[(y * dw + x) as usize] = luma([px[0], px[1], px[2]]);
        }
    }

    let edges = canny(&gray, dw, dh, 70, 220);

    // Dilate: a rect kernel grows every edge into a band, so an icon's strokes and its label
    // merge into one connected blob. Scaled with the output so a scale-2 screen dilates the
    // same logical amount.
    let scale = output.render_scale();
    let kw = ((3.5 * scale / 2.0).round() as usize).max(1) | 1;
    let kh = ((2.5 * scale / 2.0).round() as usize).max(1) | 1;
    let blobs = dilate(&edges, dw, dh, kw, kh);

    // Connected blobs (8-neighbor: edges are thin, diagonal continuation is real).
    let mut label = vec![0u32; (dw * dh) as usize];
    struct Blob {
        cells: u32,
        x0: u32,
        y0: u32,
        x1: u32,
        y1: u32,
    }
    let mut blobs_out: Vec<Blob> = Vec::new();
    let start_cells: Vec<u32> = (0..dw * dh).filter(|&c| blobs[c as usize]).collect();
    for start in start_cells {
        if label[start as usize] != 0 {
            continue;
        }
        blobs_out.push(Blob {
            cells: 0,
            x0: start % dw,
            y0: start / dw,
            x1: start % dw,
            y1: start / dw,
        });
        let id = blobs_out.len() as u32;
        label[start as usize] = id;
        let mut stack = vec![start];
        while let Some(cell) = stack.pop() {
            let (cx, cy) = (cell % dw, cell / dw);
            let b = blobs_out.last_mut().expect("pushed above");
            b.cells += 1;
            b.x0 = b.x0.min(cx);
            b.y0 = b.y0.min(cy);
            b.x1 = b.x1.max(cx);
            b.y1 = b.y1.max(cy);
            for dy in -1i32..=1 {
                for dx in -1i32..=1 {
                    if dx == 0 && dy == 0 {
                        continue;
                    }
                    let nx = cx as i32 + dx;
                    let ny = cy as i32 + dy;
                    if nx < 0 || ny < 0 || nx >= dw as i32 || ny >= dh as i32 {
                        continue;
                    }
                    let neighbor = (ny as u32) * dw + nx as u32;
                    if label[neighbor as usize] == 0 && blobs[neighbor as usize] {
                        label[neighbor as usize] = id;
                        stack.push(neighbor);
                    }
                }
            }
        }
    }

    // Plausible click targets only, in logical pixels.
    let to_gl = |v: u32| f64::from(v * 2) / scale;
    let mut rects: Vec<(f64, f64, Rect)> = Vec::new();
    for b in &blobs_out {
        let w = to_gl(b.x1 - b.x0 + 1);
        let h = to_gl(b.y1 - b.y0 + 1);
        // A click target: at least an icon button, at most a toolbar strip. Bigger things
        // are windows; smaller ones are title-bar strips and antialiasing noise.
        if !(26.0..=520.0).contains(&w) || !(20.0..=56.0).contains(&h) {
            continue;
        }
        // Tiny specks: a blob of a few edge pixels is noise.
        if b.cells < 30 {
            continue;
        }
        let x = output.logical_rect.x + to_gl(b.x0);
        let y = output.logical_rect.y + to_gl(b.y0);
        rects.push((y + h / 2.0, x + w / 2.0, Rect::new(x, y, w, h)));
    }
    // Reading order, and a cap that keeps the hint grid readable.
    rects.sort_by(|a, b| {
        a.0.partial_cmp(&b.0)
            .unwrap()
            .then(a.1.partial_cmp(&b.1).unwrap())
    });
    rects.truncate(64);
    rects.into_iter().map(|(_, _, r)| r).collect()
}

/// Canny edge detection: Sobel gradients, non-maximum suppression along the gradient,
/// double threshold with hysteresis. `low` and `high` are on the |gx|+|gy| scale (0..1020).
fn canny(gray: &[u8], width: u32, height: u32, low: u8, high: u8) -> Vec<bool> {
    let (w, h) = (width as usize, height as usize);
    let at = |x: i32, y: i32| -> i32 {
        if x < 0 || y < 0 || x >= w as i32 || y >= h as i32 {
            return 0;
        }
        i32::from(gray[y as usize * w + x as usize])
    };
    // Sobel gradients and the quantized gradient direction (0, 45, 90, 135 degrees).
    let mut mag = vec![0u32; w * h];
    let mut dir = vec![0u8; w * h];
    for y in 0..h as i32 {
        for x in 0..w as i32 {
            let gx = -at(x - 1, y - 1) - 2 * at(x - 1, y) - at(x - 1, y + 1)
                + at(x + 1, y - 1)
                + 2 * at(x + 1, y)
                + at(x + 1, y + 1);
            let gy = -at(x - 1, y - 1) - 2 * at(x, y - 1) - at(x + 1, y - 1)
                + at(x - 1, y + 1)
                + 2 * at(x, y + 1)
                + at(x + 1, y + 1);
            let (gx, gy) = (gx.abs(), gy.abs());
            let i = y as usize * w + x as usize;
            mag[i] = (gx + gy) as u32;
            // atan2 without atan2: which axis dominates, and do they agree in sign.
            dir[i] = if gx >= 2 * gy {
                0
            } else if gy >= 2 * gx {
                2
            } else if (gx > 0) == (gy > 0) {
                1
            } else {
                3
            };
        }
    }
    // Non-maximum suppression: keep a pixel when it is a local maximum along the gradient.
    let nms = |x: usize, y: usize| -> bool {
        let i = y * w + x;
        let m = mag[i];
        let (dx, dy): (i32, i32) = match dir[i] {
            0 => (1, 0),
            1 => (1, 1),
            2 => (0, 1),
            _ => (1, -1),
        };
        let (x0, y0) = (x as i32 + dx, y as i32 + dy);
        let (x1, y1) = (x as i32 - dx, y as i32 - dy);
        let inside = |x: i32, y: i32| x >= 0 && y >= 0 && x < w as i32 && y < h as i32;
        let neighbor = |p: (i32, i32)| -> u32 {
            if inside(p.0, p.1) {
                mag[p.1 as usize * w + p.0 as usize]
            } else {
                0
            }
        };
        m >= neighbor((x0, y0)) && m >= neighbor((x1, y1))
    };
    // Double threshold: strong pixels seed the edge, weak ones join by hysteresis.
    let mut edge = vec![false; w * h];
    let mut stack: Vec<usize> = (0..w * h)
        .filter(|&i| mag[i] >= u32::from(high) && nms(i % w, i / w))
        .collect();
    for &i in &stack {
        edge[i] = true;
    }
    let mut weak = vec![false; w * h];
    for i in 0..w * h {
        weak[i] = mag[i] >= u32::from(low) && nms(i % w, i / w);
    }
    while let Some(i) = stack.pop() {
        let (cx, cy) = (i % w, i / w);
        for dy in -1i32..=1 {
            for dx in -1i32..=1 {
                let nx = cx as i32 + dx;
                let ny = cy as i32 + dy;
                if nx < 0 || ny < 0 || nx >= w as i32 || ny >= h as i32 {
                    continue;
                }
                let j = ny as usize * w + nx as usize;
                if !edge[j] && weak[j] {
                    edge[j] = true;
                    stack.push(j);
                }
            }
        }
    }
    edge
}

/// Binary dilation with a `kw` x `kh` rectangle.
fn dilate(mask: &[bool], width: u32, height: u32, kw: usize, kh: usize) -> Vec<bool> {
    let (w, h) = (width as usize, height as usize);
    let (kw, kh) = (kw.max(1), kh.max(1));
    let (ox, oy) = (kw / 2, kh / 2);
    // Horizontal pass then vertical pass: the same footprint, linear time.
    let mut tmp = vec![false; w * h];
    for y in 0..h {
        for x in 0..w {
            let x0 = x.saturating_sub(ox);
            let x1 = (x + kw - ox).min(w);
            tmp[y * w + x] = mask[y * w + x0..y * w + x1].iter().any(|&v| v);
        }
    }
    let mut out = vec![false; w * h];
    for y in 0..h {
        let y0 = y.saturating_sub(oy);
        let y1 = (y + kh - oy).min(h);
        for x in 0..w {
            out[y * w + x] = (y0..y1).any(|yy| tmp[yy * w + x]);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::OutputId;

    /// A BGRA test frame: `width × height`, every pixel `paint(x, y)`.
    fn frame(
        width: u32,
        height: u32,
        paint: impl Fn(u32, u32) -> [u8; 3],
    ) -> (Vec<u8>, u32, u32, u32) {
        let stride = width * 4;
        let mut pixels = vec![0u8; (stride * height) as usize];
        for y in 0..height {
            for x in 0..width {
                let bgr = paint(x, y);
                let i = (y * stride + x * 4) as usize;
                pixels[i..i + 3].copy_from_slice(&bgr);
                pixels[i + 3] = 0xff;
            }
        }
        (pixels, width, height, stride)
    }

    fn output() -> Output {
        Output {
            id: OutputId(1),
            name: "test".into(),
            logical_rect: Rect::new(0.0, 0.0, 640.0, 384.0),
            physical_size: (640, 384),
            integer_scale: 1,
            preferred_scale_120: Some(120),
            transform_raw: 0,
        }
    }

    /// Paint a solid rect into a BGRA frame.
    fn rect_pixels(
        pixels: &mut [u8],
        stride: u32,
        x0: u32,
        y0: u32,
        x1: u32,
        y1: u32,
        bgr: [u8; 3],
    ) {
        for y in y0..y1 {
            for x in x0..x1 {
                let i = (y * stride + x * 4) as usize;
                pixels[i..i + 3].copy_from_slice(&bgr);
            }
        }
    }

    const BG: [u8; 3] = [16, 32, 48];
    const FG1: [u8; 3] = [200, 200, 200];
    const FG2: [u8; 3] = [60, 220, 60];

    #[test]
    fn two_well_separated_rects_are_found_whole() {
        let (mut pixels, w, h, stride) = frame(640, 384, |_, _| BG);
        // Two panels, far apart, each much larger than a cell (downsample 8 → 80x48 cells).
        rect_pixels(&mut pixels, stride, 40, 40, 200, 140, FG1);
        rect_pixels(&mut pixels, stride, 400, 240, 600, 360, FG2);

        let regions = detect_regions(&pixels, w, h, stride, &output(), 8);
        assert_eq!(regions.len(), 2, "{regions:?}");
        // Both rects cover their panels within a cell of slack; ranked by area (the first is
        // 160x100, the second 200x120 — so the bigger one comes first).
        assert!(regions[0].width >= regions[1].width, "{regions:?}");
        for r in &regions {
            assert!(r.width >= 120.0, "{regions:?}");
            assert!(r.height >= 80.0, "{regions:?}");
        }
    }

    #[test]
    fn nested_same_color_parts_merge_into_one_region() {
        let (mut pixels, w, h, stride) = frame(640, 384, |_, _| BG);
        // A toolbar (light) with a button (slightly different light): connected in the flood
        // fill only if adjacent — paint them adjacent so they merge.
        rect_pixels(&mut pixels, stride, 40, 40, 360, 72, FG1);
        rect_pixels(&mut pixels, stride, 360, 40, 600, 72, FG2);

        let regions = detect_regions(&pixels, w, h, stride, &output(), 8);
        assert_eq!(regions.len(), 1, "{regions:?}");
        assert!(regions[0].width >= 500.0, "{regions:?}");
    }

    #[test]
    fn a_uniform_screen_has_no_regions() {
        let (pixels, w, h, stride) = frame(640, 384, |_, _| BG);
        assert!(detect_regions(&pixels, w, h, stride, &output(), 8).is_empty());
    }

    #[test]
    fn specks_are_dropped() {
        let (mut pixels, w, h, stride) = frame(640, 384, |_, _| BG);
        // An 8x8 px blob plus its ring of background cells spans 4x4 detection cells, below
        // the minimum: dropped as a speck (cursor or text noise).
        rect_pixels(&mut pixels, stride, 100, 100, 108, 108, FG1);
        let regions = detect_regions(&pixels, w, h, stride, &output(), 8);
        assert!(regions.is_empty(), "{regions:?}");

        // A 3x3-cell blob (24x24 px) is real content and is found.
        rect_pixels(&mut pixels, stride, 200, 200, 224, 224, FG1);
        let regions = detect_regions(&pixels, w, h, stride, &output(), 8);
        assert_eq!(regions.len(), 1, "{regions:?}");
    }

    #[test]
    fn regions_are_in_global_coordinates() {
        let mut output = output();
        output.logical_rect = Rect::new(1920.0, 0.0, 640.0, 384.0);
        let (mut pixels, w, h, stride) = frame(640, 384, |_, _| BG);
        rect_pixels(&mut pixels, stride, 40, 40, 200, 140, FG1);
        let regions = detect_regions(&pixels, w, h, stride, &output, 8);
        assert_eq!(regions.len(), 1);
        assert!(regions[0].x >= 1920.0, "{regions:?}");
        assert!(regions[0].y >= 0.0, "{regions:?}");
    }

    const BUTTON: [u8; 3] = [40, 90, 220];

    #[test]
    fn an_edge_bordered_button_is_found_whole() {
        let (mut pixels, w, h, stride) = frame(640, 384, |_, _| BG);
        rect_pixels(&mut pixels, stride, 100, 80, 220, 120, BUTTON);
        let buttons = detect_buttons(&pixels, w, h, stride, &output());
        assert_eq!(buttons.len(), 1, "{buttons:?}");
        let b = &buttons[0];
        assert!(
            (b.x - 100.0).abs() <= 6.0 && (b.y - 80.0).abs() <= 6.0,
            "{b:?}"
        );
        assert!((b.width - 120.0).abs() <= 12.0, "{b:?}");
        assert!((b.height - 40.0).abs() <= 12.0, "{b:?}");
    }

    #[test]
    fn a_flat_menu_row_yields_its_icon_and_label_as_targets() {
        // The YouTube-sidebar case: icon + label strokes on the background, no fill. Both
        // come out as separate targets — clicking either is clicking the row.
        let (mut pixels, w, h, stride) = frame(640, 384, |_, _| BG);
        rect_pixels(&mut pixels, stride, 100, 100, 128, 124, FG1);
        rect_pixels(&mut pixels, stride, 140, 100, 200, 120, FG2);
        let buttons = detect_buttons(&pixels, w, h, stride, &output());
        assert_eq!(buttons.len(), 2, "{buttons:?}");
        // The icon and the label, both inside the row's band. Either is a click on the row.
        let widths: Vec<f64> = buttons.iter().map(|b| b.width).collect();
        assert!(
            widths.iter().any(|&w| (24.0..=40.0).contains(&w)) && widths.iter().any(|&w| w >= 50.0),
            "{buttons:?}"
        );
    }

    #[test]
    fn a_flat_screen_yields_no_elements() {
        let (pixels, w, h, stride) = frame(640, 384, |_, _| BG);
        assert!(detect_buttons(&pixels, w, h, stride, &output()).is_empty());
    }

    #[test]
    fn window_sized_outlines_and_specks_are_not_click_targets() {
        let (mut pixels, w, h, stride) = frame(640, 384, |_, _| BG);
        rect_pixels(&mut pixels, stride, 20, 20, 620, 360, BUTTON);
        assert!(
            detect_buttons(&pixels, w, h, stride, &output()).is_empty(),
            "window-sized"
        );

        rect_pixels(&mut pixels, stride, 100, 100, 108, 108, BUTTON);
        assert!(
            detect_buttons(&pixels, w, h, stride, &output()).is_empty(),
            "speck"
        );
    }

    #[test]
    fn buttons_are_in_global_coordinates_and_reading_order() {
        let mut output = output();
        output.logical_rect = Rect::new(1920.0, 0.0, 640.0, 384.0);
        let (mut pixels, w, h, stride) = frame(640, 384, |_, _| BG);
        rect_pixels(&mut pixels, stride, 100, 200, 220, 240, BUTTON);
        rect_pixels(&mut pixels, stride, 300, 60, 420, 100, BUTTON);
        let buttons = detect_buttons(&pixels, w, h, stride, &output);
        assert_eq!(buttons.len(), 2, "{buttons:?}");
        assert!(buttons[0].y < buttons[1].y, "{buttons:?}");
        assert!(buttons[0].x >= 1920.0, "{buttons:?}");
    }
}
