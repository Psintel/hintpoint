use std::collections::HashMap;

/// Axis-aligned rectangle in `f64` coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Rect {
    pub const fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub fn right(self) -> f64 {
        self.x + self.width
    }

    pub fn bottom(self) -> f64 {
        self.y + self.height
    }

    pub fn center(self) -> (f64, f64) {
        (self.x + self.width * 0.5, self.y + self.height * 0.5)
    }

    pub fn is_empty(self) -> bool {
        self.width <= 0.0 || self.height <= 0.0
    }

    pub fn contains_point(self, px: f64, py: f64) -> bool {
        !self.is_empty() && px >= self.x && px < self.right() && py >= self.y && py < self.bottom()
    }

    pub fn intersect(self, other: Rect) -> Option<Rect> {
        let x0 = self.x.max(other.x);
        let y0 = self.y.max(other.y);
        let x1 = self.right().min(other.right());
        let y1 = self.bottom().min(other.bottom());
        let w = x1 - x0;
        let h = y1 - y0;
        if w > 0.0 && h > 0.0 {
            Some(Rect::new(x0, y0, w, h))
        } else {
            None
        }
    }

    /// The smallest rect that contains both `self` and `other`.
    pub fn union(self, other: Rect) -> Rect {
        let x = self.x.min(other.x);
        let y = self.y.min(other.y);
        let right = self.right().max(other.right());
        let bottom = self.bottom().max(other.bottom());
        Rect::new(x, y, right - x, bottom - y)
    }

    /// Squared Euclidean distance from `(px, py)` to the nearest point on `self`.
    pub fn distance_sq_to_point(self, px: f64, py: f64) -> f64 {
        let cx = px.clamp(self.x, self.right());
        let cy = py.clamp(self.y, self.bottom());
        let dx = px - cx;
        let dy = py - cy;
        dx * dx + dy * dy
    }

    /// Clamp `(px, py)` to the nearest point inside or on the boundary of `self`.
    pub fn clamp_point(self, px: f64, py: f64) -> (f64, f64) {
        (
            px.clamp(self.x, self.right()),
            py.clamp(self.y, self.bottom()),
        )
    }

    /// The nearest point to `(px, py)` that points at a pixel of `self`. `pixel` is the logical
    /// size of one device pixel.
    ///
    /// Unlike [`Rect::clamp_point`], the right and bottom edges stop half a pixel short of the
    /// border, at the center of the last pixel: a point exactly on the border belongs to no
    /// output (invariant I1), and the center of a pixel tolerates rounding along the way.
    pub fn clamp_inside(self, px: f64, py: f64, pixel: f64) -> (f64, f64) {
        let inset = (pixel * 0.5).min(self.width * 0.5).min(self.height * 0.5);
        (
            px.clamp(self.x, self.right() - inset),
            py.clamp(self.y, self.bottom() - inset),
        )
    }
}

/// Stable identifier for an output within a Wayland session (the `wl_registry` global name).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct OutputId(pub u32);

/// Raw state accumulated from `wl_output` and `zxdg_output_v1` events for a single output.
#[derive(Debug, Clone)]
pub struct OutputState {
    pub id: OutputId,
    /// Connector name (e.g. `HDMI-A-1`, `eDP-1`) from `wl_output.name` (v4) or `zxdg_output_v1.name`.
    pub name: Option<String>,
    pub description: Option<String>,
    /// Physical panel pixel size from `wl_output.mode` (current mode, before transform).
    pub physical_size: Option<(i32, i32)>,
    /// Integer scale factor from `wl_output.scale`.
    pub integer_scale: i32,
    /// Raw transform value from `wl_output.geometry` (0..=7).
    pub transform_raw: u32,
    /// Compositor global logical position from `zxdg_output_v1.logical_position`.
    pub logical_position: Option<(i32, i32)>,
    /// Compositor global logical size from `zxdg_output_v1.logical_size`.
    pub logical_size: Option<(i32, i32)>,
    /// Fallback global position from `wl_output.geometry` (used ONLY if compositor lacks xdg-output).
    pub wl_geometry_position: Option<(i32, i32)>,
}

impl OutputState {
    pub fn new(id: OutputId) -> Self {
        Self {
            id,
            name: None,
            description: None,
            physical_size: None,
            integer_scale: 1,
            transform_raw: 0,
            logical_position: None,
            logical_size: None,
            wl_geometry_position: None,
        }
    }

    /// True once we have enough geometry to map overlays and convert coordinates.
    pub fn is_ready(&self) -> bool {
        let has_pos = self.logical_position.is_some() || self.wl_geometry_position.is_some();
        let has_size = self.logical_size.is_some() || self.physical_size.is_some();
        has_pos && has_size
    }
}

/// Resolved, usable geometry of a single monitor output.
#[derive(Debug, Clone, PartialEq)]
pub struct Output {
    pub id: OutputId,
    pub name: String,
    /// Global logical rectangle in compositor space (GL). May have negative origin.
    pub logical_rect: Rect,
    /// Physical panel pixel dimensions (width, height) in native orientation.
    pub physical_size: (i32, i32),
    /// Integer scale from `wl_output.scale` (always >= 1).
    pub integer_scale: i32,
    /// Preferred fractional scale numerator with denominator 120, if received via
    /// `wp_fractional_scale_v1`. Example: 120 = 1.0, 150 = 1.25, 180 = 1.5, 240 = 2.0.
    pub preferred_scale_120: Option<u32>,
    /// Raw `wl_output.transform` enum value (0=normal, 1=90, 2=180, 3=270, 4..7=flipped).
    pub transform_raw: u32,
}

impl Output {
    /// Effective scale factor as `f64` (`preferred_scale_120 / 120.0`, falling back to `integer_scale`).
    pub fn render_scale(&self) -> f64 {
        match self.preferred_scale_120 {
            Some(s120) if s120 > 0 => f64::from(s120) / 120.0,
            _ => f64::from(self.integer_scale.max(1)),
        }
    }

    /// Compute exact physical buffer dimensions `(buf_w, buf_h)` for this output's full-screen overlay.
    ///
    /// Follows `fractional-scale-v1`: when a fractional scale is active, buffer scale stays 1 and
    /// buffer size is `round_half_away_from_zero(logical_size * preferred_scale / 120)` using exact
    /// integer arithmetic to prevent floating-point drift.
    /// When fractional scale is unavailable, uses `logical_size * integer_scale`.
    pub fn buffer_size(&self) -> (u32, u32) {
        let lw = self.logical_rect.width.round().max(1.0) as u64;
        let lh = self.logical_rect.height.round().max(1.0) as u64;
        match self.preferred_scale_120 {
            Some(s120) if s120 > 0 => {
                let s = u64::from(s120);
                let bw = (lw * s + 60) / 120;
                let bh = (lh * s + 60) / 120;
                (bw.max(1) as u32, bh.max(1) as u32)
            }
            _ => {
                let s = u64::from(self.integer_scale.max(1) as u32);
                ((lw * s).max(1) as u32, (lh * s).max(1) as u32)
            }
        }
    }
}

/// Snapshot of all ready outputs and their combined layout geometry.
#[derive(Debug, Clone, Default)]
pub struct OutputLayout {
    outputs: Vec<Output>,
}

impl OutputLayout {
    pub fn new(outputs: Vec<Output>) -> Self {
        Self { outputs }
    }

    pub fn outputs(&self) -> &[Output] {
        &self.outputs
    }

    /// Mutable access to the output list (used to inject `preferred_scale_120` after overlays map).
    pub fn outputs_mut(&mut self) -> &mut [Output] {
        &mut self.outputs
    }

    pub fn get(&self, id: OutputId) -> Option<&Output> {
        self.outputs.iter().find(|o| o.id == id)
    }

    pub fn get_mut(&mut self, id: OutputId) -> Option<&mut Output> {
        self.outputs.iter_mut().find(|o| o.id == id)
    }

    pub fn find_by_name(&self, name: &str) -> Option<&Output> {
        self.outputs.iter().find(|o| o.name == name)
    }

    /// Bounding box of the entire layout in global logical (GL) coordinates.
    ///
    /// Matches `wlr_output_layout_get_box(layout, NULL)` and Hyprland's `mappedArea`:
    /// union of all outputs' logical boxes. Returns `None` if there are no outputs.
    pub fn bounding_box(&self) -> Option<Rect> {
        let first = self.outputs.first()?;
        let mut min_x = first.logical_rect.x;
        let mut min_y = first.logical_rect.y;
        let mut max_x = first.logical_rect.right();
        let mut max_y = first.logical_rect.bottom();
        for o in &self.outputs[1..] {
            min_x = min_x.min(o.logical_rect.x);
            min_y = min_y.min(o.logical_rect.y);
            max_x = max_x.max(o.logical_rect.right());
            max_y = max_y.max(o.logical_rect.bottom());
        }
        Some(Rect::new(min_x, min_y, max_x - min_x, max_y - min_y))
    }

    /// Find the output containing `(gx, gy)` in global logical coordinates.
    pub fn output_at(&self, gx: f64, gy: f64) -> Option<&Output> {
        self.outputs
            .iter()
            .find(|o| o.logical_rect.contains_point(gx, gy))
    }

    /// Find the nearest output to `(gx, gy)` in global logical coordinates.
    /// Used for invariant I1 (snapping a point in a layout gap to the closest output).
    pub fn nearest_output(&self, gx: f64, gy: f64) -> Option<&Output> {
        self.outputs.iter().min_by(|a, b| {
            let da = a.logical_rect.distance_sq_to_point(gx, gy);
            let db = b.logical_rect.distance_sq_to_point(gx, gy);
            da.total_cmp(&db)
        })
    }
}

/// Single source of truth for all multi-monitor coordinate conversions (GL <-> OL <-> BP).
///
/// Coordinate spaces (see PLAN.md §3):
/// - **GL** (Global Logical): compositor space, `f64`, may have negative origin and gaps.
/// - **OL** (Output-Local Logical): `GL - output.logical_rect.origin`.
/// - **BP** (Buffer Pixels): physical pixels of the output's overlay buffer.
#[derive(Debug, Clone, Copy)]
pub struct OutputMap<'a> {
    output: &'a Output,
}

impl<'a> OutputMap<'a> {
    pub fn new(output: &'a Output) -> Self {
        Self { output }
    }

    pub fn output(&self) -> &'a Output {
        self.output
    }

    /// Global logical -> output-local logical.
    pub fn gl_to_ol(&self, gx: f64, gy: f64) -> (f64, f64) {
        (
            gx - self.output.logical_rect.x,
            gy - self.output.logical_rect.y,
        )
    }

    /// Output-local logical -> global logical.
    pub fn ol_to_gl(&self, ox: f64, oy: f64) -> (f64, f64) {
        (
            ox + self.output.logical_rect.x,
            oy + self.output.logical_rect.y,
        )
    }

    /// Global logical rect -> output-local logical intersection (None if disjoint).
    pub fn gl_rect_to_ol(&self, rect: Rect) -> Option<Rect> {
        let clipped = rect.intersect(self.output.logical_rect)?;
        Some(Rect::new(
            clipped.x - self.output.logical_rect.x,
            clipped.y - self.output.logical_rect.y,
            clipped.width,
            clipped.height,
        ))
    }

    /// Output-local logical -> buffer pixels.
    pub fn ol_to_bp(&self, ox: f64, oy: f64) -> (f64, f64) {
        let s = self.output.render_scale();
        (ox * s, oy * s)
    }

    /// Buffer pixels -> output-local logical.
    pub fn bp_to_ol(&self, bx: f64, by: f64) -> (f64, f64) {
        let s = self.output.render_scale();
        (bx / s, by / s)
    }

    /// Global logical -> buffer pixels.
    pub fn gl_to_bp(&self, gx: f64, gy: f64) -> (f64, f64) {
        let (ox, oy) = self.gl_to_ol(gx, gy);
        self.ol_to_bp(ox, oy)
    }

    /// Buffer pixels -> global logical.
    pub fn bp_to_gl(&self, bx: f64, by: f64) -> (f64, f64) {
        let (ox, oy) = self.bp_to_ol(bx, by);
        self.ol_to_gl(ox, oy)
    }
}

/// Mutable accumulator tracking `wl_output` + `zxdg_output_v1` events until ready.
#[derive(Debug, Default)]
pub struct LayoutBuilder {
    outputs: HashMap<OutputId, OutputState>,
}

impl LayoutBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, id: OutputId) -> &mut OutputState {
        self.outputs
            .entry(id)
            .or_insert_with(|| OutputState::new(id))
    }

    pub fn get_mut(&mut self, id: OutputId) -> Option<&mut OutputState> {
        self.outputs.get_mut(&id)
    }

    pub fn remove(&mut self, id: OutputId) -> Option<OutputState> {
        self.outputs.remove(&id)
    }

    pub fn snapshot(&self) -> OutputLayout {
        let mut ready: Vec<Output> = self
            .outputs
            .values()
            .filter(|s| s.is_ready())
            .map(|s| {
                // Per Wayland spec & river live probe: prefer xdg_output over wl_output.geometry.
                let (lx, ly) = s
                    .logical_position
                    .or(s.wl_geometry_position)
                    .unwrap_or((0, 0));
                let (lw, lh) = match (s.logical_size, s.physical_size) {
                    (Some(sz), _) => sz,
                    (None, Some((pw, ph))) => {
                        let sc = s.integer_scale.max(1);
                        ((pw + sc / 2) / sc, (ph + sc / 2) / sc)
                    }
                    (None, None) => (0, 0),
                };
                let physical_size = s.physical_size.unwrap_or((lw, lh));
                Output {
                    id: s.id,
                    name: s
                        .name
                        .clone()
                        .unwrap_or_else(|| format!("output-{}", s.id.0)),
                    logical_rect: Rect::new(
                        f64::from(lx),
                        f64::from(ly),
                        f64::from(lw),
                        f64::from(lh),
                    ),
                    physical_size,
                    integer_scale: s.integer_scale.max(1),
                    preferred_scale_120: None,
                    transform_raw: s.transform_raw,
                }
            })
            .collect();
        ready.sort_by(|a, b| {
            a.logical_rect
                .x
                .total_cmp(&b.logical_rect.x)
                .then_with(|| a.logical_rect.y.total_cmp(&b.logical_rect.y))
                .then_with(|| a.name.cmp(&b.name))
        });
        OutputLayout::new(ready)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[allow(clippy::too_many_arguments)]
    fn mk_output(
        id: u32,
        name: &str,
        x: f64,
        y: f64,
        w: f64,
        h: f64,
        int_scale: i32,
        frac_120: Option<u32>,
    ) -> Output {
        Output {
            id: OutputId(id),
            name: name.to_string(),
            logical_rect: Rect::new(x, y, w, h),
            physical_size: ((w * int_scale as f64) as i32, (h * int_scale as f64) as i32),
            integer_scale: int_scale,
            preferred_scale_120: frac_120,
            transform_raw: 0,
        }
    }

    #[test]
    fn river_live_layout_non_zero_origin() {
        // Matches the real river setup: HDMI-A-1 at (1920, 0), eDP-1 at (3840, 0).
        let layout = OutputLayout::new(vec![
            mk_output(1, "HDMI-A-1", 1920.0, 0.0, 1920.0, 1080.0, 1, Some(120)),
            mk_output(2, "eDP-1", 3840.0, 0.0, 1920.0, 1080.0, 1, Some(120)),
        ]);

        let bbox = layout.bounding_box().unwrap();
        assert_eq!(bbox, Rect::new(1920.0, 0.0, 3840.0, 1080.0));

        // Point (0, 0) is NOT inside any output!
        assert!(layout.output_at(0.0, 0.0).is_none());
        // Nearest output to (0, 0) snaps to HDMI-A-1's left edge (1920, 0).
        assert_eq!(layout.nearest_output(0.0, 0.0).unwrap().name, "HDMI-A-1");

        // Coordinate conversion on second output.
        let edp = layout.find_by_name("eDP-1").unwrap();
        let map = OutputMap::new(edp);
        assert_eq!(map.gl_to_ol(4800.0, 540.0), (960.0, 540.0));
        assert_eq!(map.ol_to_gl(960.0, 540.0), (4800.0, 540.0));
        assert_eq!(map.gl_to_bp(4800.0, 540.0), (960.0, 540.0));
    }

    #[test]
    fn mixed_fractional_scales_and_negative_origin() {
        // Left 4K monitor at (-2560, -300) logical size 2560x1440 (scale 1.5 -> 3840x2160 buffer).
        // Right 1080p monitor at (0, 0) logical size 1920x1080 (scale 1.25 -> 2400x1350 buffer).
        let layout = OutputLayout::new(vec![
            mk_output(1, "DP-1", -2560.0, -300.0, 2560.0, 1440.0, 2, Some(180)),
            mk_output(2, "HDMI-A-1", 0.0, 0.0, 1920.0, 1080.0, 1, Some(150)),
        ]);

        let left = layout.find_by_name("DP-1").unwrap();
        let right = layout.find_by_name("HDMI-A-1").unwrap();
        assert_eq!(left.buffer_size(), (3840, 2160));
        assert_eq!(right.buffer_size(), (2400, 1350));

        let map_l = OutputMap::new(left);
        let (ox, oy) = map_l.gl_to_ol(-1280.0, 420.0);
        assert_eq!((ox, oy), (1280.0, 720.0));
        assert_eq!(map_l.ol_to_bp(ox, oy), (1920.0, 1080.0));
        assert_eq!(map_l.bp_to_gl(1920.0, 1080.0), (-1280.0, 420.0));

        let bbox = layout.bounding_box().unwrap();
        // DP-1: x in [-2560, 0], y in [-300, 1140]; HDMI-A-1: x in [0, 1920], y in [0, 1080]
        // Union bbox: x in [-2560, 1920] (w=4480), y in [-300, 1140] (h=1440).
        assert_eq!(bbox, Rect::new(-2560.0, -300.0, 4480.0, 1440.0));
    }

    #[test]
    fn fractional_buffer_rounding_halfway_away_from_zero() {
        // Odd logical dimension 1365 at scale 1.25 (150/120): 1365 * 150 / 120 = 1706.25 -> 1706
        let o1 = mk_output(1, "A", 0.0, 0.0, 1365.0, 767.0, 1, Some(150));
        assert_eq!(o1.buffer_size(), (1706, 959));

        // Halfway case: 1 * 60 / 120 = 0.5 -> rounds away from zero to 1.
        let o2 = mk_output(2, "B", 0.0, 0.0, 1.0, 3.0, 1, Some(60));
        assert_eq!(o2.buffer_size(), (1, 2));
    }

    #[test]
    fn gap_between_outputs_invariant_i1() {
        let layout = OutputLayout::new(vec![
            mk_output(1, "L", 0.0, 0.0, 1920.0, 1080.0, 1, Some(120)),
            mk_output(2, "R", 3840.0, 0.0, 1920.0, 1080.0, 1, Some(120)),
        ]);
        assert!(layout.output_at(2880.0, 540.0).is_none());
        let snapped = layout.nearest_output(2900.0, 540.0).unwrap();
        assert_eq!(snapped.name, "R");
        assert_eq!(
            snapped.logical_rect.clamp_point(2900.0, 540.0),
            (3840.0, 540.0)
        );
    }

    #[test]
    fn inside_clamp_stays_off_the_border() {
        let rect = Rect::new(0.0, 0.0, 1920.0, 1080.0);
        // At scale 1 a device pixel is one logical pixel: the last pixel's center is half a
        // pixel from the border.
        assert_eq!(rect.clamp_inside(2500.0, 500.0, 1.0), (1919.5, 500.0));
        assert_eq!(rect.clamp_inside(2000.0, 2000.0, 1.0), (1919.5, 1079.5));
        assert_eq!(rect.clamp_inside(1919.75, 10.0, 1.0), (1919.5, 10.0));
        // Left and top edges are inclusive already.
        assert_eq!(rect.clamp_inside(-50.0, -50.0, 1.0), (0.0, 0.0));
        // At scale 2 the device pixel is half a logical pixel.
        assert_eq!(rect.clamp_inside(2500.0, 500.0, 0.5), (1919.75, 500.0));
        // A point well inside is left alone.
        assert_eq!(rect.clamp_inside(120.0, 108.0, 1.0), (120.0, 108.0));
        // Every result lies strictly inside the rectangle.
        for &(px, py) in &[(2500.0, 500.0), (1919.75, 1079.9), (1920.0, 0.0)] {
            let (x, y) = rect.clamp_inside(px, py, 1.0);
            assert!(rect.contains_point(x, y), "({x}, {y}) is on the border");
        }
    }

    #[test]
    fn layout_builder_prefers_xdg_output_over_wl_geometry() {
        let mut b = LayoutBuilder::new();
        let s = b.insert(OutputId(10));
        s.name = Some("HDMI-A-1".into());
        s.wl_geometry_position = Some((0, 0)); // river reports (0,0) here!
        s.logical_position = Some((1920, 0)); // xdg_output has the truth
        s.logical_size = Some((1920, 1080));
        s.physical_size = Some((1920, 1080));

        let layout = b.snapshot();
        assert_eq!(layout.outputs().len(), 1);
        assert_eq!(
            layout.outputs()[0].logical_rect,
            Rect::new(1920.0, 0.0, 1920.0, 1080.0)
        );
    }
}
