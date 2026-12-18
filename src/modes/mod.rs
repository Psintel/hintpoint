//! The mode chain (spec §3): what each key means in the current mode, how a mode hands its
//! selection to the next one, and how Backspace steps back through the whole chain.

use crate::config::{Config, FontSizeSpec, Mode};
use crate::input::{ArrowDir, KeyboardMapper, Quadrant, SpecialKey};
use crate::layout::{OutputId, OutputLayout, Rect};
use crate::region::{
    bounding_box, build_tiles, filter_by_prefix, grid_shape, label_for, label_width, RegionSpec,
    SelectionSpace, Tile,
};

/// The smallest cell a recursive descent may produce, in logical pixels: below this the labels
/// would be unreadable.
const MIN_CELL_SIZE: f64 = 8.0;
use crate::render::{Prim, Rgba, Scene};

/// What to do once the cursor has reached the target point.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WarpThen {
    /// Press and release this evdev button.
    Click { button: u32 },
    /// Press this button and keep it held: the first half of a drag.
    Press { button: u32 },
    /// Release a button held by `Press`: the second half of a drag.
    Release { button: u32 },
    /// Move the cursor only.
    MoveOnly,
}

/// Result of processing a key (or of starting the session).
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// Nothing changed.
    None,
    /// The overlays must be redrawn.
    Redraw,
    /// Move the cursor to this global logical point, then continue with `then`.
    Warp { point: (f64, f64), then: WarpThen },
    /// End the session with this exit code; no click is pending.
    Exit { code: i32 },
}

/// Tile mode: a grid over the region, selected by typing the tile's label. A single match
/// advances to the next mode at once — tile is a plain "move into the area".
struct TileStep {
    /// The region this step selects in.
    entry_region: Rect,
    tiles: Vec<Tile>,
    /// Characters typed so far.
    prefix: String,
}

/// Bisect mode: the region divides into four quadrants; the first four home-row keys pick
/// one (`a` = top left, `s` = top right, `d` = bottom left, `f` = bottom right) and it divides
/// again, until Enter accepts what remains.
struct BisectStep {
    /// The region this step started from.
    entry_region: Rect,
    /// The region left after the quadrants chosen so far.
    region: Rect,
    /// The region before each chosen quadrant, oldest first. Backspace undoes these.
    history: Vec<Rect>,
}

impl BisectStep {
    /// The two lines that divide the region into quadrants: vertical, horizontal.
    fn cut_lines(region: Rect) -> (Rect, Rect) {
        (
            Rect::new(region.x + region.width / 2.0, region.y, 1.0, region.height),
            Rect::new(region.x, region.y + region.height / 2.0, region.width, 1.0),
        )
    }

    /// Whether the region is still large enough to divide into four useful quadrants.
    fn can_divide(&self) -> bool {
        self.region.width >= 2.0 && self.region.height >= 2.0
    }

    /// Keep one quadrant and remember what was there before. The halves are exact in the float
    /// coordinate space: no area is lost or shared.
    fn choose(&mut self, quadrant: Quadrant) -> bool {
        if !self.can_divide() {
            return false;
        }
        let r = self.region;
        let (half_w, half_h) = (r.width / 2.0, r.height / 2.0);
        self.region = match quadrant {
            Quadrant::TopLeft => Rect::new(r.x, r.y, half_w, half_h),
            Quadrant::TopRight => Rect::new(r.x + half_w, r.y, r.width - half_w, half_h),
            Quadrant::BottomLeft => Rect::new(r.x, r.y + half_h, half_w, r.height - half_h),
            Quadrant::BottomRight => Rect::new(
                r.x + half_w,
                r.y + half_h,
                r.width - half_w,
                r.height - half_h,
            ),
        };
        self.history.push(r);
        true
    }

    /// Undo the last quadrant. False when there is nothing left to undo.
    fn unchoose(&mut self) -> bool {
        match self.history.pop() {
            Some(region) => {
                self.region = region;
                true
            }
            None => false,
        }
    }
}

/// Split mode: the arrows move the region's edges inward, carving the selected rectangle out
/// of the region; Enter accepts what remains.
struct SplitStep {
    /// The region this step started from.
    entry_region: Rect,
    /// The region left after the edge moves chosen so far.
    region: Rect,
    /// The region before each edge move, oldest first. Backspace undoes these.
    history: Vec<Rect>,
}

impl SplitStep {
    /// One press moves an edge by an eighth of the region's dimension.
    const STEP_DIVISOR: f64 = 8.0;

    /// Keep the side the arrow points at and move the opposite edge inward: Right keeps the
    /// right part (the left edge moves), Down keeps the bottom (the top edge moves).
    fn choose(&mut self, dir: ArrowDir) -> bool {
        let r = self.region;
        let (step_x, step_y) = (
            (r.width / Self::STEP_DIVISOR).max(1.0),
            (r.height / Self::STEP_DIVISOR).max(1.0),
        );
        let next = match dir {
            ArrowDir::Left => Rect::new(r.x, r.y, (r.width - step_x).max(1.0), r.height),
            ArrowDir::Right => Rect::new(r.x + step_x, r.y, (r.width - step_x).max(1.0), r.height),
            ArrowDir::Up => Rect::new(r.x, r.y, r.width, (r.height - step_y).max(1.0)),
            ArrowDir::Down => Rect::new(r.x, r.y + step_y, r.width, (r.height - step_y).max(1.0)),
        };
        if next == r {
            return false;
        }
        self.history.push(r);
        self.region = next;
        true
    }

    /// Undo the last edge move. False when there is nothing left to undo.
    fn unchoose(&mut self) -> bool {
        match self.history.pop() {
            Some(region) => {
                self.region = region;
                true
            }
            None => false,
        }
    }
}

/// Recursive tile mode: the region is gridded like tile mode, but when the typed label
/// matches exactly one tile, that tile is gridded in turn — as deep as the cells stay
/// readable. Enter accepts the tile the descent ended on.
struct RecursiveStep {
    /// The region this step started from.
    entry_region: Rect,
    /// The region selected so far: the tile of the deepest level with a single match.
    region: Rect,
    tiles: Vec<Tile>,
    /// Characters typed so far on the current level.
    prefix: String,
    /// How many label symbols there are; the grid density of every level.
    symbol_count: usize,
    /// The region, prefix and tiles before each descent, oldest first. Backspace undoes these.
    history: Vec<(Rect, String, Vec<Tile>)>,
}

impl RecursiveStep {
    /// A sub-grid must offer at least two cells, and its cells must stay large enough for a
    /// label, or the descent stops here.
    fn can_descend(&self, tile: Rect) -> bool {
        let (cols, rows) = grid_shape(tile.width, tile.height, self.symbol_count);
        cols >= 2 && rows >= 2 && tile.width / cols as f64 >= MIN_CELL_SIZE
    }

    /// Grid `region` and descend into it.
    fn descend(&mut self, tile: Rect, symbols: &[char]) {
        let parent = (
            self.region,
            self.prefix.clone(),
            std::mem::take(&mut self.tiles),
        );
        self.history.push(parent);
        self.region = tile;
        self.tiles = build_tiles(&[tile], self.symbol_count, symbols);
        self.prefix = String::new();
    }
}

/// Floating mode: regions handed in from stdin or the configuration, selected by typing a
/// label, exactly like tiles but without a grid.
struct FloatingStep {
    /// The region this step started from; regions outside it are dropped.
    entry_region: Rect,
    /// The regions that lie in the entry region, labeled in order.
    regions: Vec<Tile>,
    /// Characters typed so far.
    prefix: String,
}

enum Step {
    Tile(TileStep),
    Bisect(BisectStep),
    Split(SplitStep),
    Floating(FloatingStep),
    Recursive(RecursiveStep),
}

impl Step {
    fn entry_region(&self) -> Rect {
        match self {
            Self::Tile(step) => step.entry_region,
            Self::Bisect(step) => step.entry_region,
            Self::Split(step) => step.entry_region,
            Self::Floating(step) => step.entry_region,
            Self::Recursive(step) => step.entry_region,
        }
    }
}

/// Tile mode settings, copied from the configuration. The recursive mode reuses them: the
/// cell count (or the symbols it falls back to) is also its grid density.
struct TileSettings {
    symbols: Vec<char>,
    /// Target cell count per grid level; 0 follows the number of label symbols.
    cells: usize,
    font_size: FontSizeSpec,
    label: Rgba,
    label_match: Rgba,
    selectable_bg: Rgba,
    selectable_border: Rgba,
    backdrop: Rgba,
}

/// Bisect mode settings, copied from the configuration.
struct BisectSettings {
    marker: Rgba,
    cut: Rgba,
    border: Rgba,
}

/// Split mode settings, copied from the configuration.
struct SplitSettings {
    cut: Rgba,
    border: Rgba,
}

/// One selection session: the configured chain of modes, running from the start scope down to a
/// region small enough to act on.
pub struct Session {
    chain: Vec<Mode>,
    space: SelectionSpace,
    steps: Vec<Step>,
    /// Index in `chain` of the mode that is running.
    mode_index: usize,
    /// Region selected so far, in global logical coordinates. Starts as the whole scope.
    region: Rect,
    click_button: u32,
    cancel_code: i32,
    tile: TileSettings,
    bisect: BisectSettings,
    split: SplitSettings,
    /// Drag mode: the click mode presses on the first pass and releases on the second.
    drag: bool,
    /// 0 before the press, 1 while the button is held and the second pass runs.
    drag_stage: u32,
    /// Wait for a confirm key before the click mode clicks (`general.confirm_before_click`).
    confirm_before_click: bool,
    /// The click mode is armed: the crosshair is up, Enter clicks, Esc cancels.
    pending_click: bool,
    /// Regions for floating mode, from stdin or the configuration.
    region_specs: Vec<RegionSpec>,
    /// What the overlays show for the current state.
    pub scene: Scene,
    /// The backdrop for outputs outside the scope, which are dimmed and not selectable.
    pub dimmed_scene: Scene,
    /// Last click target: its region and the point that would be clicked.
    pub last_target: Option<Target>,
}

/// A point hintpoint is about to act on.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Target {
    /// The region the point was derived from.
    pub region: Rect,
    /// Global logical coordinates.
    pub point: (f64, f64),
    /// The output the point lies on.
    pub output: OutputId,
}

impl Session {
    /// Build a session. `region_specs` feeds floating mode; piped stdin replaces the
    /// configuration's `[[regions]]`.
    pub fn new(
        cfg: &Config,
        space: SelectionSpace,
        region_specs: &[RegionSpec],
    ) -> Result<Self, String> {
        let chain = cfg.general.modes.0.clone();
        if let Some(mode) = chain.iter().find(|m| !m.implemented()) {
            return Err(format!(
                "mode '{}' is not implemented in this build",
                mode.name()
            ));
        }
        let t = &cfg.mode_tile;
        let tile = TileSettings {
            symbols: cfg.label_symbols(),
            cells: if t.grid_cells > 0 {
                t.grid_cells
            } else {
                cfg.label_symbols().len()
            },
            font_size: t.label_font_size,
            label: t.label_color,
            label_match: t.label_select_color,
            selectable_bg: t.selectable_bg_color,
            selectable_border: t.selectable_border_color,
            backdrop: t.unselectable_bg_color,
        };
        let b = &cfg.mode_bisect;
        let bisect = BisectSettings {
            marker: b.marker_color,
            cut: b.cut_color,
            border: b.border_color,
        };
        let s = &cfg.mode_split;
        let split = SplitSettings {
            cut: s.cut_color,
            border: s.border_color,
        };
        let backdrop = t.unselectable_bg_color;
        let region = space.bbox;
        let mut session = Self {
            chain,
            space,
            steps: Vec::new(),
            mode_index: 0,
            region,
            click_button: cfg.mode_click.button.evdev(),
            cancel_code: cfg.general.cancellation_status_code,
            tile,
            bisect,
            split,
            drag: false,
            drag_stage: 0,
            confirm_before_click: cfg.general.confirm_before_click,
            pending_click: false,
            region_specs: region_specs.to_vec(),
            scene: Scene::default(),
            dimmed_scene: Scene::dimmed(backdrop),
            last_target: None,
        };
        session.enter_mode()?;
        Ok(session)
    }

    pub fn space(&self) -> &SelectionSpace {
        &self.space
    }

    /// The region selected so far.
    pub fn region(&self) -> Rect {
        self.region
    }

    /// The region the current mode is working on: the bisect's remaining region, or the tiles
    /// matched so far. This is what the overlays draw.
    pub fn working_region(&self) -> Rect {
        match self.steps.last() {
            Some(Step::Bisect(step)) => step.region,
            Some(Step::Split(step)) => step.region,
            Some(Step::Tile(step)) => bounding_box(&filter_by_prefix(&step.tiles, &step.prefix))
                .unwrap_or(step.entry_region),
            Some(Step::Floating(step)) => {
                bounding_box(&filter_by_prefix(&step.regions, &step.prefix))
                    .unwrap_or(step.entry_region)
            }
            Some(Step::Recursive(step)) => {
                bounding_box(&filter_by_prefix(&step.tiles, &step.prefix)).unwrap_or(step.region)
            }
            None => self.region,
        }
    }

    /// Whether the last mode of the chain completed its selection.
    pub fn finished(&self) -> bool {
        self.mode_index >= self.chain.len()
    }

    /// Hand floating mode its regions, replacing whatever came from the configuration. Without
    /// regions, a chain with floating mode fails when the mode is entered.
    /// Enable drag mode. The chain must contain the click mode; the first pass of the chain
    /// presses the button at the selected point, the second pass releases it.
    pub fn drag(mut self, enabled: bool) -> Result<Self, String> {
        if enabled && !self.chain.contains(&Mode::Click) {
            return Err(
                "--drag needs a click mode in the chain to know where to press and release"
                    .to_string(),
            );
        }
        self.drag = enabled;
        Ok(self)
    }

    /// What the first mode does once entered. A chain that starts with `click` acts at once.
    pub fn start(&mut self) -> Outcome {
        self.mode_entered()
    }

    /// What the current mode does once entered: a click mode acts at once, the others draw.
    fn mode_entered(&mut self) -> Outcome {
        match self.chain[self.mode_index] {
            Mode::Click => {
                // The keyboard-only workflow: the selection is done, the crosshair is up, and
                // a confirm key fires the click. Drag keeps its automatic two-pass behavior.
                if !self.drag && self.confirm_before_click {
                    self.pending_click = true;
                    self.rebuild_scene();
                    return Outcome::Redraw;
                }
                let button = self.click_button;
                // The point belongs to the region selected in this pass; capture it before the
                // drag restart winds the chain back to the whole scope.
                let point = self.space.click_point(self.region);
                let then = match (self.drag, self.drag_stage) {
                    (false, _) => WarpThen::Click { button },
                    (true, 0) => {
                        // The press is the middle of the drag: the whole chain starts over for
                        // the second selection, with the overlays up again.
                        if let Err(e) = self.restart_for_release() {
                            eprintln!("hintpoint: {e}");
                            return Outcome::Exit {
                                code: crate::exit::CONFIG,
                            };
                        }
                        WarpThen::Press { button }
                    }
                    (true, _) => WarpThen::Release { button },
                };
                Outcome::Warp { point, then }
            }
            _ => Outcome::Redraw,
        }
    }

    /// Wind the chain back to its first mode for the drag's second pass.
    fn restart_for_release(&mut self) -> Result<(), String> {
        self.drag_stage = 1;
        self.mode_index = 0;
        self.steps.clear();
        self.region = self.space.bbox;
        self.enter_mode()
    }

    fn enter_mode(&mut self) -> Result<(), String> {
        match self.chain[self.mode_index] {
            Mode::Tile | Mode::Recursive => {
                // Each covered part of the region gets its own grid, so no tile crosses outputs.
                let rects = self.space.clip_to_outputs(self.region);
                if rects.is_empty() {
                    return Err("the selection scope has no selectable area".to_string());
                }
                let tiles = build_tiles(&rects, self.tile.cells, &self.tile.symbols);
                if self.chain[self.mode_index] == Mode::Tile {
                    self.steps.push(Step::Tile(TileStep {
                        entry_region: self.region,
                        tiles,
                        prefix: String::new(),
                    }));
                } else {
                    self.steps.push(Step::Recursive(RecursiveStep {
                        entry_region: self.region,
                        region: self.region,
                        tiles,
                        prefix: String::new(),
                        symbol_count: self.tile.cells,
                        history: Vec::new(),
                    }));
                }
                self.rebuild_scene();
                Ok(())
            }
            Mode::Bisect => {
                if self.region.is_empty() {
                    return Err("the selection scope has no selectable area".to_string());
                }
                self.steps.push(Step::Bisect(BisectStep {
                    entry_region: self.region,
                    region: self.region,
                    history: Vec::new(),
                }));
                self.rebuild_scene();
                Ok(())
            }
            Mode::Split => {
                if self.region.is_empty() {
                    return Err("the selection scope has no selectable area".to_string());
                }
                self.steps.push(Step::Split(SplitStep {
                    entry_region: self.region,
                    region: self.region,
                    history: Vec::new(),
                }));
                self.rebuild_scene();
                Ok(())
            }
            Mode::Floating => {
                if self.region_specs.is_empty() {
                    return Err(
                        "floating mode has no regions: pipe them to stdin (`800x600+100+50` per line) or declare [[regions]] in the configuration"
                            .to_string(),
                    );
                }
                let layout = OutputLayout::new(self.space.outputs.clone());
                let mut regions = Vec::new();
                for spec in &self.region_specs {
                    let rect = spec
                        .resolve(&layout)
                        .map_err(|e| format!("{e}; the layout may have changed"))?;
                    // Regions outside the current selection are not offered.
                    if let Some(clipped) = rect.intersect(self.region) {
                        regions.push(Tile {
                            rect: clipped,
                            label: String::new(),
                        });
                    }
                }
                if regions.is_empty() {
                    return Err(
                        "none of the floating regions lies in the current selection".to_string()
                    );
                }
                let width = label_width(regions.len(), self.tile.symbols.len());
                for (index, region) in regions.iter_mut().enumerate() {
                    region.label = label_for(index, &self.tile.symbols, width);
                }
                self.steps.push(Step::Floating(FloatingStep {
                    entry_region: self.region,
                    regions,
                    prefix: String::new(),
                }));
                self.rebuild_scene();
                Ok(())
            }
            Mode::Click => Ok(()),
        }
    }

    /// Process one key press, given as an evdev scancode.
    pub fn on_key(&mut self, evdev: u32, kb: &KeyboardMapper) -> Outcome {
        if self.finished() {
            // The chain has already delivered its selection; further keys are ignored.
            return Outcome::None;
        }
        if self.pending_click {
            return match kb.special(evdev) {
                Some(SpecialKey::Cancel) => Outcome::Exit {
                    code: self.cancel_code,
                },
                Some(SpecialKey::Confirm) => {
                    self.pending_click = false;
                    Outcome::Warp {
                        point: self.space.click_point(self.region),
                        then: WarpThen::Click {
                            button: self.click_button,
                        },
                    }
                }
                Some(SpecialKey::Backspace) => self.back_from_pending(),
                _ => Outcome::None,
            };
        }
        if let Some(special) = kb.special(evdev) {
            return match special {
                SpecialKey::Cancel => Outcome::Exit {
                    code: self.cancel_code,
                },
                SpecialKey::Backspace => self.back(),
                SpecialKey::Confirm => self.confirm(),
                SpecialKey::Arrow(dir) => match self.steps.last() {
                    // Only split mode reads the arrows; elsewhere they do nothing.
                    Some(Step::Split(_)) => self.split_choose(dir),
                    _ => Outcome::None,
                },
            };
        }
        match self.steps.last() {
            Some(Step::Tile(_) | Step::Floating(_) | Step::Recursive(_)) => {
                // In tile, recursive and floating mode every printable key is a label
                // character, the click keys included.
                match kb.label_char(evdev) {
                    Some(c) => self.type_char(c),
                    None => Outcome::None,
                }
            }
            Some(Step::Bisect(_)) => match kb.bisect_quadrant(evdev) {
                Some(quadrant) => self.bisect_choose(quadrant),
                None => Outcome::None,
            },
            Some(Step::Split(_)) => Outcome::None,
            None => Outcome::None,
        }
    }

    /// The selectable regions matched by the current prefix, tiles or floating regions alike.
    fn matches(&self) -> Vec<&Tile> {
        match self.steps.last() {
            Some(Step::Tile(step)) => filter_by_prefix(&step.tiles, &step.prefix),
            Some(Step::Floating(step)) => filter_by_prefix(&step.regions, &step.prefix),
            Some(Step::Recursive(step)) => filter_by_prefix(&step.tiles, &step.prefix),
            _ => Vec::new(),
        }
    }

    fn type_char(&mut self, c: char) -> Outcome {
        // The current prefix and tile list; recursive mode is handled separately below.
        let (old_prefix, all): (String, &[Tile]) = match self.steps.last() {
            Some(Step::Tile(step)) => (step.prefix.clone(), &step.tiles),
            Some(Step::Floating(step)) => (step.prefix.clone(), &step.regions),
            Some(Step::Recursive(step)) => (step.prefix.clone(), &step.tiles),
            _ => return Outcome::None,
        };
        let prefix = format!("{old_prefix}{c}");
        let matched = filter_by_prefix(all, &prefix);
        let (count, first) = (matched.len(), matched.first().map(|t| t.rect));
        if count == 0 {
            // No selectable region carries this label: ignore the key.
            return Outcome::None;
        }
        if matches!(self.steps.last(), Some(Step::Recursive(_))) {
            // Recursive mode never advances on a key: a single match descends into the tile,
            // as deep as its cells stay readable. Enter accepts the tile reached.
            let symbols = self.tile.symbols.clone();
            let Step::Recursive(step) = self.steps.last_mut().expect("matched just above") else {
                return Outcome::None;
            };
            step.prefix = prefix;
            if count == 1 && step.can_descend(first.expect("one match")) {
                step.descend(first.expect("one match"), &symbols);
            }
            // `step`'s borrow ends here; the rebuild needs the whole session.
            self.rebuild_scene();
            return Outcome::Redraw;
        }
        match self.steps.last_mut() {
            Some(Step::Tile(step)) => step.prefix = prefix,
            Some(Step::Floating(step)) => step.prefix = prefix,
            _ => {}
        }
        match count {
            1 => self.advance(first.expect("one match has a rect")),
            _ => {
                self.rebuild_scene();
                Outcome::Redraw
            }
        }
    }

    /// Enter: select the only matching tile, or move the cursor to the matched group. In bisect
    /// the region is accepted where it stands and the chain moves on.
    fn confirm(&mut self) -> Outcome {
        match self.steps.last() {
            Some(Step::Tile(_) | Step::Floating(_)) => {
                let matched = self.matches();
                let Some(bbox) = bounding_box(&matched) else {
                    return Outcome::None;
                };
                match matched.len() {
                    1 => self.advance(bbox),
                    _ => Outcome::Warp {
                        point: self.space.click_point(bbox),
                        then: WarpThen::MoveOnly,
                    },
                }
            }
            Some(Step::Recursive(step)) => {
                // Enter accepts the tile the descent ended on: the single match of the current
                // level, or the tile an earlier descent selected.
                let matched = self.matches();
                let rect = match matched.len() {
                    1 => matched[0].rect,
                    _ if !step.history.is_empty()
                        || step.prefix.is_empty() && step.region != step.entry_region =>
                    {
                        step.region
                    }
                    _ => return Outcome::None,
                };
                let _ = step;
                self.advance(rect)
            }
            Some(Step::Bisect(step)) => {
                let region = step.region;
                self.advance(region)
            }
            Some(Step::Split(step)) => {
                let region = step.region;
                self.advance(region)
            }
            None => Outcome::None,
        }
    }

    /// Keep the quadrant the bisect key points at.
    fn bisect_choose(&mut self, quadrant: Quadrant) -> Outcome {
        let Some(Step::Bisect(step)) = self.steps.last_mut() else {
            return Outcome::None;
        };
        if !step.choose(quadrant) {
            return Outcome::None;
        }
        self.rebuild_scene();
        Outcome::Redraw
    }

    /// Keep the half of the region the arrow points at.
    fn split_choose(&mut self, dir: ArrowDir) -> Outcome {
        let Some(Step::Split(step)) = self.steps.last_mut() else {
            return Outcome::None;
        };
        if !step.choose(dir) {
            return Outcome::None;
        }
        self.rebuild_scene();
        Outcome::Redraw
    }

    /// Backspace: erase the last typed character or undo the last cut; below that, step back to
    /// the previous mode in the chain.
    /// Backspace while the click is armed: disarm and step back into the previous mode, the
    /// selection restored exactly where that mode left it.
    fn back_from_pending(&mut self) -> Outcome {
        let Some(step) = self.steps.last() else {
            return Outcome::None;
        };
        self.pending_click = false;
        self.mode_index -= 1;
        self.region = match step {
            Step::Tile(step) => {
                bounding_box(&filter_by_prefix(&step.tiles, &step.prefix)).unwrap_or(self.region)
            }
            Step::Floating(step) => {
                bounding_box(&filter_by_prefix(&step.regions, &step.prefix)).unwrap_or(self.region)
            }
            Step::Recursive(step) => {
                bounding_box(&filter_by_prefix(&step.tiles, &step.prefix)).unwrap_or(self.region)
            }
            Step::Bisect(step) => step.region,
            Step::Split(step) => step.region,
        };
        self.rebuild_scene();
        Outcome::Redraw
    }

    fn back(&mut self) -> Outcome {
        match self.steps.last_mut() {
            Some(Step::Tile(step)) if !step.prefix.is_empty() => {
                step.prefix.pop();
                self.rebuild_scene();
                return Outcome::Redraw;
            }
            Some(Step::Floating(step)) if !step.prefix.is_empty() => {
                step.prefix.pop();
                self.rebuild_scene();
                return Outcome::Redraw;
            }
            Some(Step::Recursive(step)) if !step.prefix.is_empty() => {
                step.prefix.pop();
                self.rebuild_scene();
                return Outcome::Redraw;
            }
            Some(Step::Recursive(step)) if !step.history.is_empty() => {
                // Undo one descent: the parent grid returns exactly as it was left.
                let (region, prefix, tiles) = step.history.pop().expect("checked above");
                step.region = region;
                step.prefix = prefix;
                step.tiles = tiles;
                self.rebuild_scene();
                return Outcome::Redraw;
            }
            Some(Step::Bisect(step)) if !step.history.is_empty() => {
                step.unchoose();
                self.rebuild_scene();
                return Outcome::Redraw;
            }
            Some(Step::Split(step)) if !step.history.is_empty() => {
                step.unchoose();
                self.rebuild_scene();
                return Outcome::Redraw;
            }
            _ => {}
        }
        if self.steps.len() <= 1 {
            return Outcome::None;
        }
        // Undo the previous mode's selection: its step, with what was typed there, comes back.
        // Every pushed step belongs to chain[steps.len() - 1], so restoring the index from the
        // remaining steps survives chains where several modes advanced before the undo.
        self.steps.pop();
        self.mode_index = self.steps.len() - 1;
        if let Some(step) = self.steps.last() {
            self.region = step.entry_region();
        }
        self.rebuild_scene();
        Outcome::Redraw
    }

    /// Accept `rect` as this mode's selection and move on to the next mode. At the end of the
    /// chain the cursor moves to the point the selection stands for and the session ends: a
    /// terminal tile or bisect reports by moving, a terminal click clicks instead.
    fn advance(&mut self, rect: Rect) -> Outcome {
        self.region = rect;
        self.mode_index += 1;
        if self.mode_index >= self.chain.len() {
            return Outcome::Warp {
                point: self.space.click_point(rect),
                then: WarpThen::MoveOnly,
            };
        }
        if let Err(e) = self.enter_mode() {
            eprintln!("hintpoint: {e}");
            return Outcome::Exit {
                code: crate::exit::CONFIG,
            };
        }
        self.mode_entered()
    }

    /// The click target the session is about to act on, for reporting.
    pub fn target(&self) -> Option<Target> {
        let point = self.space.click_point(self.region);
        let output = self.space.output_at(point.0, point.1)?;
        Some(Target {
            region: self.region,
            point,
            output: output.id,
        })
    }

    fn rebuild_scene(&mut self) {
        let mut scene = Scene {
            backdrop: self.tile.backdrop,
            prims: Vec::new(),
        };
        if self.pending_click {
            // A crosshair at the point a confirm key will click.
            let (px, py) = self.space.click_point(self.region);
            let arm = 14.0;
            scene.prims.push(Prim::Fill {
                rect: Rect::new(px - arm, py - 1.0, arm * 2.0, 2.0),
                color: self.bisect.marker,
            });
            scene.prims.push(Prim::Fill {
                rect: Rect::new(px - 1.0, py - arm, 2.0, arm * 2.0),
                color: self.bisect.marker,
            });
            self.scene = scene;
            return;
        }
        match self.steps.last() {
            Some(Step::Tile(step)) => {
                let matched = filter_by_prefix(&step.tiles, &step.prefix);
                // Fills and borders first, labels on top, so a label is never covered by a
                // neighbor's fill.
                for tile in &matched {
                    scene.prims.push(Prim::Fill {
                        rect: tile.rect,
                        color: self.tile.selectable_bg,
                    });
                    scene.prims.push(Prim::Stroke {
                        rect: tile.rect,
                        color: self.tile.selectable_border,
                        width: 1.0,
                    });
                }
                let color = if step.prefix.is_empty() {
                    self.tile.label
                } else {
                    self.tile.label_match
                };
                for tile in &matched {
                    let (cx, cy) = tile.rect.center();
                    scene.prims.push(Prim::Text {
                        text: tile.label.clone(),
                        center: (cx, cy),
                        px: self.tile.font_size.resolve(tile.rect.height),
                        color,
                    });
                }
            }
            Some(Step::Bisect(step)) => {
                // The current region, the quadrant lines of every division chosen so far, and
                // the next division's lines on top.
                scene.prims.push(Prim::Stroke {
                    rect: step.region,
                    color: self.bisect.border,
                    width: 1.0,
                });
                for &region in &step.history {
                    let (vertical, horizontal) = BisectStep::cut_lines(region);
                    scene.prims.push(Prim::Stroke {
                        rect: vertical,
                        color: self.bisect.cut,
                        width: 1.0,
                    });
                    scene.prims.push(Prim::Stroke {
                        rect: horizontal,
                        color: self.bisect.cut,
                        width: 1.0,
                    });
                }
                let (vertical, horizontal) = BisectStep::cut_lines(step.region);
                for line in [vertical, horizontal] {
                    scene.prims.push(Prim::Stroke {
                        rect: line,
                        color: self.bisect.marker,
                        width: 2.0,
                    });
                }
            }
            Some(Step::Split(step)) => {
                // Where the region started, and the rectangle the edges have carved out.
                scene.prims.push(Prim::Stroke {
                    rect: step.entry_region,
                    color: self.split.cut,
                    width: 1.0,
                });
                scene.prims.push(Prim::Stroke {
                    rect: step.region,
                    color: self.split.border,
                    width: 2.0,
                });
            }
            Some(Step::Recursive(step)) => {
                // Recursive levels draw exactly like tiles.
                let matched = filter_by_prefix(&step.tiles, &step.prefix);
                for tile in &matched {
                    scene.prims.push(Prim::Fill {
                        rect: tile.rect,
                        color: self.tile.selectable_bg,
                    });
                    scene.prims.push(Prim::Stroke {
                        rect: tile.rect,
                        color: self.tile.selectable_border,
                        width: 1.0,
                    });
                }
                let color = if step.prefix.is_empty() && step.history.is_empty() {
                    self.tile.label
                } else {
                    self.tile.label_match
                };
                for tile in &matched {
                    let (cx, cy) = tile.rect.center();
                    scene.prims.push(Prim::Text {
                        text: tile.label.clone(),
                        center: (cx, cy),
                        px: self.tile.font_size.resolve(tile.rect.height),
                        color,
                    });
                }
            }
            Some(Step::Floating(step)) => {
                // Regions draw like tiles: a fill and border each, labels on top.
                let matched = filter_by_prefix(&step.regions, &step.prefix);
                for region in &matched {
                    scene.prims.push(Prim::Fill {
                        rect: region.rect,
                        color: self.tile.selectable_bg,
                    });
                    scene.prims.push(Prim::Stroke {
                        rect: region.rect,
                        color: self.tile.selectable_border,
                        width: 1.0,
                    });
                }
                let color = if step.prefix.is_empty() {
                    self.tile.label
                } else {
                    self.tile.label_match
                };
                for region in &matched {
                    let (cx, cy) = region.rect.center();
                    scene.prims.push(Prim::Text {
                        text: region.label.clone(),
                        center: (cx, cy),
                        px: self.tile.font_size.resolve(region.rect.height),
                        color,
                    });
                }
            }
            None => {}
        }
        self.scene = scene;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::{evdev, qwerty_char_to_evdev, ClickAction};
    use crate::layout::{Output, OutputLayout};

    fn layout() -> OutputLayout {
        let output = |id: u32, name: &str, x: f64| Output {
            id: OutputId(id),
            name: name.to_string(),
            logical_rect: Rect::new(x, 0.0, 1920.0, 1080.0),
            physical_size: (1920, 1080),
            integer_scale: 1,
            preferred_scale_120: Some(120),
            transform_raw: 0,
        };
        OutputLayout::new(vec![
            output(1, "HDMI-A-1", 1920.0),
            output(2, "eDP-1", 3840.0),
        ])
    }

    fn kb() -> KeyboardMapper {
        KeyboardMapper::fallback(
            "asdfjkl;ghb",
            &[evdev::KEY_ENTER, evdev::KEY_SPACE, evdev::KEY_KPENTER],
        )
        .expect("system XKB data")
    }

    fn session(modes: &str, space: SelectionSpace) -> Session {
        session_regions(modes, space, &[])
    }

    /// The full alphabet gives 24 tiles on a 1080p output (6x4, labels `a`..`x`), split evenly
    /// across the outputs of the scope.
    fn session_regions(modes: &str, space: SelectionSpace, regions: &[RegionSpec]) -> Session {
        let cfg = Config::from_toml("", &[("general.modes", modes)]).unwrap();
        Session::new(&cfg, space, regions).unwrap()
    }

    fn key(kb: &KeyboardMapper, session: &mut Session, ch: char) -> Outcome {
        let code = qwerty_char_to_evdev(ch).unwrap();
        session.on_key(code, kb)
    }

    fn tiles_shown(session: &Session) -> usize {
        session
            .scene
            .prims
            .iter()
            .filter(|p| matches!(p, Prim::Text { .. }))
            .count()
    }

    fn strokes(session: &Session) -> usize {
        session
            .scene
            .prims
            .iter()
            .filter(|p| matches!(p, Prim::Stroke { .. }))
            .count()
    }

    #[test]
    fn tile_then_click_selects_across_both_outputs() {
        let mut s = session("tile,click", SelectionSpace::all(&layout()));
        let kb = kb();
        assert_eq!(s.start(), Outcome::Redraw);
        // 26 symbols over two 1080p outputs: 4x3 = 12 tiles per output, labels a..x.
        assert_eq!(tiles_shown(&s), 24);

        // Every label is one character and unique, so a key selects its tile at once.
        let outcome = key(&kb, &mut s, 'a');
        assert_eq!(
            outcome,
            Outcome::Warp {
                point: (2160.0, 180.0), // center of the top-left tile of HDMI-A-1
                then: WarpThen::Click { button: 0x110 }
            }
        );

        // The last tile of the layout sits on eDP-1.
        let mut s = session("tile,click", SelectionSpace::all(&layout()));
        let outcome = key(&kb, &mut s, 'x');
        assert_eq!(
            outcome,
            Outcome::Warp {
                point: (5520.0, 900.0), // bottom-right tile of eDP-1
                then: WarpThen::Click { button: 0x110 }
            }
        );
    }

    #[test]
    fn click_keys_are_label_characters_in_tile_mode() {
        // With 24 single-character tiles, g, h and b are labels as well: the label wins over
        // the click binding, and typing g moves to tile g.
        let mut s = session("tile,click", SelectionSpace::all(&layout()));
        let kb = kb();
        assert_eq!(kb.click_key(evdev::KEY_G), Some(ClickAction::Left));
        // Tile g: index 6 -> column 2, row 1 of HDMI-A-1.
        let outcome = key(&kb, &mut s, 'g');
        assert_eq!(
            outcome,
            Outcome::Warp {
                point: (3120.0, 540.0),
                then: WarpThen::Click { button: 0x110 }
            }
        );
    }

    #[test]
    fn backspace_steps_back_through_the_chain() {
        let mut s = session("tile,tile,click", SelectionSpace::all(&layout()));
        let kb = kb();
        s.start();
        assert_eq!(tiles_shown(&s), 24);
        // At the first mode with nothing typed: Backspace does nothing, Esc cancels.
        assert_eq!(s.on_key(evdev::KEY_BACKSPACE, &kb), Outcome::None);
        assert_eq!(s.on_key(evdev::KEY_ESC, &kb), Outcome::Exit { code: 0 });

        // Select a tile: the second grid covers exactly that tile (480x360 gets 6x4 = 24).
        assert_eq!(key(&kb, &mut s, 'a'), Outcome::Redraw);
        assert_eq!(s.region(), Rect::new(1920.0, 0.0, 480.0, 360.0));
        assert_eq!(tiles_shown(&s), 24);
        assert_eq!(
            key(&kb, &mut s, 'a'),
            Outcome::Warp {
                point: (1960.0, 45.0), // center of the top-left 80x90 cell of tile a
                then: WarpThen::Click { button: 0x110 },
            }
        );

        // Backspace in the second grid erases its prefix first.
        assert_eq!(s.on_key(evdev::KEY_BACKSPACE, &kb), Outcome::Redraw);
        assert_eq!(tiles_shown(&s), 24);
        assert_eq!(s.working_region(), Rect::new(1920.0, 0.0, 480.0, 360.0));
        // The next one steps back: the first grid returns exactly as it was left, prefix "a"
        // included.
        assert_eq!(s.on_key(evdev::KEY_BACKSPACE, &kb), Outcome::Redraw);
        assert_eq!(tiles_shown(&s), 1);
        // One more erases the prefix; then the selection can take another route.
        assert_eq!(s.on_key(evdev::KEY_BACKSPACE, &kb), Outcome::Redraw);
        assert_eq!(tiles_shown(&s), 24);
        assert_eq!(key(&kb, &mut s, 'c'), Outcome::Redraw);
        assert_eq!(s.region(), Rect::new(2880.0, 0.0, 480.0, 360.0), "tile c");
        assert_eq!(
            key(&kb, &mut s, 'a'),
            Outcome::Warp {
                point: (2920.0, 45.0),
                then: WarpThen::Click { button: 0x110 }
            }
        );
    }

    #[test]
    fn esc_cancels_with_the_configured_code_and_never_clicks() {
        let space = SelectionSpace::all(&layout());
        let cfg = Config::from_toml(
            "",
            &[
                ("general.modes", "click"),
                ("general.cancellation_status_code", "7"),
            ],
        )
        .unwrap();
        let mut s = Session::new(&cfg, space, &[]).unwrap();
        // A chain that starts with click targets the center of the scope right away.
        assert!(matches!(
            s.start(),
            Outcome::Warp {
                then: WarpThen::Click { .. },
                ..
            }
        ));

        let mut s = session("tile,click", SelectionSpace::all(&layout()));
        let kb = kb();
        s.start();
        assert_eq!(s.on_key(evdev::KEY_ESC, &kb), Outcome::Exit { code: 0 });
    }

    #[test]
    fn scoped_session_uses_one_output_and_reports_its_target() {
        let layout = layout();
        let mut s = session(
            "click",
            SelectionSpace::single(&layout, OutputId(2)).unwrap(),
        );
        assert_eq!(
            s.start(),
            Outcome::Warp {
                point: (4800.0, 540.0),
                then: WarpThen::Click { button: 0x110 }
            }
        );
        let target = s.target().unwrap();
        assert_eq!(target.output, OutputId(2));
        assert_eq!(target.region, Rect::new(3840.0, 0.0, 1920.0, 1080.0));
        assert_eq!(
            s.dimmed_scene.prims.len(),
            0,
            "outputs outside the scope are only dimmed"
        );
    }

    #[test]
    fn enter_selects_a_single_match_or_moves_to_the_group() {
        // A terminal tile mode moves the cursor into the selected tile on Enter.
        let mut s = session("tile", SelectionSpace::all(&layout()));
        let kb = kb();
        s.start();
        assert_eq!(
            key(&kb, &mut s, 'a'),
            Outcome::Warp {
                point: (2160.0, 180.0),
                then: WarpThen::MoveOnly
            },
            "a single match moves at once; the session is finished and ignores further keys"
        );
        assert_eq!(key(&kb, &mut s, ';'), Outcome::None);
        // The right mouse button is used when configured.
        let cfg = Config::from_toml(
            "",
            &[("general.modes", "click"), ("mode_click.button", "right")],
        )
        .unwrap();
        let layout = layout();
        let mut s = Session::new(
            &cfg,
            SelectionSpace::single(&layout, OutputId(1)).unwrap(),
            &[],
        )
        .unwrap();
        assert_eq!(
            s.start(),
            Outcome::Warp {
                point: (2880.0, 540.0),
                then: WarpThen::Click { button: 0x111 }
            }
        );
    }

    #[test]
    fn every_specified_mode_is_implemented_and_unknown_ones_are_rejected() {
        for modes in [
            "tile",
            "bisect",
            "split",
            "floating",
            "click",
            "tile,floating,click",
        ] {
            let cfg = Config::from_toml("", &[("general.modes", modes)]);
            assert!(cfg.is_ok(), "{modes}: {:?}", cfg.err());
        }
        let cfg = Config::from_toml("", &[("general.modes", "tile,nope")]);
        assert!(cfg.is_err(), "an unknown mode is a configuration error");
    }

    #[test]
    fn recursive_descends_until_the_cells_get_too_small() {
        // Scope: eDP-1 at (3840, 0), 1920x1080. Every level grids into about 26 cells.
        let mut s = session(
            "recursive,click",
            SelectionSpace::single(&layout(), OutputId(2)).unwrap(),
        );
        let kb = kb();
        assert_eq!(s.start(), Outcome::Redraw);
        assert_eq!(tiles_shown(&s), 24);

        // 'a' descends into tile a (320x270): the sub-grid offers 5x5 = 25 cells of 64x54.
        assert_eq!(key(&kb, &mut s, 'a'), Outcome::Redraw);
        assert_eq!(s.working_region(), Rect::new(3840.0, 0.0, 320.0, 270.0));
        assert_eq!(tiles_shown(&s), 25);
        // The second 'a' descends again (cells 12.8x10.8).
        assert_eq!(key(&kb, &mut s, 'a'), Outcome::Redraw);
        assert_eq!(s.working_region(), Rect::new(3840.0, 0.0, 64.0, 54.0));
        assert_eq!(tiles_shown(&s), 25);
        // The third 'a' matches one cell of about 12.8x10.8 (nested float rounding shows in
        // the low digits).
        assert_eq!(key(&kb, &mut s, 'a'), Outcome::Redraw);
        let cell = s.working_region();
        assert!(
            (cell.width - 12.8).abs() < 1e-9 && (cell.height - 10.8).abs() < 1e-9,
            "{cell:?}"
        );
        // Descending once more would make cells smaller than 8 px: the prefix no longer
        // matches, because the level never subdivided.
        assert_eq!(key(&kb, &mut s, 'a'), Outcome::None);

        // Enter accepts the tile the descent ended on; click takes its center.
        assert_eq!(
            s.on_key(evdev::KEY_ENTER, &kb),
            Outcome::Warp {
                point: (3846.4, 5.4),
                then: WarpThen::Click { button: 0x110 }
            }
        );
    }

    #[test]
    fn recursive_backspace_climbs_back_one_level_at_a_time() {
        let mut s = session(
            "recursive",
            SelectionSpace::single(&layout(), OutputId(2)).unwrap(),
        );
        let kb = kb();
        s.start();
        assert_eq!(key(&kb, &mut s, 'a'), Outcome::Redraw);
        assert_eq!(key(&kb, &mut s, 'a'), Outcome::Redraw);
        assert_eq!(s.working_region(), Rect::new(3840.0, 0.0, 64.0, 54.0));

        // Two 'a' presses descended twice: the deepest level has no prefix. Backspace undoes
        // the descent itself: level two returns exactly as it was left, `a` typed — the view
        // narrows to the matched cell.
        assert_eq!(s.on_key(evdev::KEY_BACKSPACE, &kb), Outcome::Redraw);
        assert_eq!(s.working_region(), Rect::new(3840.0, 0.0, 64.0, 54.0));
        assert_eq!(tiles_shown(&s), 1);
        // The next Backspace erases the prefix, showing all of level two again.
        assert_eq!(s.on_key(evdev::KEY_BACKSPACE, &kb), Outcome::Redraw);
        assert_eq!(tiles_shown(&s), 25);
        assert_eq!(s.working_region(), Rect::new(3840.0, 0.0, 320.0, 270.0));
        // The third undoes the first descent: the top grid, `a` typed.
        assert_eq!(s.on_key(evdev::KEY_BACKSPACE, &kb), Outcome::Redraw);
        assert_eq!(s.working_region(), Rect::new(3840.0, 0.0, 320.0, 270.0));
        assert_eq!(tiles_shown(&s), 1);
        // The last erases it; at the top level with nothing typed, a chain of one has nothing
        // left to undo.
        assert_eq!(s.on_key(evdev::KEY_BACKSPACE, &kb), Outcome::Redraw);
        assert_eq!(tiles_shown(&s), 24);
        assert_eq!(s.on_key(evdev::KEY_BACKSPACE, &kb), Outcome::None);
    }

    #[test]
    fn bisect_divides_into_quadrants() {
        // Scope: eDP-1 at (3840, 0), 1920x1080.
        let mut s = session(
            "bisect,click",
            SelectionSpace::single(&layout(), OutputId(2)).unwrap(),
        );
        let kb = kb();
        assert_eq!(s.start(), Outcome::Redraw);
        assert_eq!(s.working_region(), Rect::new(3840.0, 0.0, 1920.0, 1080.0));
        // Border + the two division lines about to be confirmed.
        assert_eq!(strokes(&s), 3);

        // `a` keeps the top-left quadrant; `f` the bottom-right of that.
        assert_eq!(key(&kb, &mut s, 'a'), Outcome::Redraw);
        assert_eq!(s.working_region(), Rect::new(3840.0, 0.0, 960.0, 540.0));
        assert_eq!(key(&kb, &mut s, 'f'), Outcome::Redraw);
        assert_eq!(s.working_region(), Rect::new(4320.0, 270.0, 480.0, 270.0));
        // Border + two lines per past division + the two current lines.
        assert_eq!(strokes(&s), 7);

        // Enter accepts the region; the click mode clicks its center.
        assert_eq!(
            s.on_key(evdev::KEY_ENTER, &kb),
            Outcome::Warp {
                point: (4560.0, 405.0),
                then: WarpThen::Click { button: 0x110 }
            }
        );
    }

    #[test]
    fn bisect_backspace_undoes_quadrants_then_the_chain() {
        let mut s = session(
            "bisect,click",
            SelectionSpace::single(&layout(), OutputId(2)).unwrap(),
        );
        let kb = kb();
        s.start();
        assert_eq!(key(&kb, &mut s, 'a'), Outcome::Redraw);
        assert_eq!(key(&kb, &mut s, 's'), Outcome::Redraw);
        assert_eq!(
            s.working_region(),
            Rect::new(4320.0, 0.0, 480.0, 270.0),
            "TR of the TL quadrant"
        );

        // Backspace undoes one quadrant at a time, deepest first.
        assert_eq!(s.on_key(evdev::KEY_BACKSPACE, &kb), Outcome::Redraw);
        assert_eq!(s.working_region(), Rect::new(3840.0, 0.0, 960.0, 540.0));
        assert_eq!(s.on_key(evdev::KEY_BACKSPACE, &kb), Outcome::Redraw);
        assert_eq!(s.working_region(), Rect::new(3840.0, 0.0, 1920.0, 1080.0));
        // At the step's first division there is nothing to undo inside the mode, and nothing
        // before it in the chain.
        assert_eq!(s.on_key(evdev::KEY_BACKSPACE, &kb), Outcome::None);

        // Dividing stops below 2 px along either dimension: 1920x1080 divides ten times
        // (1920 -> 1.875), and the eleventh is refused.
        let mut tiny = session(
            "bisect",
            SelectionSpace::single(&layout(), OutputId(2)).unwrap(),
        );
        tiny.start();
        let mut refused = false;
        for _ in 0..20 {
            if key(&kb, &mut tiny, 'a') == Outcome::None {
                refused = true;
                break;
            }
        }
        assert!(refused, "the division must refuse at some depth");
        let stopped = tiny.working_region();
        assert!(stopped.width < 4.0 && stopped.height < 4.0, "{stopped:?}");
    }

    #[test]
    fn terminal_bisect_moves_the_cursor_to_the_quadrant() {
        let mut s = session(
            "bisect",
            SelectionSpace::single(&layout(), OutputId(2)).unwrap(),
        );
        let kb = kb();
        s.start();
        // `a` keeps the top-left quadrant of eDP-1: (3840, 0) 960x540.
        assert_eq!(key(&kb, &mut s, 'a'), Outcome::Redraw);
        assert_eq!(s.working_region(), Rect::new(3840.0, 0.0, 960.0, 540.0));
        assert_eq!(
            s.on_key(evdev::KEY_ENTER, &kb),
            Outcome::Warp {
                point: (4320.0, 270.0),
                then: WarpThen::MoveOnly
            },
            "the center of the kept quadrant"
        );
        // The same selection reported as a target.
        let target = s.target().unwrap();
        assert_eq!((target.point.0, target.point.1), (4320.0, 270.0));
    }

    #[test]
    fn bisect_quadrants_follow_the_physical_home_row() {
        let kb = kb();
        // The first four keys pick the quadrants in reading order, whatever the character on
        // the keycap is.
        let want = [
            ('a', Quadrant::TopLeft),
            ('s', Quadrant::TopRight),
            ('d', Quadrant::BottomLeft),
            ('f', Quadrant::BottomRight),
        ];
        for (ch, quadrant) in want {
            assert_eq!(
                kb.bisect_quadrant(qwerty_char_to_evdev(ch).unwrap()),
                Some(quadrant),
                "{ch}"
            );
        }
        // The next four keys and everything else are not quadrant keys.
        for ch in "jkl;".chars() {
            assert_eq!(
                kb.bisect_quadrant(qwerty_char_to_evdev(ch).unwrap()),
                None,
                "{ch}"
            );
        }
        assert_eq!(
            kb.bisect_quadrant(qwerty_char_to_evdev('g').unwrap()),
            None,
            "click keys stay click keys"
        );
        assert_eq!(kb.bisect_quadrant(evdev::KEY_ESC), None);
    }

    #[test]
    fn split_moves_the_edges_in_the_arrow_directions() {
        // Scope: eDP-1 at (3840, 0), 1920x1080.
        let mut s = session(
            "split,click",
            SelectionSpace::single(&layout(), OutputId(2)).unwrap(),
        );
        let kb = kb();
        assert_eq!(s.start(), Outcome::Redraw);
        assert_eq!(strokes(&s), 2, "the region's start and its current border");

        // Each press moves the opposite edge inward by an eighth: Left keeps the left part.
        assert_eq!(s.on_key(evdev::KEY_LEFT, &kb), Outcome::Redraw);
        assert_eq!(s.working_region(), Rect::new(3840.0, 0.0, 1680.0, 1080.0));
        assert_eq!(s.on_key(evdev::KEY_DOWN, &kb), Outcome::Redraw);
        assert_eq!(s.working_region(), Rect::new(3840.0, 135.0, 1680.0, 945.0));

        // Arrows mean nothing in the other modes.
        let mut tile = session("tile,click", SelectionSpace::all(&layout()));
        tile.start();
        assert_eq!(tile.on_key(evdev::KEY_LEFT, &kb), Outcome::None);
        let mut bisect = session("bisect,click", SelectionSpace::all(&layout()));
        bisect.start();
        assert_eq!(bisect.on_key(evdev::KEY_LEFT, &kb), Outcome::None);

        // Enter accepts; click takes the center.
        assert_eq!(
            s.on_key(evdev::KEY_ENTER, &kb),
            Outcome::Warp {
                point: (4680.0, 607.5),
                then: WarpThen::Click { button: 0x110 }
            }
        );
    }

    #[test]
    fn split_backspace_undoes_edge_moves_and_the_edges_never_cross() {
        let mut s = session(
            "split",
            SelectionSpace::single(&layout(), OutputId(2)).unwrap(),
        );
        let kb = kb();
        s.start();
        assert_eq!(s.on_key(evdev::KEY_RIGHT, &kb), Outcome::Redraw);
        assert_eq!(s.on_key(evdev::KEY_UP, &kb), Outcome::Redraw);
        assert_eq!(
            s.working_region(),
            Rect::new(4080.0, 0.0, 1680.0, 945.0),
            "Up keeps the top"
        );
        assert_eq!(s.on_key(evdev::KEY_BACKSPACE, &kb), Outcome::Redraw);
        assert_eq!(s.working_region(), Rect::new(4080.0, 0.0, 1680.0, 1080.0));
        assert_eq!(s.on_key(evdev::KEY_BACKSPACE, &kb), Outcome::Redraw);
        assert_eq!(s.working_region(), Rect::new(3840.0, 0.0, 1920.0, 1080.0));
        assert_eq!(s.on_key(evdev::KEY_BACKSPACE, &kb), Outcome::None);

        // The edges never cross: pressing Right until the region is one pixel wide is refused.
        for _ in 0..300 {
            let outcome = s.on_key(evdev::KEY_RIGHT, &kb);
            assert!(
                matches!(outcome, Outcome::Redraw | Outcome::None),
                "{outcome:?}"
            );
            if outcome == Outcome::None {
                break;
            }
        }
        let narrow = s.working_region();
        assert!(narrow.width <= 2.0, "{narrow:?}");
        // The other dimension keeps moving.
        assert_eq!(s.on_key(evdev::KEY_DOWN, &kb), Outcome::Redraw);

        // Terminal split: Enter moves the cursor to the center of what remains.
        assert!(matches!(
            s.on_key(evdev::KEY_ENTER, &kb),
            Outcome::Warp {
                then: WarpThen::MoveOnly,
                ..
            }
        ));
    }

    #[test]
    fn drag_presses_then_releases_across_two_passes() {
        let kb = kb();
        let space = SelectionSpace::all(&layout());
        let mut s = session("tile,click", space).drag(true).unwrap();
        assert_eq!(s.start(), Outcome::Redraw);

        // First pass: tile a ends in a press, not a click.
        assert_eq!(
            key(&kb, &mut s, 'a'),
            Outcome::Warp {
                point: (2160.0, 180.0),
                then: WarpThen::Press { button: 0x110 }
            }
        );
        // The chain has started over: the full grid is up again.
        assert_eq!(tiles_shown(&s), 24);
        assert_eq!(s.working_region(), Rect::new(1920.0, 0.0, 3840.0, 1080.0));

        // Second pass: tile x ends in the release, at the new tile's center.
        assert_eq!(
            key(&kb, &mut s, 'x'),
            Outcome::Warp {
                point: (5520.0, 900.0),
                then: WarpThen::Release { button: 0x110 }
            }
        );
    }

    #[test]
    fn drag_needs_a_click_mode_in_the_chain() {
        let layout = layout();
        let space = || SelectionSpace::all(&layout);
        assert!(session("tile", space()).drag(true).is_err());
        assert!(session("tile,click", space()).drag(true).is_ok());
        // Without drag the chain is untouched.
        assert!(session("tile", space()).drag(false).is_ok());
    }

    #[test]
    fn floating_regions_are_selected_by_label() {
        let kb = kb();
        let layout = layout();
        let space = || SelectionSpace::single(&layout, OutputId(2)).unwrap();
        let specs =
            crate::region::parse_regions("@eDP-1:600x400+100+200\n@eDP-1:200x200+1500+700\n")
                .unwrap();
        let mut s = session_regions("floating,click", space(), &specs);
        assert_eq!(s.start(), Outcome::Redraw);
        // Both regions lie on eDP-1 and carry one-character labels.
        assert_eq!(tiles_shown(&s), 2);

        // 'a' selects the first: it advances at once, and click takes its center.
        assert_eq!(
            key(&kb, &mut s, 'a'),
            Outcome::Warp {
                point: (4240.0, 400.0),
                then: WarpThen::Click { button: 0x110 }
            }
        );
        assert_eq!(s.region(), Rect::new(3940.0, 200.0, 600.0, 400.0));
        // The session is finished: further keys do nothing.
        assert_eq!(key(&kb, &mut s, 'a'), Outcome::None);

        // 'b' selects the second, declared output-local.
        let mut s2 = session_regions(
            "floating",
            space(),
            &crate::region::parse_regions("@eDP-1:600x400+100+200\n@eDP-1:200x200+1500+700\n")
                .unwrap(),
        );
        s2.start();
        assert_eq!(
            key(&kb, &mut s2, 'b'),
            Outcome::Warp {
                point: (5440.0, 800.0),
                then: WarpThen::MoveOnly
            },
            "terminal floating moves to the region center"
        );

        // Backspace erases a prefix; below that it steps back through the chain.
        let mut s3 = session_regions(
            "tile,floating",
            SelectionSpace::all(&layout),
            &crate::region::parse_regions("@HDMI-A-1:600x400+100+200\n").unwrap(),
        );
        s3.start();
        // Tile a is selected at once and floating starts over it; the region is clipped to it.
        assert_eq!(key(&kb, &mut s3, 'a'), Outcome::Redraw);
        // The region starts at HDMI-A-1 local (100, 200); the tile covers local (0..480,
        // 0..360), so the clipped part is local (100,200)-(480,360).
        assert_eq!(s3.working_region(), Rect::new(2020.0, 200.0, 380.0, 160.0));
        assert_eq!(
            tiles_shown(&s3),
            1,
            "the clipped part of the region is selectable"
        );
        assert_eq!(s3.on_key(evdev::KEY_BACKSPACE, &kb), Outcome::Redraw);
        assert_eq!(
            tiles_shown(&s3),
            1,
            "back in the tile grid, 'a' still typed"
        );
    }

    #[test]
    fn floating_without_regions_or_with_out_of_scope_regions_is_an_error() {
        let layout = layout();
        // No regions at all: building the session is the configuration error.
        let err = Session::new(
            &Config::from_toml("", &[("general.modes", "floating,click")]).unwrap(),
            SelectionSpace::single(&layout, OutputId(2)).unwrap(),
            &[],
        )
        .err()
        .expect("floating without regions is a configuration error");
        assert!(err.contains("floating mode has no regions"), "{err}");
        // A region on HDMI-A-1 only: nothing selectable inside the eDP-1 scope.
        let err = Session::new(
            &Config::from_toml("", &[("general.modes", "floating,click")]).unwrap(),
            SelectionSpace::single(&layout, OutputId(2)).unwrap(),
            &crate::region::parse_regions("600x400+100+200\n").unwrap(),
        )
        .err()
        .expect("out-of-scope regions are a configuration error");
        assert!(err.contains("none of the floating regions"), "{err}");
    }

    #[test]
    fn bisect_over_a_tile_narrows_that_tile() {
        let mut s = session("tile,bisect,click", SelectionSpace::all(&layout()));
        let kb = kb();
        s.start();
        // Tile a = the top-left 480x360 of HDMI-A-1; a single match advances at once.
        assert_eq!(key(&kb, &mut s, 'a'), Outcome::Redraw);
        assert_eq!(s.region(), Rect::new(1920.0, 0.0, 480.0, 360.0));
        // Bisect starts over the tile: `a` keeps its top-left quadrant.
        assert_eq!(key(&kb, &mut s, 'a'), Outcome::Redraw);
        assert_eq!(s.working_region(), Rect::new(1920.0, 0.0, 240.0, 180.0));
        // Enter clicks the center of the chosen quadrant.
        assert_eq!(
            s.on_key(evdev::KEY_ENTER, &kb),
            Outcome::Warp {
                point: (2040.0, 90.0),
                then: WarpThen::Click { button: 0x110 }
            }
        );

        // Backspace steps back through the chain: the bisect step first, then its own undo.
        assert_eq!(s.on_key(evdev::KEY_BACKSPACE, &kb), Outcome::Redraw);
        assert_eq!(
            s.working_region(),
            Rect::new(1920.0, 0.0, 480.0, 360.0),
            "back in bisect, quadrant undone"
        );
        assert_eq!(s.on_key(evdev::KEY_BACKSPACE, &kb), Outcome::Redraw);
        assert_eq!(tiles_shown(&s), 1, "back in the tile grid, 'a' still typed");
    }

    fn pending_session() -> Session {
        // tile,click with the keyboard-only confirmation: a single tile match arms the
        // crosshair instead of clicking.
        let cfg = Config::from_toml(
            "",
            &[
                ("general.modes", "tile,click"),
                ("general.confirm_before_click", "true"),
            ],
        )
        .unwrap();
        let mut s = Session::new(&cfg, SelectionSpace::all(&layout()), &[]).unwrap();
        s.start();
        s
    }

    #[test]
    fn confirm_before_click_arms_a_crosshair_instead_of_clicking() {
        let mut s = pending_session();
        let kb = kb();
        // A single match advances into the click mode, which now waits.
        assert_eq!(key(&kb, &mut s, 'a'), Outcome::Redraw);
        assert_eq!(s.region(), Rect::new(1920.0, 0.0, 480.0, 360.0));
        assert!(s.pending_click);
        // The crosshair scene: two fills, no labels.
        assert_eq!(tiles_shown(&s), 0);
        assert_eq!(
            s.scene
                .prims
                .iter()
                .filter(|p| matches!(p, Prim::Fill { .. }))
                .count(),
            2
        );
        // Letters are ignored while the click is armed.
        assert_eq!(key(&kb, &mut s, 'z'), Outcome::None);
        assert!(s.pending_click);
    }

    #[test]
    fn enter_clicks_where_the_crosshair_stands() {
        let mut s = pending_session();
        let kb = kb();
        key(&kb, &mut s, 'a');
        assert_eq!(
            s.on_key(evdev::KEY_ENTER, &kb),
            Outcome::Warp {
                point: (2160.0, 180.0), // center of tile a
                then: WarpThen::Click { button: 0x110 },
            }
        );
    }

    #[test]
    fn esc_while_the_click_is_armed_cancels_without_clicking() {
        let mut s = pending_session();
        let kb = kb();
        key(&kb, &mut s, 'a');
        assert_eq!(s.on_key(evdev::KEY_ESC, &kb), Outcome::Exit { code: 0 });
    }

    #[test]
    fn backspace_from_the_armed_click_returns_to_the_tiles() {
        let mut s = pending_session();
        let kb = kb();
        key(&kb, &mut s, 'a');
        assert_eq!(s.on_key(evdev::KEY_BACKSPACE, &kb), Outcome::Redraw);
        assert!(!s.pending_click);
        // The first grid is back exactly as it was left, prefix "a" included, the selection
        // still tile a.
        assert_eq!(tiles_shown(&s), 1);
        assert_eq!(s.region(), Rect::new(1920.0, 0.0, 480.0, 360.0));
        // The prefix erases, then another route arms the click again, at the new tile.
        assert_eq!(s.on_key(evdev::KEY_BACKSPACE, &kb), Outcome::Redraw);
        assert_eq!(tiles_shown(&s), 24);
        assert_eq!(key(&kb, &mut s, 'c'), Outcome::Redraw);
        assert!(s.pending_click);
        assert_eq!(
            s.on_key(evdev::KEY_ENTER, &kb),
            Outcome::Warp {
                point: (3120.0, 180.0),
                then: WarpThen::Click { button: 0x110 },
            }
        );
    }
}
