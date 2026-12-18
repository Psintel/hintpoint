//! Selection regions: the space hintpoint selects in, the tile grid, and floating regions.
//!
//! Everything here works in global logical (GL) coordinates (PLAN.md §3).

mod floating;
mod space;
mod tiles;

pub use crate::layout::Rect;
pub use floating::{parse_regions, RegionSpec};
pub use space::SelectionSpace;
pub use tiles::{
    bounding_box, build_tiles, filter_by_prefix, grid_shape, label_for, label_width, Tile,
};
