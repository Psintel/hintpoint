//! The outputs a session selects in, and the point rules that keep every click on an output.

use crate::layout::{Output, OutputId, OutputLayout};
use crate::region::Rect;

/// The outputs a session selects in, plus the box that encloses them.
///
/// The box may cover areas that belong to no output (gaps in the layout, or the concave corners
/// of an L-shaped arrangement). Membership is therefore always tested against the outputs, never
/// against the box: this is invariant I1.
#[derive(Debug, Clone, PartialEq)]
pub struct SelectionSpace {
    /// Ordered by position: left to right, then top to bottom.
    pub outputs: Vec<Output>,
    pub bbox: Rect,
}

impl SelectionSpace {
    /// Every output of the layout.
    pub fn all(layout: &OutputLayout) -> Self {
        Self::from_outputs(layout.outputs().to_vec())
    }

    /// A single output, by id.
    pub fn single(layout: &OutputLayout, id: OutputId) -> Option<Self> {
        let output = layout.get(id)?;
        Some(Self::from_outputs(vec![output.clone()]))
    }

    fn from_outputs(outputs: Vec<Output>) -> Self {
        let mut bbox: Option<Rect> = None;
        for output in &outputs {
            bbox = Some(match bbox {
                None => output.logical_rect,
                Some(b) => b.union(output.logical_rect),
            });
        }
        Self {
            outputs,
            bbox: bbox.unwrap_or(Rect::new(0.0, 0.0, 0.0, 0.0)),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.outputs.is_empty()
    }

    /// The output containing a global logical point, if any.
    pub fn output_at(&self, x: f64, y: f64) -> Option<&Output> {
        self.outputs
            .iter()
            .find(|o| o.logical_rect.contains_point(x, y))
    }

    /// Whether a global logical point lies on one of the outputs.
    pub fn contains(&self, x: f64, y: f64) -> bool {
        self.output_at(x, y).is_some()
    }

    /// The nearest point to `(x, y)` that lies on an output (invariant I1). A point is only
    /// "on" an output when it points at one of its pixels, so the result never sits on the
    /// right or bottom border.
    pub fn snap_point(&self, x: f64, y: f64) -> (f64, f64) {
        nearest_in_rects(
            x,
            y,
            self.pixels(self.outputs.iter().map(|o| o.logical_rect).collect()),
        )
        .unwrap_or((x, y))
    }

    /// Where a region is clicked: its center when that is on an output, otherwise the point of
    /// the region that lies on an output closest to the center.
    pub fn click_point(&self, region: Rect) -> (f64, f64) {
        let (cx, cy) = region.center();
        nearest_in_rects(cx, cy, self.pixels(self.clip_to_outputs(region)))
            .unwrap_or_else(|| self.snap_point(cx, cy))
    }

    /// The parts of `region` that lie on the outputs, in output order. Empty parts are dropped.
    pub fn clip_to_outputs(&self, region: Rect) -> Vec<Rect> {
        self.outputs
            .iter()
            .filter_map(|o| region.intersect(o.logical_rect))
            .collect()
    }

    /// Each rectangle paired with the logical size of a device pixel on the output it lies on.
    fn pixels(&self, rects: Vec<Rect>) -> Vec<(Rect, f64)> {
        rects
            .into_iter()
            .map(|rect| {
                // A rectangle lies on the output that covers its top-left corner.
                let pixel = self
                    .outputs
                    .iter()
                    .find(|o| o.logical_rect.contains_point(rect.x, rect.y))
                    .map_or(1.0, |o| 1.0 / o.render_scale());
                (rect, pixel)
            })
            .collect()
    }
}

/// The point among the rectangles nearest to `(x, y)`, each with its device pixel size: the
/// point itself when it is inside one.
fn nearest_in_rects(
    x: f64,
    y: f64,
    rects: impl IntoIterator<Item = (Rect, f64)>,
) -> Option<(f64, f64)> {
    let mut best: Option<(f64, f64, f64)> = None;
    for (rect, pixel) in rects {
        let (px, py) = rect.clamp_inside(x, y, pixel);
        let dist = (px - x).hypot(py - y);
        if best.is_none_or(|b| dist < b.2) {
            best = Some((px, py, dist));
        }
    }
    best.map(|b| (b.0, b.1))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout() -> OutputLayout {
        OutputLayout::new(vec![
            Output {
                id: OutputId(1),
                name: "HDMI-A-1".into(),
                logical_rect: Rect::new(1920.0, 0.0, 1920.0, 1080.0),
                physical_size: (1920, 1080),
                integer_scale: 1,
                preferred_scale_120: Some(120),
                transform_raw: 0,
            },
            Output {
                id: OutputId(2),
                name: "eDP-1".into(),
                logical_rect: Rect::new(3840.0, 0.0, 1920.0, 1080.0),
                physical_size: (1920, 1080),
                integer_scale: 1,
                preferred_scale_120: Some(120),
                transform_raw: 0,
            },
        ])
    }

    #[test]
    fn all_outputs_share_one_box() {
        let space = SelectionSpace::all(&layout());
        assert_eq!(space.outputs.len(), 2);
        assert_eq!(space.bbox, Rect::new(1920.0, 0.0, 3840.0, 1080.0));
        assert!(space.contains(3839.0, 1079.0));
        assert!(!space.contains(1000.0, 500.0), "left of the layout");
    }

    #[test]
    fn single_output_is_just_that_output() {
        let space = SelectionSpace::single(&layout(), OutputId(2)).unwrap();
        assert_eq!(space.outputs[0].name, "eDP-1");
        assert_eq!(space.bbox, Rect::new(3840.0, 0.0, 1920.0, 1080.0));
        assert!(!space.contains(2000.0, 100.0));
        assert!(SelectionSpace::single(&layout(), OutputId(9)).is_none());
    }

    #[test]
    fn click_point_is_the_center_when_on_an_output() {
        let space = SelectionSpace::all(&layout());
        assert_eq!(
            space.click_point(Rect::new(2000.0, 100.0, 800.0, 400.0)),
            (2400.0, 300.0)
        );
    }

    #[test]
    fn click_point_never_lands_in_a_gap() {
        // Two outputs with a 1920 px gap between them.
        let gapped = OutputLayout::new(vec![
            Output {
                id: OutputId(1),
                name: "L".into(),
                logical_rect: Rect::new(0.0, 0.0, 1920.0, 1080.0),
                physical_size: (1920, 1080),
                integer_scale: 1,
                preferred_scale_120: Some(120),
                transform_raw: 0,
            },
            Output {
                id: OutputId(2),
                name: "R".into(),
                logical_rect: Rect::new(3840.0, 0.0, 1920.0, 1080.0),
                physical_size: (1920, 1080),
                integer_scale: 1,
                preferred_scale_120: Some(120),
                transform_raw: 0,
            },
        ]);
        let space = SelectionSpace::all(&gapped);
        assert_eq!(space.bbox.width, 5760.0, "the box spans the gap");

        // A region that lies entirely in the gap: its center snaps to the nearest output edge,
        // half a pixel inside it: a point on the border belongs to no output.
        let (x, y) = space.click_point(Rect::new(2500.0, 400.0, 400.0, 200.0));
        assert_eq!((x, y), (1919.5, 500.0));
        assert!(space.contains(x, y));

        // A region straddling the gap: the point of its covered part nearest to its center.
        let (x, y) = space.click_point(Rect::new(1700.0, 0.0, 600.0, 1000.0));
        assert_eq!(
            (x, y),
            (1919.5, 500.0),
            "center (2000, 500) is 80 px into the gap"
        );
        assert!(space.contains(x, y));

        // A region hanging over the bottom-right corner of the layout.
        let (x, y) = space.click_point(Rect::new(5700.0, 1070.0, 400.0, 200.0));
        assert_eq!((x, y), (5759.5, 1079.5));
        assert!(space.contains(x, y));

        let (x, y) = space.snap_point(2880.0, 540.0);
        assert!(space.contains(x, y));
        // Beyond the layout on all sides: the nearest output's nearest pixel.
        assert_eq!(space.snap_point(9000.0, 9000.0), (5759.5, 1079.5));
        assert_eq!(space.snap_point(-9000.0, -9000.0), (0.0, 0.0));
    }

    #[test]
    fn snapped_points_follow_the_output_scale() {
        // A HiDPI output at scale 2: its device pixel is half a logical pixel.
        let hidpi = OutputLayout::new(vec![Output {
            id: OutputId(1),
            name: "H".into(),
            logical_rect: Rect::new(0.0, 0.0, 1280.0, 720.0),
            physical_size: (2560, 1440),
            integer_scale: 2,
            preferred_scale_120: Some(240),
            transform_raw: 0,
        }]);
        let space = SelectionSpace::all(&hidpi);
        assert_eq!(space.snap_point(5000.0, 500.0), (1279.75, 500.0));
    }

    #[test]
    fn clip_to_outputs_drops_uncovered_parts() {
        let space = SelectionSpace::all(&layout());
        let parts = space.clip_to_outputs(Rect::new(1000.0, -10.0, 2000.0, 1100.0));
        assert_eq!(parts.len(), 1, "only HDMI-A-1 is covered");
        assert_eq!(parts[0], Rect::new(1920.0, 0.0, 1080.0, 1080.0));
        assert!(space
            .clip_to_outputs(Rect::new(0.0, 0.0, 100.0, 100.0))
            .is_empty());
    }
}
