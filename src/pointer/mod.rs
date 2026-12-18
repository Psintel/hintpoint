//! Virtual pointer warp strategies and coordinate math (M0.4 & M1.5).

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::layout::{Output, OutputLayout, OutputMap};

/// Cursor warp strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WarpStrategy {
    /// Automatically select the best verified strategy (`PerOutput` -> `LayoutAbsolute`).
    #[default]
    Auto,
    /// One `zwlr_virtual_pointer_v1` per output via `create_virtual_pointer_with_output`.
    PerOutput,
    /// Single `zwlr_virtual_pointer_v1` mapped over the entire layout's bounding box.
    LayoutAbsolute,
}

impl WarpStrategy {
    pub fn name(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::PerOutput => "per-output",
            Self::LayoutAbsolute => "layout-absolute",
        }
    }

    /// Strategies to try, in order, until one is confirmed by reading the cursor position back.
    /// An explicit choice is still followed by the other one as a verified fallback: a failed
    /// warp must never fall through to a click.
    pub fn plan(self, per_output_available: bool) -> Vec<Self> {
        let per_output = per_output_available.then_some(Self::PerOutput);
        match self {
            Self::LayoutAbsolute => [Some(Self::LayoutAbsolute), per_output]
                .into_iter()
                .flatten()
                .collect(),
            Self::Auto | Self::PerOutput => per_output
                .into_iter()
                .chain([Self::LayoutAbsolute])
                .collect(),
        }
    }
}

impl FromStr for WarpStrategy {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim() {
            "auto" => Ok(Self::Auto),
            "per-output" => Ok(Self::PerOutput),
            "layout-absolute" => Ok(Self::LayoutAbsolute),
            other => Err(format!(
                "unknown warp strategy '{other}' (expected auto, per-output or layout-absolute)"
            )),
        }
    }
}

impl fmt::Display for WarpStrategy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Computed `motion_absolute(time, x, y, x_extent, y_extent)` parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AbsoluteMotion {
    pub x: u32,
    pub y: u32,
    pub x_extent: u32,
    pub y_extent: u32,
}

/// Fixed-point extent multiplier used for `motion_absolute` (milli-logical-pixels).
/// Gives 0.001 logical-pixel precision without overflowing `u32` even on 16K layouts.
const EXTENT_SCALE: f64 = 1000.0;

/// Convert a global logical coordinate `(gx, gy)` into `motion_absolute` arguments for the
/// `PerOutput` strategy targeting `output`.
pub fn compute_per_output_motion(output: &Output, gx: f64, gy: f64) -> AbsoluteMotion {
    let map = OutputMap::new(output);
    let (ox, oy) = map.gl_to_ol(gx, gy);
    let x_extent = (output.logical_rect.width.max(1.0) * EXTENT_SCALE).round() as u32;
    let y_extent = (output.logical_rect.height.max(1.0) * EXTENT_SCALE).round() as u32;
    let x = (ox.clamp(0.0, output.logical_rect.width) * EXTENT_SCALE).round() as u32;
    let y = (oy.clamp(0.0, output.logical_rect.height) * EXTENT_SCALE).round() as u32;
    AbsoluteMotion {
        x: x.min(x_extent),
        y: y.min(y_extent),
        x_extent: x_extent.max(1),
        y_extent: y_extent.max(1),
    }
}

/// Convert a global logical coordinate `(gx, gy)` into `motion_absolute` arguments for the
/// `LayoutAbsolute` strategy over the entire layout bounding box.
pub fn compute_layout_absolute_motion(
    layout: &OutputLayout,
    gx: f64,
    gy: f64,
) -> Option<AbsoluteMotion> {
    let bbox = layout.bounding_box()?;
    let x_extent = (bbox.width.max(1.0) * EXTENT_SCALE).round() as u32;
    let y_extent = (bbox.height.max(1.0) * EXTENT_SCALE).round() as u32;
    let rx = (gx - bbox.x).clamp(0.0, bbox.width);
    let ry = (gy - bbox.y).clamp(0.0, bbox.height);
    let x = (rx * EXTENT_SCALE).round() as u32;
    let y = (ry * EXTENT_SCALE).round() as u32;
    Some(AbsoluteMotion {
        x: x.min(x_extent),
        y: y.min(y_extent),
        x_extent: x_extent.max(1),
        y_extent: y_extent.max(1),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::{OutputId, Rect};

    fn sample_layout() -> OutputLayout {
        OutputLayout::new(vec![
            Output {
                id: OutputId(1),
                name: "HDMI-A-1".into(),
                logical_rect: Rect::new(-1920.0, -200.0, 1920.0, 1080.0),
                physical_size: (1920, 1080),
                integer_scale: 1,
                preferred_scale_120: Some(120),
                transform_raw: 0,
            },
            Output {
                id: OutputId(2),
                name: "eDP-1".into(),
                logical_rect: Rect::new(0.0, 0.0, 2560.0, 1440.0),
                physical_size: (3840, 2160),
                integer_scale: 2,
                preferred_scale_120: Some(180),
                transform_raw: 0,
            },
        ])
    }

    #[test]
    fn per_output_motion_center_and_corners() {
        let layout = sample_layout();
        let left = layout.find_by_name("HDMI-A-1").unwrap();
        let m = compute_per_output_motion(left, -960.0, 340.0);
        assert_eq!(m.x_extent, 1_920_000);
        assert_eq!(m.y_extent, 1_080_000);
        assert_eq!(m.x, 960_000);
        assert_eq!(m.y, 540_000);

        // Out-of-bounds clamps cleanly to output edge.
        let clamped = compute_per_output_motion(left, 500.0, -900.0);
        assert_eq!(clamped.x, 1_920_000);
        assert_eq!(clamped.y, 0);
    }

    #[test]
    fn strategy_plan_and_parsing() {
        assert_eq!(
            WarpStrategy::Auto.plan(true),
            vec![WarpStrategy::PerOutput, WarpStrategy::LayoutAbsolute]
        );
        assert_eq!(
            WarpStrategy::Auto.plan(false),
            vec![WarpStrategy::LayoutAbsolute],
            "v1-only manager: no per-output pointer"
        );
        assert_eq!(
            WarpStrategy::LayoutAbsolute.plan(true),
            vec![WarpStrategy::LayoutAbsolute, WarpStrategy::PerOutput]
        );
        assert_eq!(
            "per-output".parse::<WarpStrategy>().unwrap(),
            WarpStrategy::PerOutput
        );
        assert!("layout".parse::<WarpStrategy>().is_err());
        assert_eq!(WarpStrategy::LayoutAbsolute.to_string(), "layout-absolute");
    }

    #[test]
    fn layout_absolute_motion_with_negative_origin() {
        let layout = sample_layout();
        // Bounding box is (-1920, -200) .. (2560, 1440) -> size 4480 x 1640.
        let m = compute_layout_absolute_motion(&layout, 0.0, 0.0).unwrap();
        assert_eq!(m.x_extent, 4_480_000);
        assert_eq!(m.y_extent, 1_640_000);
        assert_eq!(m.x, 1_920_000);
        assert_eq!(m.y, 200_000);
    }
}
