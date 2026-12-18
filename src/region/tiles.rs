//! Tile grids. Each rectangle to tile gets a grid of its own, so a tile never straddles two
//! outputs (invariant I2): nothing selectable ever sits across a monitor bezel.
//!
//! The grid density follows the label symbols: about one tile per symbol, with near-square
//! cells, exactly like the recursive mode re-grids a selected tile. `mode_tile.tile_size` no
//! longer exists; the symbols are the density.

use crate::region::Rect;

/// One selectable cell with its label.
#[derive(Debug, Clone, PartialEq)]
pub struct Tile {
    pub rect: Rect,
    pub label: String,
}

/// The label number `index`, written with `width` characters of `symbols`: the last character
/// counts fastest (`aa`, `ab`, …, `ba`). Typing the first characters therefore narrows the
/// choice to a block of consecutive tiles.
pub fn label_for(index: usize, symbols: &[char], width: usize) -> String {
    if symbols.is_empty() || width == 0 {
        return String::new();
    }
    let base = symbols.len();
    let mut chars = Vec::with_capacity(width);
    let mut rest = index;
    for _ in 0..width {
        chars.push(symbols[rest % base]);
        rest /= base;
    }
    chars.into_iter().rev().collect()
}

/// The shortest label width that gives every tile its own label.
pub fn label_width(count: usize, base: usize) -> usize {
    let (mut width, mut capacity) = (1usize, base);
    while capacity < count && width < 6 {
        width += 1;
        capacity = capacity.saturating_mul(base);
    }
    width
}

/// The cols × rows that cuts a `w × h` rectangle into about `target` near-square cells.
/// Neither dimension goes below 1, and the total never exceeds `target` when it can be helped:
/// the larger of the two is reduced first while there are more cells than symbols.
pub fn grid_shape(w: f64, h: f64, target: usize) -> (usize, usize) {
    const MIN_CELL: f64 = 8.0;
    let target = target.max(1) as f64;
    // A cell of `cell × cell` tiles the rectangle into w*h/cell² ≈ target cells, but never
    // below the smallest readable cell: tiny regions simply get fewer cells.
    let cell = ((w.max(1.0) * h.max(1.0) / target).sqrt().max(1.0)).max(MIN_CELL);
    let mut cols = (w / cell).round().max(1.0) as usize;
    let mut rows = (h / cell).round().max(1.0) as usize;
    while cols * rows > target as usize && cols.max(rows) > 1 {
        if cols >= rows {
            cols -= 1;
        } else {
            rows -= 1;
        }
    }
    (cols, rows)
}

/// Tile each rectangle with about one cell per symbol, cells as near-square as the rectangle
/// allows. Labels run across all rectangles in order, so they are unique and consecutive. An
/// empty `symbols`, or no rectangle of at least one pixel, yields no tiles.
pub fn build_tiles(rects: &[Rect], target_cells: usize, symbols: &[char]) -> Vec<Tile> {
    if symbols.is_empty() {
        return Vec::new();
    }
    let target_cells = if target_cells == 0 {
        symbols.len()
    } else {
        target_cells
    };
    // Multi-output layouts share the symbol budget between the rectangles by area, so each
    // output still gets at least one cell.
    let total_area: f64 = rects
        .iter()
        .map(|r| r.width.max(0.0) * r.height.max(0.0))
        .sum();
    let mut cells = Vec::new();
    for rect in rects {
        if rect.width < 1.0 || rect.height < 1.0 {
            continue;
        }
        let area = rect.width * rect.height;
        let share = if total_area > 0.0 {
            ((area / total_area) * target_cells as f64).round().max(1.0) as usize
        } else {
            1
        };
        let (cols, rows) = grid_shape(rect.width, rect.height, share);
        for row in 0..rows {
            for col in 0..cols {
                // The last column and row close exactly on the rect edge, so cells cover it
                // without gaps or overlap.
                let x0 = rect.x + rect.width * col as f64 / cols as f64;
                let y0 = rect.y + rect.height * row as f64 / rows as f64;
                let x1 = rect.x + rect.width * (col + 1) as f64 / cols as f64;
                let y1 = rect.y + rect.height * (row + 1) as f64 / rows as f64;
                cells.push(Rect::new(x0, y0, x1 - x0, y1 - y0));
            }
        }
    }
    let width = label_width(cells.len(), symbols.len());
    cells
        .into_iter()
        .enumerate()
        .map(|(index, rect)| Tile {
            rect,
            label: label_for(index, symbols, width),
        })
        .collect()
}

/// Tiles whose label starts with `prefix`, in grid order.
pub fn filter_by_prefix<'a>(tiles: &'a [Tile], prefix: &str) -> Vec<&'a Tile> {
    tiles
        .iter()
        .filter(|t| t.label.starts_with(prefix))
        .collect()
}

/// The box that encloses all the tiles.
pub fn bounding_box(tiles: &[&Tile]) -> Option<Rect> {
    let mut bbox: Option<Rect> = None;
    for tile in tiles {
        bbox = Some(match bbox {
            None => tile.rect,
            Some(b) => b.union(tile.rect),
        });
    }
    bbox
}

#[cfg(test)]
mod tests {
    use super::*;

    const SYMBOLS: &[char] = &['a', 'b', 'c', 'd'];

    #[test]
    fn labels_count_through_the_symbols() {
        // The last character counts fastest, so a prefix is a block of consecutive tiles.
        assert_eq!(label_for(0, SYMBOLS, 2), "aa");
        assert_eq!(label_for(5, SYMBOLS, 2), "bb");
        assert_eq!(label_for(6, SYMBOLS, 2), "bc");
        assert_eq!(label_for(15, SYMBOLS, 2), "dd");
        assert_eq!(label_for(16, SYMBOLS, 3), "baa");
        assert_eq!(label_for(3, SYMBOLS, 1), "d");
        assert_eq!(label_for(0, &[], 2), "");
        assert_eq!(label_for(4, SYMBOLS, 0), "");
    }

    #[test]
    fn grid_shape_hits_the_target_and_stays_square() {
        // 1080p with 26 symbols: sqrt math proposes 7x4 = 28, reduced to 6x4 = 24 cells of
        // 320x270 — near-square, one symbol each.
        assert_eq!(grid_shape(1920.0, 1080.0, 26), (6, 4));
        // Tall and narrow: the cells follow the shape. sqrt proposes 3x9 = 27, reduced to
        // 3x8 = 24 ≤ 26.
        assert_eq!(grid_shape(400.0, 1200.0, 26), (3, 8));
        // Tiny regions keep at least one cell: the 8 px cell floor wins over the target.
        assert_eq!(grid_shape(10.0, 10.0, 26), (1, 1));
        assert_eq!(grid_shape(0.0, 0.0, 1), (1, 1));
    }

    #[test]
    fn grid_covers_the_rect_exactly() {
        let rect = Rect::new(1920.0, 100.0, 900.0, 400.0);
        // 900x400 alone: 900*400/4 = 90000, cell 300 → 3x1... round(900/300)=3, round(400/300)=1
        // → 3 cells ≤ 4.
        let tiles = build_tiles(&[rect], 4, SYMBOLS);
        assert_eq!(tiles.len(), 3);
        assert_eq!(tiles[0].rect, Rect::new(1920.0, 100.0, 300.0, 400.0));
        assert_eq!(tiles[2].rect, Rect::new(2520.0, 100.0, 300.0, 400.0));
        for tile in &tiles {
            let inside = tile.rect.x >= rect.x
                && tile.rect.y >= rect.y
                && tile.rect.right() <= rect.right()
                && tile.rect.bottom() <= rect.bottom();
            assert!(inside, "{:?} leaves the rect", tile.rect);
        }
    }

    #[test]
    fn no_tile_straddles_two_outputs() {
        // Two outputs side by side, as on the development machine.
        let a = Rect::new(1920.0, 0.0, 1920.0, 1080.0);
        let b = Rect::new(3840.0, 0.0, 1920.0, 1080.0);
        let tiles = build_tiles(&[a, b], 4, SYMBOLS);
        assert_eq!(tiles.len(), 4, "4 symbols split by area: 2+2 per output");
        for tile in &tiles {
            let in_a = a.contains_point(tile.rect.x + 0.5, tile.rect.y + 0.5)
                && a.contains_point(tile.rect.right() - 0.5, tile.rect.bottom() - 0.5);
            let in_b = b.contains_point(tile.rect.x + 0.5, tile.rect.y + 0.5)
                && b.contains_point(tile.rect.right() - 0.5, tile.rect.bottom() - 0.5);
            assert!(in_a ^ in_b, "{:?} straddles the outputs", tile.rect);
        }
    }

    #[test]
    fn labels_are_unique_and_prefixes_narrow_to_a_block() {
        // One 1080p output with the full alphabet: 6x4 = 24 tiles, labels a..x.
        let a = Rect::new(1920.0, 0.0, 1920.0, 1080.0);
        let tiles = build_tiles(
            &[a],
            26,
            "abcdefghijklmnopqrstuvwxyz"
                .chars()
                .collect::<Vec<char>>()
                .as_slice(),
        );
        assert_eq!(tiles.len(), 24);
        let labels: Vec<&str> = tiles.iter().map(|t| t.label.as_str()).collect();
        let mut unique = labels.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), labels.len(), "labels must be unique");
        assert_eq!(labels[0], "a");
        assert_eq!(labels[23], "x");

        // Prefixes narrow to a block of consecutive tiles.
        let first_block = filter_by_prefix(&tiles, "a");
        assert_eq!(first_block.len(), 1);
        assert_eq!(filter_by_prefix(&tiles, "z").len(), 0);
    }

    #[test]
    fn small_and_degenerate_inputs() {
        assert!(
            build_tiles(&[Rect::new(0.0, 0.0, 100.0, 100.0)], 4, &[]).is_empty(),
            "no symbols, no tiles"
        );
        assert_eq!(
            build_tiles(&[Rect::new(0.0, 0.0, 10.0, 10.0)], 4, SYMBOLS).len(),
            1,
            "a tiny rect still yields one tile"
        );
        assert!(build_tiles(&[Rect::new(0.0, 0.0, 0.5, 10.0)], 4, SYMBOLS).is_empty());
        let one = build_tiles(&[Rect::new(0.0, 0.0, 300.0, 300.0)], 4, SYMBOLS);
        assert_eq!(one[0].label, "a", "one character is enough for a few tiles");
        // An explicit cell target overrides the symbol count.
        let dense = build_tiles(&[Rect::new(0.0, 0.0, 1920.0, 1080.0)], 24, SYMBOLS);
        assert_eq!(dense.len(), 24);
        let sparse = build_tiles(&[Rect::new(0.0, 0.0, 1920.0, 1080.0)], 2, SYMBOLS);
        assert_eq!(sparse.len(), 2);
    }
}
