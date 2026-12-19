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

/// Grayscale of a captured frame, the way `cv::cvtColor(BGR2GRAY)` computes it: BT.601 luma
/// in fixed point (coefficients scaled by 2^14, rounded). `rgb_first` is the frame's byte
/// order: true when a pixel is stored R, G, B, false for B, G, R.
fn to_gray(pixels: &[u8], width: u32, height: u32, stride: u32, rgb_first: bool) -> Vec<u8> {
    let mut gray = vec![0u8; (width * height) as usize];
    for y in 0..height {
        for x in 0..width {
            let px = &pixels[(y * stride + x * 4) as usize..][..3];
            let (b, g, r) = if rgb_first {
                (u32::from(px[2]), u32::from(px[1]), u32::from(px[0]))
            } else {
                (u32::from(px[0]), u32::from(px[1]), u32::from(px[2]))
            };
            gray[(y * width + x) as usize] = ((r * 4899 + g * 9617 + b * 1868 + 8192) >> 14) as u8;
        }
    }
    gray
}

/// The kernel's size: `round(2.5 * scale)` in C++ rounds half away from zero, so `2.5` is
/// `3` (the same `std::f64::round` does), not the `2` OpenCV's own `cvRound` would give.
fn kernel_size(scale: f64) -> f64 {
    scale.round().max(1.0)
}

/// Canny edge detection, line for line the CPU `cv::Canny` with its default arguments
/// (aperture 3, L1 gradient): an unnormalised 3×3 Sobel with replicated borders, magnitude
/// |gx|+|gy|, non-maximum suppression with the angle quantised by tan(22.5°) in fixed point,
/// then double threshold with hysteresis. `low` and `high` are on the 0..1020 magnitude scale.
fn canny(gray: &[u8], width: u32, height: u32, low: i32, high: i32) -> Vec<bool> {
    let (w, h) = (width as usize, height as usize);
    // Sobel row gradients. The frame is small in i16 terms: every sum fits with room to spare.
    let grads = |y: usize| -> (Vec<i16>, Vec<i16>) {
        let at = |x: isize, yy: usize| -> i32 {
            i32::from(gray[yy * w + x.clamp(0, w as isize - 1) as usize])
        };
        let (mut gx, mut gy) = (vec![0i16; w], vec![0i16; w]);
        for x in 0..w {
            let x = x as isize;
            let (up, mid, down) = (y.saturating_sub(1), y, (y + 1).min(h - 1));
            gx[x as usize] = (at(x + 1, up) + 2 * at(x + 1, mid) + at(x + 1, down)
                - at(x - 1, up)
                - 2 * at(x - 1, mid)
                - at(x - 1, down)) as i16;
            gy[x as usize] = (at(x - 1, down) + 2 * at(x, down) + at(x + 1, down)
                - at(x - 1, up)
                - 2 * at(x, up)
                - at(x + 1, up)) as i16;
        }
        (gx, gy)
    };
    // Magnitude rows, one guard cell on each side holding 0.
    let mag_row = |gx: &[i16], gy: &[i16], row: &mut Vec<i32>| {
        row.clear();
        row.resize(w + 2, 0);
        for x in 0..w {
            row[x + 1] = i32::from(gx[x]).abs() + i32::from(gy[x]).abs();
        }
    };

    // map: 0 might be an edge, 1 cannot, 2 is. The first and last rows are never edges.
    let mut map = vec![1u8; w * h];
    let mut stack: Vec<usize> = Vec::new();
    let tg22 = 13573; // tan(22.5°) × 2^15
    if h >= 3 {
        let (gx0, gy0) = grads(0);
        let (gx1, gy1) = grads(1);
        let (mut mag_p, mut mag_a, mut mag_n) = (Vec::new(), Vec::new(), Vec::new());
        mag_row(&gx0, &gy0, &mut mag_p);
        mag_row(&gx1, &gy1, &mut mag_a);
        let (mut dx, mut dy) = (gx1, gy1);
        for y in 1..h - 1 {
            let (gx2, gy2) = grads(y + 1);
            mag_row(&gx2, &gy2, &mut mag_n);
            for j in 0..w {
                let m = mag_a[j + 1];
                let mut peak = false;
                if m > low {
                    let xs = i32::from(dx[j]);
                    let ys = i32::from(dy[j]);
                    let x = xs.abs();
                    let yy = ys.abs() << 15;
                    let tg22x = x * tg22;
                    peak = if yy < tg22x {
                        m > mag_a[j] && m >= mag_a[j + 2]
                    } else {
                        let tg67x = tg22x + (x << 16);
                        if yy > tg67x {
                            m > mag_p[j + 1] && m >= mag_n[j + 1]
                        } else {
                            let s = if (xs ^ ys) < 0 { -1isize } else { 1 };
                            let (p, n) =
                                ((j as isize - s + 1) as usize, (j as isize + s + 1) as usize);
                            m > mag_p[p] && m > mag_n[n]
                        }
                    };
                }
                let cell = y * w + j;
                if peak {
                    map[cell] = 0;
                    if m > high {
                        map[cell] = 2;
                        stack.push(cell);
                    }
                } else {
                    map[cell] = 1;
                }
            }
            // Scroll the three rows up by one.
            std::mem::swap(&mut mag_p, &mut mag_a);
            std::mem::swap(&mut mag_a, &mut mag_n);
            (dx, dy) = (gx2, gy2);
        }
    }

    // Hysteresis: everything 8-connected to a strong pixel through "maybe" pixels is an edge.
    while let Some(cell) = stack.pop() {
        let (cx, cy) = (cell % w, cell / w);
        for dy in -1isize..=1 {
            for dx in -1isize..=1 {
                if dx == 0 && dy == 0 {
                    continue;
                }
                let (nx, ny) = (cx as isize + dx, cy as isize + dy);
                if nx < 0 || ny < 0 || nx >= w as isize || ny >= h as isize {
                    continue;
                }
                let n = ny as usize * w + nx as usize;
                if map[n] == 0 {
                    map[n] = 2;
                    stack.push(n);
                }
            }
        }
    }
    map.into_iter().map(|m| m == 2).collect()
}

/// One contour of a binary mask, as `cv::findContours(RETR_TREE)` reports it: a box in mask
/// pixels (inclusive) and the contour it lies inside, if any.
struct Contour {
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
    parent: Option<usize>,
}

/// The RETR_TREE contours of a binary mask, without tracing a single border: the outer
/// contours are the 8-connected components of the mask, the hole contours are the 4-connected
/// background components that do not reach the image border. A hole's parent is the contour
/// that encloses it; a component's parent is the hole it lies inside. A hole's box is the
/// hole grown by one pixel on every side: the ring of mask pixels around it, which is what
/// OpenCV's border following walks.
fn contours(mask: &[bool], width: u32, height: u32) -> Vec<Contour> {
    let (w, h) = (width as usize, height as usize);
    // A one-cell frame of outside cells around the mask, so neighbor lookups never need a
    // bounds check. The frame counts as visited background that is nobody's hole.
    let pw = w + 2;
    let ph = h + 2;
    let mut m = vec![false; pw * ph];
    for y in 0..h {
        m[(y + 1) * pw + 1..(y + 1) * pw + 1 + w].copy_from_slice(&mask[y * w..(y + 1) * w]);
    }
    // > 0: component id (index in `out` + 1); < 0: background id; the minimum: the frame.
    let mut label = vec![0i32; pw * ph];
    for x in 0..pw {
        label[x] = i32::MIN;
        label[(ph - 1) * pw + x] = i32::MIN;
    }
    for y in 0..ph {
        label[y * pw] = i32::MIN;
        label[y * pw + pw - 1] = i32::MIN;
    }
    let mut out: Vec<Contour> = Vec::new();
    // Background id → index of its hole contour; the outside region has none.
    let mut holes: Vec<Option<usize>> = Vec::new();
    let bbox = |x: u32, y: u32, b: &mut (u32, u32, u32, u32)| {
        b.0 = b.0.min(x);
        b.1 = b.1.min(y);
        b.2 = b.2.max(x);
        b.3 = b.3.max(y);
    };
    // The floods carry each cell's coordinates on the stack: no division per pixel.
    let around_xy = [
        (-1isize, -1isize),
        (0, -1),
        (1, -1),
        (-1, 0),
        (1, 0),
        (-1, 1),
        (0, 1),
        (1, 1),
    ];
    let cross_xy = [(0isize, -1isize), (-1, 0), (1, 0), (0, 1)];

    // Outer contours: flood the mask, 8-connected.
    for start in pw + 1..pw * (ph - 1) {
        if !m[start] || label[start] != 0 {
            continue;
        }
        let id = out.len() as i32 + 1;
        let mut b = (w as u32, h as u32, 0u32, 0u32);
        label[start] = id;
        // Each entry: (cell, x, y).
        let mut stack = vec![(start, (start % pw - 1) as u32, (start / pw - 1) as u32)];
        while let Some((_, x, y)) = stack.pop() {
            bbox(x, y, &mut b);
            for &(dx, dy) in &around_xy {
                let (nx, ny) = (x as isize + dx, y as isize + dy);
                // The padded cell: image (nx, ny) sits at (nx + 1, ny + 1).
                let n = ((ny + 1) * pw as isize + nx + 1) as usize;
                if m[n] && label[n] == 0 {
                    label[n] = id;
                    stack.push((n, nx as u32, ny as u32));
                }
            }
        }
        out.push(Contour {
            x0: b.0,
            y0: b.1,
            x1: b.2,
            y1: b.3,
            parent: None,
        });
    }
    let components = out.len();

    // Holes: flood the background, 4-connected. A region that reaches the image border is
    // the outside and gets no contour.
    let mut backgrounds = 0usize;
    for start in pw + 1..pw * (ph - 1) {
        if m[start] || label[start] != 0 {
            continue;
        }
        backgrounds += 1;
        let bg_id = backgrounds as i32;
        let mut b = (w as u32, h as u32, 0u32, 0u32);
        let mut border = false;
        label[start] = -bg_id;
        let mut stack = vec![(start, (start % pw - 1) as u32, (start / pw - 1) as u32)];
        while let Some((_, x, y)) = stack.pop() {
            bbox(x, y, &mut b);
            border |= x == 0 || y == 0 || x == w as u32 - 1 || y == h as u32 - 1;
            for &(dx, dy) in &cross_xy {
                let (nx, ny) = (x as isize + dx, y as isize + dy);
                let n = ((ny + 1) * pw as isize + nx + 1) as usize;
                if label[n] == 0 {
                    label[n] = -bg_id;
                    stack.push((n, nx as u32, ny as u32));
                }
            }
        }
        if border {
            holes.push(None);
        } else {
            holes.push(Some(out.len()));
            out.push(Contour {
                x0: b.0.saturating_sub(1),
                y0: b.1.saturating_sub(1),
                x1: (b.2 + 1).min(width - 1),
                y1: (b.3 + 1).min(height - 1),
                parent: None,
            });
        }
    }

    // Region adjacency, component to background and back. A component and the hole that
    // encloses it touch, and so does a component and the holes it encloses: which is which
    // is settled by walking the adjacency out from the outside.
    let index = |l: i32| {
        if l > 0 {
            (l - 1) as usize
        } else {
            components + (-l - 1) as usize
        }
    };
    let mut adjacent: Vec<Vec<usize>> = vec![Vec::new(); components + backgrounds];
    for y in 1..ph - 1 {
        for x in 1..pw - 1 {
            let cell = y * pw + x;
            let a = label[cell];
            for other in [cell + 1, cell + pw] {
                let b = label[other];
                if b == i32::MIN || a == 0 || b == 0 || (a > 0) == (b > 0) {
                    continue;
                }
                adjacent[index(a)].push(index(b));
                adjacent[index(b)].push(index(a));
            }
        }
    }
    let mut level = vec![u32::MAX; components + backgrounds];
    let mut queue: Vec<usize> = Vec::new();
    for (bg, hole) in holes.iter().enumerate() {
        if hole.is_none() {
            level[components + bg] = 0;
            queue.push(components + bg);
        }
    }
    while let Some(region) = queue.pop() {
        for &next in &adjacent[region] {
            if level[next] != u32::MAX {
                continue;
            }
            level[next] = level[region] + 1;
            if region < components {
                // A background region reached from a component is its hole.
                if let Some(hole) = holes[next - components] {
                    out[hole].parent = Some(region);
                }
            } else if let Some(hole) = holes[region - components] {
                // A component reached from a background region lies inside its hole.
                out[next].parent = Some(hole);
            }
            queue.push(next);
        }
    }
    out
}

/// Detect clickable elements by their edges: a port of wl-kbptr's detection, which runs
/// `cv::Canny(70, 220)`, dilates with a `round(2.5·scale) × round(3.5·scale)` rectangle so an
/// icon's strokes and its label fuse into one blob, then keeps the boxes of the blobs' outer
/// and hole contours, minus the ones its hierarchy filter drops. This finds buttons and menu
/// rows that have no fill of their own — flat icons and text on any background.
///
/// The frame is an output's buffer pixels (`rgb_first` is their byte order); the returned
/// rects are in global logical coordinates, sorted in reading order.
pub fn detect_buttons(
    pixels: &[u8],
    width: u32,
    height: u32,
    stride: u32,
    rgb_first: bool,
    output: &Output,
) -> Vec<Rect> {
    // Buffer pixels per logical pixel: the kernel and the box sizes scale with it.
    let scale = output.render_scale();
    let gray = to_gray(pixels, width, height, stride, rgb_first);
    let edges = canny(&gray, width, height, 70, 220);
    let kw = kernel_size(3.5 * scale) as usize;
    let kh = kernel_size(2.5 * scale) as usize;
    let blobs = dilate(&edges, width, height, kw, kh);
    drop(edges);
    drop(gray);

    // Contour boxes in logical pixels, relative to the output.
    let all: Vec<(f64, f64, f64, f64, Option<usize>)> = contours(&blobs, width, height)
        .into_iter()
        .map(|c| {
            (
                f64::from(c.x0) / scale,
                f64::from(c.y0) / scale,
                f64::from(c.x1 - c.x0 + 1) / scale,
                f64::from(c.y1 - c.y0 + 1) / scale,
                c.parent,
            )
        })
        .collect();
    drop(blobs);
    let n = all.len();

    // The size window of a click target.
    let outside_window: Vec<bool> = all
        .iter()
        .map(|c| c.3 >= 50.0 || c.2 >= 500.0 || c.3 <= 3.0 || c.2 <= 7.0)
        .collect();
    let mut filtered = outside_window.clone();

    // Contours nested in another one. A nested contour inside a target of its own is the
    // same click target as its parent when it is flat (most likely lines forming an icon,
    // e.g. a hamburger menu), when it has its parent's center (that is where the user will
    // click anyway), or when its parent is a square under 40px (most likely a button with a
    // single option or an icon). A nested contour inside something that is not a target —
    // a window frame, a toolbar — is kept as it is: that is how the buttons inside a wide
    // panel survive their panel.
    for i in 0..n {
        let Some(parent) = all[i].4 else {
            continue;
        };
        if filtered[i] || outside_window[parent] {
            continue;
        }
        let (x, y, w, h) = (all[i].0, all[i].1, all[i].2, all[i].3);
        let (px, py, pw, ph) = (all[parent].0, all[parent].1, all[parent].2, all[parent].3);
        let flat = h <= 6.0;
        let same_center = (x + w / 2.0 - (px + pw / 2.0)).abs() < 8.0
            && (y + h / 2.0 - (py + ph / 2.0)).abs() < 8.0;
        let square_parent = (ph - pw).abs() < 5.0 && ph < 40.0 && pw < 40.0;
        filtered[i] = flat || same_center || square_parent;
    }

    let mut rects: Vec<(f64, f64, Rect)> = all
        .iter()
        .zip(&filtered)
        .filter(|(_, &f)| !f)
        .map(|(c, _)| {
            let x = output.logical_rect.x + c.0;
            let y = output.logical_rect.y + c.1;
            (y + c.3 / 2.0, x + c.2 / 2.0, Rect::new(x, y, c.2, c.3))
        })
        .collect();
    // Reading order.
    rects.sort_by(|a, b| {
        a.0.partial_cmp(&b.0)
            .unwrap()
            .then(a.1.partial_cmp(&b.1).unwrap())
    });
    rects.into_iter().map(|(_, _, r)| r).collect()
}

/// Binary dilation with a `kw` x `kh` rectangle, anchored like OpenCV's morphology (the
/// kernel's center is at `kw / 2`, `kh / 2`; outside the image counts as unset).
fn dilate(mask: &[bool], width: u32, height: u32, kw: usize, kh: usize) -> Vec<bool> {
    let (w, h) = (width as usize, height as usize);
    let (kw, kh) = (kw.max(1), kh.max(1));
    let (ox, oy) = (kw / 2, kh / 2);
    // Horizontal pass then vertical pass: the same footprint. Each keeps a running count of
    // the set pixels in its window instead of rescanning the window.
    let mut tmp = vec![false; w * h];
    for y in 0..h {
        let row = &mask[y * w..y * w + w];
        let mut count = row[..(kw - ox).min(w)].iter().filter(|&&v| v).count();
        for x in 0..w {
            tmp[y * w + x] = count > 0;
            count += usize::from(x + kw - ox < w && row[x + kw - ox]);
            count -= usize::from(x >= ox && row[x - ox]);
        }
    }
    let mut out = vec![false; w * h];
    let mut count = vec![0usize; w];
    for yy in 0..(kh - oy).min(h) {
        for x in 0..w {
            count[x] += usize::from(tmp[yy * w + x]);
        }
    }
    for y in 0..h {
        for x in 0..w {
            out[y * w + x] = count[x] > 0;
        }
        if y + kh - oy < h {
            for x in 0..w {
                count[x] += usize::from(tmp[(y + kh - oy) * w + x]);
            }
        }
        if y >= oy {
            for x in 0..w {
                count[x] -= usize::from(tmp[(y - oy) * w + x]);
            }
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
        let buttons = detect_buttons(&pixels, w, h, stride, false, &output());
        // The outer contour of the dilated ring is the target; the hole it encloses is the
        // same button seen from inside, and falls to the shared-center rule.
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
        let buttons = detect_buttons(&pixels, w, h, stride, false, &output());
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
        assert!(detect_buttons(&pixels, w, h, stride, false, &output()).is_empty());
    }

    #[test]
    fn the_original_size_window_applies() {
        // Window-sized: width and the hole it encloses are both over the limit.
        let (mut pixels, w, h, stride) = frame(640, 384, |_, _| BG);
        rect_pixels(&mut pixels, stride, 20, 20, 620, 360, BUTTON);
        assert!(
            detect_buttons(&pixels, w, h, stride, false, &output()).is_empty(),
            "window-sized"
        );

        // A tall element is over the height limit.
        let (mut pixels, w, h, stride) = frame(640, 384, |_, _| BG);
        rect_pixels(&mut pixels, stride, 100, 100, 160, 160, BUTTON);
        assert!(
            detect_buttons(&pixels, w, h, stride, false, &output()).is_empty(),
            "tall"
        );

        // A hairline vertical rule is under the width limit even after the dilation.
        let (mut pixels, w, h, stride) = frame(640, 384, |_, _| BG);
        rect_pixels(&mut pixels, stride, 100, 100, 102, 110, BUTTON);
        assert!(
            detect_buttons(&pixels, w, h, stride, false, &output()).is_empty(),
            "hairline"
        );

        // An 8px speck clears the 7x4 minimum: the original keeps it.
        let (mut pixels, w, h, stride) = frame(640, 384, |_, _| BG);
        rect_pixels(&mut pixels, stride, 100, 100, 108, 108, BUTTON);
        let buttons = detect_buttons(&pixels, w, h, stride, false, &output());
        assert_eq!(buttons.len(), 1, "speck: {buttons:?}");
    }

    #[test]
    fn buttons_are_in_global_coordinates_and_reading_order() {
        let mut output = output();
        output.logical_rect = Rect::new(1920.0, 0.0, 640.0, 384.0);
        let (mut pixels, w, h, stride) = frame(640, 384, |_, _| BG);
        rect_pixels(&mut pixels, stride, 100, 200, 220, 240, BUTTON);
        rect_pixels(&mut pixels, stride, 300, 60, 420, 100, BUTTON);
        let buttons = detect_buttons(&pixels, w, h, stride, false, &output);
        assert_eq!(buttons.len(), 2, "{buttons:?}");
        assert!(buttons[0].y < buttons[1].y, "{buttons:?}");
        assert!(buttons[0].x >= 1920.0, "{buttons:?}");
    }

    #[test]
    fn a_hamburger_icon_is_one_target() {
        // A square outline with three flat lines inside: the lines and the interior are
        // nested contours of an icon button, and all of them fold into the one target.
        let (mut pixels, w, h, stride) = frame(640, 384, |_, _| BG);
        rect_pixels(&mut pixels, stride, 100, 100, 140, 130, FG1);
        rect_pixels(&mut pixels, stride, 104, 104, 136, 126, BG);
        for y in [108, 113, 118] {
            rect_pixels(&mut pixels, stride, 110, y, 130, y + 2, FG1);
        }
        let buttons = detect_buttons(&pixels, w, h, stride, false, &output());
        assert_eq!(buttons.len(), 1, "{buttons:?}");
        assert!((buttons[0].width - 40.0).abs() <= 8.0, "{buttons:?}");
        assert!((buttons[0].height - 30.0).abs() <= 8.0, "{buttons:?}");
    }

    #[test]
    fn a_segmented_control_yields_its_frame_and_each_segment() {
        // A wide outline split by a full-height divider: the frame, and one interior contour
        // per segment. The segments sit off their parent's center, so they stay targets.
        let (mut pixels, w, h, stride) = frame(640, 384, |_, _| BG);
        rect_pixels(&mut pixels, stride, 100, 100, 300, 140, FG1);
        rect_pixels(&mut pixels, stride, 102, 102, 298, 138, BG);
        rect_pixels(&mut pixels, stride, 199, 100, 201, 140, FG1);
        let buttons = detect_buttons(&pixels, w, h, stride, false, &output());
        assert_eq!(buttons.len(), 3, "{buttons:?}");
        let mut widths: Vec<f64> = buttons.iter().map(|b| b.width).collect();
        widths.sort_by(|a, b| b.partial_cmp(a).unwrap());
        assert!((widths[0] - 200.0).abs() <= 8.0, "{buttons:?}");
        for w in &widths[1..] {
            assert!((88.0..=106.0).contains(w), "{buttons:?}");
        }
    }

    #[test]
    fn a_button_inside_a_too_wide_panel_survives_the_panel() {
        // The panel itself is over the width limit, so it is not a target — but what lies
        // inside it is kept as it is, without the same-center heuristic. This is how the
        // buttons inside a wide toolbar survive their toolbar.
        let (mut pixels, w, h, stride) = frame(640, 384, |_, _| BG);
        rect_pixels(&mut pixels, stride, 60, 100, 580, 140, FG1);
        rect_pixels(&mut pixels, stride, 62, 102, 578, 138, BG);
        rect_pixels(&mut pixels, stride, 305, 110, 335, 130, BUTTON);
        let buttons = detect_buttons(&pixels, w, h, stride, false, &output());
        assert_eq!(buttons.len(), 1, "{buttons:?}");
        assert!((buttons[0].width - 30.0).abs() <= 6.0, "{buttons:?}");
        assert!((buttons[0].height - 20.0).abs() <= 6.0, "{buttons:?}");
    }
}
