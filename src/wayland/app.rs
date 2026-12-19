//! The interactive session on Wayland (PLAN.md §3, M1): an overlay on every output, keyboard
//! and pointer routing, cursor warps that are verified before anything is clicked, and a
//! shutdown that never leaves a mouse button pressed.
//!
//! Frames are never committed inside Wayland event handlers. Every event-loop iteration
//! dispatches pending events first (including `wl_buffer.release`) and only then commits the
//! frames of dirty overlays and advances the session.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use calloop::EventLoop;
use calloop_wayland_source::WaylandSource;
use wayland_client::backend::ObjectId;
use wayland_client::protocol::{
    wl_buffer, wl_callback, wl_compositor, wl_keyboard, wl_output, wl_pointer, wl_registry,
    wl_region,
    wl_seat, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, WEnum};
use wayland_protocols::wp::fractional_scale::v1::client::{
    wp_fractional_scale_manager_v1, wp_fractional_scale_v1,
};
use wayland_protocols::wp::viewporter::client::{wp_viewport, wp_viewporter};
use wayland_protocols::xdg::xdg_output::zv1::client::{zxdg_output_manager_v1, zxdg_output_v1};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1, zwlr_virtual_pointer_v1,
};

use crate::config::{Config, StartScope};
use crate::exit;
use crate::input::{special_key, KeyboardMapper, SpecialKey};
use crate::layout::{LayoutBuilder, OutputId, OutputLayout, OutputMap, OutputState};
use crate::modes::{Outcome, Session, Target, WarpThen};
use crate::pointer::WarpStrategy;
use crate::region::{Rect, RegionSpec, SelectionSpace};
use crate::render::{draw_scene, FrameScratch, Scene, TextRenderer};
use crate::wayland::pointer::{VirtualPointerController, WarpVerification};
use crate::wayland::shm::ShmDoubleBuffer;
use crate::wayland::WaylandError;

/// How long to wait for the cursor position after a warp before trying another strategy.
const WARP_READBACK_TIMEOUT: Duration = Duration::from_millis(150);
/// How long to wait for the pointer position that decides a `cursor` start scope.
const SCOPE_TIMEOUT: Duration = Duration::from_millis(250);
/// `--click` waits longer than a scope resolution: the cursor position is worth the wait.
const CLICK_SCOPE_TIMEOUT: Duration = Duration::from_millis(600);
/// How long the first frame of every overlay may take.
const START_TIMEOUT: Duration = Duration::from_secs(2);
/// How long a drag press may take to reach the surface beneath before the overlays are
/// rebuilt regardless. In practice the compositor acts within milliseconds.
const REMAP_MAX_WAIT: Duration = Duration::from_millis(300);
/// A small pause after the press is confirmed, so the compositor also settles before the
/// layer surfaces are destroyed.
const REMAP_GRACE: Duration = Duration::from_millis(250);
/// How long to wait for the compositor to process the last requests before exiting anyway.
const FINISH_TIMEOUT: Duration = Duration::from_millis(500);

/// Timestamped debug logging, enabled by `-v` or `general.debug`.
macro_rules! debug_log {
    ($app:expr, $($arg:tt)*) => {
        if $app.debug {
            eprintln!(
                "[{:>6} ms] {}",
                $app.start.elapsed().as_millis(),
                format_args!($($arg)*)
            );
        }
    };
}

/// Detect regions on every output in `space` and return them as global rects, ready for the
/// floating mode. Blocks for up to about a second per output (screencopy + detection), so it
/// runs before the overlays go up.
fn detect_space_regions(
    conn: &Connection,
    wl_outputs: &HashMap<OutputId, wl_output::WlOutput>,
    space: &SelectionSpace,
) -> Result<Vec<Rect>, String> {
    // Where the compositor talks Hyprland dialect (Hyprland itself, rhine), the window list
    // is the ground truth: real rects, no pixel archaeology.
    if let Ok(windows) = crate::ipc::hyprland_client_windows() {
        let windows = crate::ipc::windows_in_scope(windows, space);
        if !windows.is_empty() {
            return Ok(windows.into_iter().map(|w| w.rect).collect());
        }
    }
    let mut regions = Vec::new();
    for output in &space.outputs {
        let Some(proxy) = wl_outputs.get(&output.id) else {
            continue;
        };
        let frame = crate::capture::capture_output(conn, proxy, Duration::from_millis(1000))?;
        // One detection cell per ~8 buffer pixels keeps the pass well inside the budget.
        let cell = (frame.width / 480).max(4);
        regions.extend(crate::detect::detect_regions(
            &frame.pixels,
            frame.width,
            frame.height,
            frame.stride,
            output,
            cell,
        ));
    }
    Ok(regions)
}

/// Everything a session needs besides defaults.
pub struct SessionOptions {
    pub cfg: Config,
    pub scope: StartScope,
    /// Select and report the target without moving the pointer or clicking.
    pub print_only: bool,
    /// `--click`: press and release at the cursor's current position, no selection.
    pub click: bool,
    /// Drag: the click mode presses on the first pass and releases on the second.
    pub drag: bool,
    /// Floating regions, from piped stdin. Empty means the configuration's `[[regions]]` —
    /// or, with `detect`, the screen itself.
    pub region_specs: Vec<RegionSpec>,
    /// Detect regions on screen (spec §5) and feed them to floating mode.
    pub detect: bool,
}

/// Error produced while redrawing one overlay.
enum RenderError {
    /// Both buffers are still owned by the compositor; retry after the next dispatch.
    BuffersBusy,
    Other(String),
}

/// The layer surface of one output with its double buffers.
struct Overlay {
    wl_surface: wl_surface::WlSurface,
    layer_surface: zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
    viewport: Option<wp_viewport::WpViewport>,
    frac_scale: Option<wp_fractional_scale_v1::WpFractionalScaleV1>,
    shm: ShmDoubleBuffer,
    scratch: FrameScratch,
    /// Logical size configured by the compositor.
    logical: (u32, u32),
    configured_once: bool,
    /// Preferred scale (numerator over 120) from `wp_fractional_scale_v1`.
    preferred_scale_120: Option<u32>,
    /// Integer preferred scale from `wl_surface.preferred_buffer_scale`, for compositors
    /// without the fractional-scale protocol.
    preferred_buffer_scale: Option<i32>,
    /// Frames committed. The overlay is mapped once this is at least one.
    frames: u32,
}

impl Overlay {
    fn effective_scale_120(&self, integer_scale: i32) -> u32 {
        effective_scale_120(
            self.preferred_scale_120,
            self.preferred_buffer_scale,
            integer_scale,
        )
    }

    fn buffer_size(&self, scale_120: u32) -> (u32, u32) {
        buffer_size(self.logical, scale_120)
    }
}

/// The scale to render at: the fractional scale when the compositor sends one, else the
/// integer scale it prefers, else the output's `wl_output.scale`. Numerator over 120.
fn effective_scale_120(
    preferred_scale_120: Option<u32>,
    preferred_buffer_scale: Option<i32>,
    integer_scale: i32,
) -> u32 {
    if let Some(scale) = preferred_scale_120.filter(|&s| s > 0) {
        return scale;
    }
    preferred_buffer_scale.unwrap_or(integer_scale).max(1) as u32 * 120
}

/// Buffer size for a fractional scale: `round_half_away(logical × scale / 120)` in exact
/// integer arithmetic. With the viewporter this is pixel-exact at any scale (invariant I3).
fn buffer_size(logical: (u32, u32), scale_120: u32) -> (u32, u32) {
    let scale = u64::from(scale_120.max(1));
    let width = (u64::from(logical.0.max(1)) * scale + 60) / 120;
    let height = (u64::from(logical.1.max(1)) * scale + 60) / 120;
    (width.max(1) as u32, height.max(1) as u32)
}

/// Latest cursor position reported through our overlays.
#[derive(Debug, Clone, Copy)]
struct CursorReading {
    output: OutputId,
    /// Global logical coordinates.
    gl: (f64, f64),
    seq: u64,
}

enum Phase {
    /// Overlays are being mapped. Input is ignored until every overlay has committed a frame.
    Starting {
        deadline: Instant,
    },
    /// The overlays of a drag's second pass are being mapped from scratch; the button is held.
    Remapping {
        deadline: Instant,
    },
    /// First frames are up; waiting for the pointer position that decides the start scope.
    ResolvingScope {
        deadline: Instant,
    },
    Running,
    Warp(WarpState),
    /// The compositor is given time to process the last requests; then the process exits.
    Finishing {
        deadline: Instant,
    },
    Done,
}

struct WarpState {
    point: (f64, f64),
    then: WarpThen,
    /// Strategies not tried yet.
    attempts: Vec<WarpStrategy>,
    attempt: Attempt,
    failures: Vec<String>,
    /// The strategy that moved the cursor to the target, once one did.
    confirmed: Option<WarpStrategy>,
    /// True when the compositor cannot echo the cursor position to hintpoint: while a button
    /// is held, motion goes to the pressed surface and the overlays see nothing. The warp is
    /// then accepted without readback rather than aborting with the button held.
    unverifiable: bool,
}

#[derive(Clone, Copy)]
enum Attempt {
    /// Send the next strategy, or give up when none is left.
    Send,
    /// A warp was sent; waiting for the cursor position to confirm it.
    Waiting {
        strategy: WarpStrategy,
        seq_before: u64,
        sent_at: Instant,
    },
}

/// Decision of one warp step. The step borrows single fields only, so the caller can act on
/// the decision with the whole app available.
enum WarpTick {
    Pending,
    Arrived,
    Failed(String),
}

/// What the restart decision compares: everything that changes where things are on screen.
type Geometry = Vec<(OutputId, Rect, i32, u32, (i32, i32))>;

fn geometry_of(layout: &OutputLayout) -> Geometry {
    layout
        .outputs()
        .iter()
        .map(|o| {
            (
                o.id,
                o.logical_rect,
                o.integer_scale,
                o.transform_raw,
                o.physical_size,
            )
        })
        .collect()
}

/// One Wayland client running a selection session.
pub struct WaylandApp {
    conn: Connection,
    qh: QueueHandle<Self>,
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    seat: Option<wl_seat::WlSeat>,
    xdg_output_mgr: Option<zxdg_output_manager_v1::ZxdgOutputManagerV1>,
    layer_shell: Option<zwlr_layer_shell_v1::ZwlrLayerShellV1>,
    viewporter: Option<wp_viewporter::WpViewporter>,
    frac_scale_mgr: Option<wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1>,
    /// The virtual pointer manager and the version it was bound with.
    vp_manager: Option<(
        zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1,
        u32,
    )>,

    pointer: Option<wl_pointer::WlPointer>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    kb_mapper: Option<KeyboardMapper>,
    /// Keys currently held, to ignore repeated press events.
    pressed: HashSet<u32>,
    /// Timestamp of the last key event, in the compositor's clock. Input requests reuse it.
    last_input_time: u32,

    output_states: HashMap<OutputId, OutputState>,
    wl_outputs: HashMap<OutputId, wl_output::WlOutput>,
    xdg_outputs: HashMap<OutputId, zxdg_output_v1::ZxdgOutputV1>,
    layout: OutputLayout,
    /// Set by output events; the layout is re-read before the next frame.
    outputs_dirty: bool,

    overlays: HashMap<OutputId, Overlay>,
    surface_to_output: HashMap<ObjectId, OutputId>,
    text: TextRenderer,
    /// Frame shown before the session starts: the backdrop only.
    startup_scene: Scene,
    /// Outputs whose overlay needs a new frame. `dirty_all` covers outputs without an overlay yet.
    dirty_all: bool,
    dirty: HashSet<OutputId>,
    cursor: Option<CursorReading>,
    /// Set right after a drag press: when its time comes, the overlays are rebuilt for the
    /// release selection.
    remap_at: Option<Instant>,
    /// True between a drag press and the proof that the press left hintpoint's overlays: the
    /// compositor must process the press before the overlays are destroyed.
    remap_awaiting_leave: bool,
    /// Latest moment to remap even without the leave event.
    remap_deadline: Instant,
    /// Whether the pointer is over one of our overlays, i.e. whether `cursor` is current.
    pointer_on_overlay: bool,
    pointer_output: Option<OutputId>,
    cursor_seq: u64,

    vptr: Option<VirtualPointerController>,

    cfg: Config,
    scope: StartScope,
    /// For a `cursor` scope: the output the session started on.
    scope_output: Option<OutputId>,
    print_only: bool,
    click: bool,
    /// Milliseconds to let the compositor settle the overlay-hide focus change before the
    /// button fires. `--click` needs it: the hide happens in a fresh process, where the
    /// compositor's focus recompute races the button.
    click_grace_ms: Option<u64>,
    /// `--click` has emptied the overlays' input region, so they no longer take the cursor.
    click_input_detached: bool,
    /// Drag mode, handed to every session this app builds.
    drag: bool,
    /// Floating regions, handed to every session this app builds.
    region_specs: Vec<RegionSpec>,
    /// Detect regions on screen (spec §5) and feed them to floating mode.
    detect: bool,
    session: Option<Session>,
    /// The geometry the session was built for. A difference restarts it (invariant I5).
    session_geometry: Geometry,
    phase: Phase,
    exit_code: i32,
    debug: bool,
    start: Instant,
}

/// Run a session to completion and return the process exit code.
pub fn run_session(opts: SessionOptions, debug: bool) -> Result<i32, WaylandError> {
    let conn = Connection::connect_to_env().map_err(WaylandError::Connect)?;
    let queue = conn.new_event_queue();
    let qh = queue.handle();
    let mut event_loop = EventLoop::<WaylandApp>::try_new().map_err(WaylandError::EventLoop)?;
    WaylandSource::new(conn.clone(), queue)
        .insert(event_loop.handle())
        .map_err(|e| WaylandError::EventLoop(calloop::Error::OtherError(Box::new(e))))?;

    // Without the pointer protocol only `--print-only` can do anything (spec §2).
    let need_pointer = !opts.print_only;
    let mut app = WaylandApp::new(conn.clone(), opts, debug, qh.clone())?;
    conn.display().get_registry(&qh, ());

    // Learn the outputs before creating overlays.
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        event_loop
            .dispatch(Some(Duration::from_millis(20)), &mut app)
            .map_err(WaylandError::EventLoop)?;
        if app.outputs_dirty {
            app.refresh_layout();
        }
        if app.has_required_globals(need_pointer) && !app.layout.outputs().is_empty() {
            break;
        }
        if Instant::now() >= deadline {
            return Err(app.missing_global(need_pointer).map_or_else(
                || WaylandError::Other("the compositor advertised no outputs".to_string()),
                WaylandError::MissingGlobal,
            ));
        }
    }
    app.init_virtual_pointer();

    while !matches!(app.phase, Phase::Done) {
        event_loop
            .dispatch(Some(Duration::from_millis(8)), &mut app)
            .map_err(WaylandError::EventLoop)?;
        app.tick();
    }
    app.shutdown();
    Ok(app.exit_code)
}

impl WaylandApp {
    fn new(
        conn: Connection,
        opts: SessionOptions,
        debug: bool,
        qh: QueueHandle<Self>,
    ) -> Result<Self, WaylandError> {
        let font_file = match opts.cfg.render.font_file.as_str() {
            "" => None,
            path => Some(std::path::Path::new(path)),
        };
        let text = TextRenderer::load(font_file)
            .map_err(|e| WaylandError::Other(format!("cannot load the label font: {e}")))?;
        let startup_scene = Scene::dimmed(opts.cfg.mode_tile.unselectable_bg_color);
        let kb_mapper = KeyboardMapper::fallback(
            &opts.cfg.general.home_row_keys,
            &opts.cfg.general.confirm_key_codes(),
        );
        Ok(Self {
            conn,
            qh,
            compositor: None,
            shm: None,
            seat: None,
            xdg_output_mgr: None,
            layer_shell: None,
            viewporter: None,
            frac_scale_mgr: None,
            vp_manager: None,
            pointer: None,
            keyboard: None,
            kb_mapper,
            pressed: HashSet::new(),
            last_input_time: 0,
            output_states: HashMap::new(),
            wl_outputs: HashMap::new(),
            xdg_outputs: HashMap::new(),
            layout: OutputLayout::default(),
            outputs_dirty: false,
            overlays: HashMap::new(),
            surface_to_output: HashMap::new(),
            text,
            startup_scene,
            dirty_all: false,
            dirty: HashSet::new(),
            cursor: None,
            remap_at: None,
            remap_awaiting_leave: false,
            remap_deadline: Instant::now(),
            pointer_on_overlay: false,
            pointer_output: None,
            cursor_seq: 0,
            vptr: None,
            scope: opts.scope,
            cfg: opts.cfg,
            scope_output: None,
            print_only: opts.print_only,
            click: opts.click,
            click_grace_ms: None,
            click_input_detached: false,
            drag: opts.drag,
            region_specs: opts.region_specs,
            detect: opts.detect,
            session: None,
            session_geometry: Vec::new(),
            phase: Phase::Starting {
                deadline: Instant::now() + START_TIMEOUT,
            },
            exit_code: exit::OK,
            debug,
            start: Instant::now(),
        })
    }

    fn init_virtual_pointer(&mut self) {
        if let (Some((manager, version)), Some(seat)) = (self.vp_manager.take(), self.seat.clone())
        {
            self.vptr = Some(VirtualPointerController::new(
                self.conn.clone(),
                manager,
                version,
                seat,
            ));
        }
    }

    fn has_required_globals(&self, need_pointer: bool) -> bool {
        self.missing_global(need_pointer).is_none()
    }

    /// The first missing required global, if any.
    fn missing_global(&self, need_pointer: bool) -> Option<&'static str> {
        let required: [(bool, &'static str); 7] = [
            (self.compositor.is_some(), "wl_compositor"),
            (self.shm.is_some(), "wl_shm"),
            (self.seat.is_some(), "wl_seat"),
            (self.xdg_output_mgr.is_some(), "zxdg_output_manager_v1"),
            (self.layer_shell.is_some(), "zwlr_layer_shell_v1"),
            (self.viewporter.is_some(), "wp_viewporter"),
            (
                !need_pointer || self.vp_manager.is_some(),
                "zwlr_virtual_pointer_manager_v1",
            ),
        ];
        required
            .into_iter()
            .find(|(present, _)| !present)
            .map(|(_, name)| name)
    }

    /// One iteration: re-read a changed layout, keep overlays in step with the outputs, commit
    /// frames, then advance the session.
    fn tick(&mut self) {
        if self.outputs_dirty {
            self.refresh_layout();
        }
        // The drag press has had its moment; the overlays may now be rebuilt.
        if self.remap_awaiting_leave && Instant::now() >= self.remap_deadline {
            debug_log!(
                self,
                "the press was not confirmed within {} ms; rebuilding anyway",
                REMAP_MAX_WAIT.as_millis()
            );
            self.remap_awaiting_leave = false;
            self.remap_at = Some(Instant::now());
        }
        if let Some(at) = self.remap_at {
            if Instant::now() >= at {
                self.remap_at = None;
                self.start_remap();
            }
        }
        if matches!(self.phase, Phase::Done) {
            return;
        }
        if let Err(message) = self.sync_overlays() {
            return self.fail(message, exit::WAYLAND);
        }
        self.redraw_pending();
        self.advance_phase();
    }

    /// Re-read the output layout. If it changed under a running session, the selection starts
    /// over: nothing may act on stale geometry (invariant I5).
    fn refresh_layout(&mut self) {
        self.outputs_dirty = false;
        let mut builder = LayoutBuilder::new();
        for (&id, state) in &self.output_states {
            *builder.insert(id) = state.clone();
        }
        let mut layout = builder.snapshot();
        for output in layout.outputs_mut() {
            // The scale the compositor prefers for this output's overlay, once known.
            output.preferred_scale_120 = self
                .overlays
                .get(&output.id)
                .and_then(|overlay| overlay.preferred_scale_120);
        }
        let geometry = geometry_of(&layout);
        if geometry != geometry_of(&self.layout) {
            for output in layout.outputs() {
                debug_log!(
                    self,
                    "output {} at {}x{}+{}+{}, scale {}",
                    output.name,
                    output.logical_rect.width,
                    output.logical_rect.height,
                    output.logical_rect.x,
                    output.logical_rect.y,
                    output.integer_scale
                );
            }
            self.dirty_all = true;
        }
        let session_is_stale = self.session.is_some() && geometry != self.session_geometry;
        self.layout = layout;
        // A session on its way out is not restarted.
        if !session_is_stale || matches!(self.phase, Phase::Finishing { .. } | Phase::Done) {
            return;
        }
        if matches!(self.phase, Phase::Warp(_)) {
            return self.fail(
                "the output layout changed while the cursor was moving; nothing was clicked"
                    .to_string(),
                exit::WARP_FAILED,
            );
        }
        debug_log!(
            self,
            "output layout changed during the session: restarting the selection"
        );
        self.session = None;
        self.begin_scope();
    }

    /// Create overlays for new outputs and drop those of outputs that are gone.
    fn sync_overlays(&mut self) -> Result<(), String> {
        let ids: Vec<OutputId> = self.layout.outputs().iter().map(|o| o.id).collect();
        for &id in &ids {
            if !self.overlays.contains_key(&id) {
                self.create_overlay(id)?;
            }
        }
        let stale: Vec<OutputId> = self
            .overlays
            .keys()
            .copied()
            .filter(|id| !ids.contains(id))
            .collect();
        for id in stale {
            self.remove_overlay(id);
            self.dirty_all = true;
        }
        Ok(())
    }

    fn create_overlay(&mut self, id: OutputId) -> Result<(), String> {
        let compositor = self.compositor.clone().ok_or("wl_compositor is missing")?;
        let layer_shell = self
            .layer_shell
            .clone()
            .ok_or("zwlr_layer_shell_v1 is missing")?;
        let wl_output = self
            .wl_outputs
            .get(&id)
            .cloned()
            .ok_or_else(|| format!("no wl_output proxy for output {}", id.0))?;
        let qh = &self.qh;

        let wl_surface = compositor.create_surface(qh, id);
        let viewport = self
            .viewporter
            .as_ref()
            .map(|viewporter| viewporter.get_viewport(&wl_surface, qh, id));
        let frac_scale = self
            .frac_scale_mgr
            .as_ref()
            .map(|manager| manager.get_fractional_scale(&wl_surface, qh, id));
        let layer_surface = layer_shell.get_layer_surface(
            &wl_surface,
            Some(&wl_output),
            zwlr_layer_shell_v1::Layer::Overlay,
            "hintpoint".to_string(),
            qh,
            id,
        );
        // Stretch over the whole output and take the keyboard.
        layer_surface.set_anchor(
            zwlr_layer_surface_v1::Anchor::Top
                | zwlr_layer_surface_v1::Anchor::Bottom
                | zwlr_layer_surface_v1::Anchor::Left
                | zwlr_layer_surface_v1::Anchor::Right,
        );
        layer_surface.set_exclusive_zone(-1);
        layer_surface
            .set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive);
        // The initial commit carries no buffer: it asks for the configure that fixes the size.
        wl_surface.commit();

        let logical = self
            .layout
            .get(id)
            .map(|o| {
                (
                    o.logical_rect.width.round().max(1.0) as u32,
                    o.logical_rect.height.round().max(1.0) as u32,
                )
            })
            .unwrap_or((1, 1));
        self.surface_to_output.insert(wl_surface.id(), id);
        self.overlays.insert(
            id,
            Overlay {
                wl_surface,
                layer_surface,
                viewport,
                frac_scale,
                shm: ShmDoubleBuffer::new(),
                scratch: FrameScratch::new(),
                logical,
                configured_once: false,
                preferred_scale_120: None,
                preferred_buffer_scale: None,
                frames: 0,
            },
        );
        let _ = self.conn.flush();
        debug_log!(self, "overlay created on output {}", id.0);
        Ok(())
    }

    fn remove_overlay(&mut self, id: OutputId) {
        if let Some(overlay) = self.overlays.remove(&id) {
            self.surface_to_output.remove(&overlay.wl_surface.id());
            self.dirty.remove(&id);
            drop(overlay);
            let _ = self.conn.flush();
        }
    }

    fn redraw_pending(&mut self) {
        let targets: Vec<OutputId> = if self.dirty_all {
            self.overlays.keys().copied().collect()
        } else {
            self.dirty.iter().copied().collect()
        };
        self.dirty.clear();
        self.dirty_all = false;
        for id in targets {
            match self.redraw_output(id) {
                Ok(()) => {}
                Err(RenderError::BuffersBusy) => {
                    self.dirty.insert(id);
                }
                Err(RenderError::Other(message)) => {
                    debug_log!(self, "cannot draw output {}: {message}", id.0);
                }
            }
        }
    }

    /// Render the current frame of one overlay and commit it.
    fn redraw_output(&mut self, id: OutputId) -> Result<(), RenderError> {
        let Some(output) = self.layout.get(id).cloned() else {
            return Err(RenderError::Other(format!("output {id:?} vanished")));
        };
        let Some(shm) = self.shm.clone() else {
            return Err(RenderError::Other("wl_shm is missing".to_string()));
        };
        // From here on only single fields are borrowed: session, overlays and text are distinct.
        let (scene, in_scope) = match self.session.as_ref() {
            Some(session) => (
                &session.scene,
                session.space().outputs.iter().any(|o| o.id == id),
            ),
            None => (&self.startup_scene, true),
        };
        // An output outside the scope is only dimmed.
        let scene = if in_scope {
            scene
        } else {
            self.session
                .as_ref()
                .map(|s| &s.dimmed_scene)
                .unwrap_or(&self.startup_scene)
        };
        let overlay = self
            .overlays
            .get_mut(&id)
            .ok_or_else(|| RenderError::Other(format!("no overlay on output {id:?}")))?;
        if !overlay.configured_once {
            return Ok(());
        }
        let scale_120 = overlay.effective_scale_120(output.integer_scale);
        let (width, height) = overlay.buffer_size(scale_120);
        let qh = self.qh.clone();
        overlay
            .shm
            .ensure_size(&shm, width, height, &qh)
            .map_err(|e| RenderError::Other(format!("shared memory: {e}")))?;
        let Some((_slot, buffer)) = overlay.shm.acquire_free() else {
            return Err(RenderError::BuffersBusy);
        };

        let started = Instant::now();
        overlay.scratch.ensure_size(width, height);
        {
            let mut pixmap = overlay.scratch.pixmap_mut();
            draw_scene(&mut pixmap, &mut self.text, &output, scene);
            buffer.mark_busy();
            overlay.scratch.copy_to_argb8888(buffer.bytes_mut());
        }
        let redraw_ms = started.elapsed().as_secs_f64() * 1000.0;

        // fractional-scale-v1: the buffer stays at scale 1 and the viewport maps it onto the
        // logical size. Without a viewport only integer scales can be expressed.
        match &overlay.viewport {
            Some(viewport) => {
                overlay.wl_surface.set_buffer_scale(1);
                viewport.set_destination(overlay.logical.0 as i32, overlay.logical.1 as i32);
            }
            None => overlay
                .wl_surface
                .set_buffer_scale((scale_120 / 120).max(1) as i32),
        }
        overlay.wl_surface.attach(Some(&buffer.wl_buffer), 0, 0);
        overlay
            .wl_surface
            .damage_buffer(0, 0, width as i32, height as i32);
        overlay.wl_surface.commit();
        overlay.frames += 1;
        let _ = self.conn.flush();
        debug_log!(
            self,
            "frame #{} on output {}: {width}x{height} at scale {:.2}, drawn in {redraw_ms:.2} ms",
            overlay.frames,
            id.0,
            f64::from(scale_120) / 120.0
        );
        Ok(())
    }

    // ----- session phases ---------------------------------------------------

    fn advance_phase(&mut self) {
        match self.phase {
            Phase::Starting { deadline } => {
                if self.all_overlays_mapped() {
                    // A layer surface only receives input once it is mapped.
                    self.begin_scope();
                } else if Instant::now() >= deadline {
                    self.fail(
                        "the compositor did not map the overlays".to_string(),
                        exit::WAYLAND,
                    );
                }
            }
            Phase::Remapping { deadline } => {
                // `remap_at` still set means the rebuild has not started yet: the old overlays
                // are still on screen and count as mapped, so hold the gate until it fires.
                if !self.remap_awaiting_leave
                    && self.remap_at.is_none()
                    && self.all_overlays_mapped()
                {
                    debug_log!(
                        self,
                        "the overlays are back; the drag's second pass continues"
                    );
                    self.phase = Phase::Running;
                } else if Instant::now() >= deadline {
                    self.fail(
                        "the compositor did not map the overlays again".to_string(),
                        exit::WAYLAND,
                    );
                }
            }
            Phase::ResolvingScope { deadline } => {
                let have_pointer = self.pointer_on_overlay && self.cursor.is_some();
                if have_pointer || Instant::now() >= deadline {
                    if self.click {
                        // The exact cursor position, reported by the overlays themselves.
                        if have_pointer {
                            self.click_at_cursor();
                        } else {
                            // Nothing ever told us where the cursor is: click blind and let
                            // the compositor's own focus machinery pick the surface.
                            self.click_here();
                        }
                        return;
                    }
                    if !have_pointer {
                        debug_log!(
                            self,
                            "no pointer position received: starting on all outputs"
                        );
                    }
                    self.start_session();
                }
            }
            Phase::Warp(_) => match self.step_warp() {
                WarpTick::Pending => {}
                WarpTick::Arrived => self.warp_arrived(),
                WarpTick::Failed(message) => self.fail(message, exit::WARP_FAILED),
            },
            Phase::Finishing { deadline } => {
                if Instant::now() >= deadline {
                    debug_log!(self, "exiting without the compositor's final sync");
                    self.phase = Phase::Done;
                }
            }
            Phase::Running | Phase::Done => {}
        }
    }

    /// Whether every output's overlay has committed its first frame.
    fn all_overlays_mapped(&self) -> bool {
        !self.overlays.is_empty() && self.overlays.values().all(|o| o.frames > 0)
    }

    /// Decide the selection scope; when it depends on the pointer, wait briefly for its position.
    fn begin_scope(&mut self) {
        if self.click {
            let have_pointer = self.pointer_on_overlay && self.cursor.is_some();
            if have_pointer {
                self.click_at_cursor();
            } else {
                // A compositor re-evaluates pointer focus on motion events only: without a
                // nudge it may leave the fresh overlays unfocused indefinitely, and the
                // cursor position would never be reported. The wait is short — a deliberate
                // click is worth it — and the deadline falls back to a blind click.
                self.init_virtual_pointer();
                if let Some(vptr) = self.vptr.as_mut() {
                    let qh = self.qh.clone();
                    vptr.nudge(self.last_input_time, &qh);
                }
                self.phase = Phase::ResolvingScope {
                    deadline: Instant::now() + CLICK_SCOPE_TIMEOUT,
                };
            }
            return;
        }
        let have_pointer = self.pointer_on_overlay && self.cursor.is_some();
        let needs_pointer =
            self.scope == StartScope::Cursor && self.scope_output.is_none() && !have_pointer;
        if needs_pointer {
            self.phase = Phase::ResolvingScope {
                deadline: Instant::now() + SCOPE_TIMEOUT,
            };
        } else {
            self.start_session();
        }
    }

    /// `--click` with a known position: the proven click path — the cursor is verified at
    /// the point the overlays just reported, the overlays hide, and the button fires there.
    fn click_at_cursor(&mut self) {
        let point = self
            .cursor
            .map(|c| c.gl)
            .expect("click_at_cursor runs with a pointer position");
        let button = self.cfg.mode_click.button.evdev();
        self.click_grace_ms = Some(120);
        self.begin_warp(point, WarpThen::Click { button });
    }

    /// `--click` fallback: press and release the configured button at wherever the compositor's cursor
    /// stands right now — the companion of a selection session that left the cursor at the
    /// target. No overlays and no warping: the coordinates are the compositor's business.
    fn click_here(&mut self) {
        if self.vptr.is_none() {
            self.init_virtual_pointer();
        }
        let Some(vptr) = self.vptr.as_mut() else {
            // Globals may still be trickling in; the next tick retries until the deadline.
            if Instant::now() >= self.start + START_TIMEOUT {
                return self.fail(
                    "the compositor has no zwlr_virtual_pointer_manager_v1".to_string(),
                    exit::NO_PROTOCOLS,
                );
            }
            return;
        };
        let button = self.cfg.mode_click.button.evdev();
        let qh = self.qh.clone();
        // The motion first: the compositor recomputes pointer focus on it, so the click
        // lands on the surface under the cursor instead of nowhere. A real timestamp and a
        // moment between the two: a compositor may not have settled the focus change before
        // the button arrives.
        let time = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u32)
            .unwrap_or(1);
        vptr.nudge(time, &qh);
        std::thread::sleep(std::time::Duration::from_millis(120));
        vptr.click(button, time.saturating_add(20), &qh);
        debug_log!(
            self,
            "button {button:#x} click at the current cursor position"
        );
        self.finish(exit::OK);
    }

    /// The outputs the session selects in.
    fn resolve_space(&mut self) -> Result<SelectionSpace, String> {
        match &self.scope {
            StartScope::All => Ok(SelectionSpace::all(&self.layout)),
            StartScope::Output(name) => {
                let Some(id) = self.layout.find_by_name(name).map(|o| o.id) else {
                    let names: Vec<&str> = self
                        .layout
                        .outputs()
                        .iter()
                        .map(|o| o.name.as_str())
                        .collect();
                    return Err(format!(
                        "output '{name}' not found (available: {})",
                        names.join(", ")
                    ));
                };
                Ok(SelectionSpace::single(&self.layout, id)
                    .expect("the output was just found in the layout"))
            }
            StartScope::Cursor => {
                // After a layout change the session restarts on the output it started on.
                let under_pointer = self.scope_output.or_else(|| {
                    self.cursor
                        .filter(|_| self.pointer_on_overlay)
                        .map(|c| c.output)
                });
                let space = under_pointer.and_then(|id| SelectionSpace::single(&self.layout, id));
                self.scope_output = under_pointer.filter(|_| space.is_some());
                Ok(space.unwrap_or_else(|| SelectionSpace::all(&self.layout)))
            }
        }
    }

    /// Build the session for the resolved scope and run its first mode.
    fn start_session(&mut self) {
        let space = match self.resolve_space() {
            Ok(space) if !space.is_empty() => space,
            Ok(_) => return self.fail("the compositor has no outputs".to_string(), exit::WAYLAND),
            Err(message) => return self.fail(message, exit::CONFIG),
        };
        // Detection replaces the other region sources: the screen is the freshest truth.
        if self.detect
            && self
                .cfg
                .general
                .modes
                .0
                .contains(&crate::config::Mode::Floating)
        {
            debug_log!(self, "detecting regions on the session's outputs");
            match detect_space_regions(&self.conn, &self.wl_outputs, &space) {
                Ok(rects) => {
                    debug_log!(self, "detected {} region(s)", rects.len());
                    self.region_specs = rects
                        .into_iter()
                        .map(|rect| RegionSpec { output: None, rect })
                        .collect();
                }
                Err(message) => return self.fail(message, exit::WAYLAND),
            }
        }
        let session = Session::new(&self.cfg, space, &self.region_specs)
            .and_then(|session| session.drag(self.drag));
        match session {
            Ok(mut session) => {
                self.session_geometry = geometry_of(&self.layout);
                let outputs: Vec<String> = session
                    .space()
                    .outputs
                    .iter()
                    .map(|o| {
                        let r = o.logical_rect;
                        format!("{} ({}x{}+{}+{})", o.name, r.width, r.height, r.x, r.y)
                    })
                    .collect();
                debug_log!(self, "selection starts on {}", outputs.join(", "));
                let outcome = session.start();
                self.session = Some(session);
                self.phase = Phase::Running;
                self.dirty_all = true;
                self.handle_outcome(outcome);
            }
            Err(message) => self.fail(message, exit::CONFIG),
        }
    }

    fn handle_outcome(&mut self, outcome: Outcome) {
        match outcome {
            Outcome::None => {}
            Outcome::Redraw => self.dirty_all = true,
            Outcome::Warp { point, then } => self.begin_warp(point, then),
            Outcome::Exit { code } => {
                // A chain that ends without a click still has a target to report.
                if self.print_only
                    && code == exit::OK
                    && self.session.as_ref().is_some_and(Session::finished)
                {
                    if let Some(target) = self.session.as_ref().and_then(Session::target) {
                        print_target(&target, &self.layout);
                    }
                }
                self.finish(code)
            }
        }
    }

    fn begin_warp(&mut self, point: (f64, f64), then: WarpThen) {
        if self.print_only {
            // Nothing is moved. A print-only session ends where the chain ends: at a click, or
            // at a terminal tile or bisect. A mid-chain move (Enter on a tile group) is a
            // no-op here, since there is no cursor to move.
            let chain_done = self.session.as_ref().is_some_and(Session::finished);
            if matches!(then, WarpThen::Click { .. }) || chain_done {
                let target = self.session.as_ref().and_then(|s| s.target());
                match target {
                    Some(target) => {
                        print_target(&target, &self.layout);
                        self.finish(exit::OK);
                    }
                    None => self.fail("no target to report".to_string(), exit::CONFIG),
                }
            }
            return;
        }
        let per_output = self.vptr.as_ref().is_some_and(|v| v.supports_per_output());
        debug_log!(
            self,
            "moving the cursor to ({:.1}, {:.1}), then {then:?}",
            point.0,
            point.1
        );
        self.phase = Phase::Warp(WarpState {
            point,
            then,
            attempts: self.cfg.general.warp_strategy.plan(per_output),
            attempt: Attempt::Send,
            failures: Vec::new(),
            confirmed: None,
            unverifiable: matches!(then, WarpThen::Release { .. }),
        });
    }

    /// Advance the pending warp by one step. Borrows single fields only; the caller acts on the
    /// decision.
    fn step_warp(&mut self) -> WarpTick {
        let Phase::Warp(state) = &mut self.phase else {
            return WarpTick::Pending;
        };
        let point = state.point;
        match state.attempt {
            Attempt::Send => {
                // A warp to where the cursor already is produces no pointer event. The position
                // is known to be current, so accept it instead of waiting for an event.
                let already_there = self.pointer_on_overlay
                    && self.cursor.is_some_and(|c| {
                        WarpVerification::evaluate(WarpStrategy::Auto, point, c.gl).matched
                    });
                if already_there {
                    debug_log!(
                        self,
                        "the cursor is already at ({:.1}, {:.1})",
                        point.0,
                        point.1
                    );
                    return WarpTick::Arrived;
                }
                let Some(strategy) = state.attempts.first().copied() else {
                    return WarpTick::Failed(format!(
                        "the cursor could not be moved to the target; nothing was clicked ({})",
                        state.failures.join("; ")
                    ));
                };
                let time = self.last_input_time;
                let sent = match self.vptr.as_mut() {
                    Some(vptr) => {
                        let qh = self.qh.clone();
                        vptr.warp(strategy, time, &self.layout, point, &self.wl_outputs, &qh)
                    }
                    None => {
                        Err("the compositor has no zwlr_virtual_pointer_manager_v1".to_string())
                    }
                };
                state.attempts.remove(0);
                match sent {
                    Ok(receipt) => {
                        debug_log!(
                            self,
                            "warp {strategy:?} sent: {} / {}, {} / {}",
                            receipt.motion.x,
                            receipt.motion.x_extent,
                            receipt.motion.y,
                            receipt.motion.y_extent
                        );
                        state.attempt = Attempt::Waiting {
                            strategy,
                            seq_before: self.cursor_seq,
                            sent_at: Instant::now(),
                        };
                    }
                    Err(message) => state
                        .failures
                        .push(format!("{strategy} could not be sent: {message}")),
                }
            }
            Attempt::Waiting {
                strategy,
                seq_before,
                sent_at,
            } => {
                let reading = self
                    .cursor
                    .filter(|c| self.pointer_on_overlay && c.seq > seq_before);
                if let Some(reading) = reading {
                    let check = WarpVerification::evaluate(strategy, point, reading.gl);
                    debug_log!(
                        self,
                        "warp {strategy:?}: cursor reported at ({:.1}, {:.1}), off by {:.2} px",
                        check.readback_gl.0,
                        check.readback_gl.1,
                        check.error_px
                    );
                    if check.matched {
                        state.confirmed = Some(strategy);
                        return WarpTick::Arrived;
                    }
                    state.failures.push(format!(
                        "{strategy:?} landed at ({:.1}, {:.1})",
                        check.readback_gl.0, check.readback_gl.1
                    ));
                } else if sent_at.elapsed() >= WARP_READBACK_TIMEOUT {
                    if state.unverifiable {
                        debug_log!(
                            self,
                            "warp {strategy:?}: no readback, which is expected while a button is held; accepting"
                        );
                        return WarpTick::Arrived;
                    }
                    state.failures.push(format!(
                        "{strategy:?}: no cursor position within {} ms",
                        WARP_READBACK_TIMEOUT.as_millis()
                    ));
                } else {
                    return WarpTick::Pending;
                }
                state.attempt = Attempt::Send;
            }
        }
        WarpTick::Pending
    }

    /// The cursor is confirmed at the target: do what the mode asked for.
    fn warp_arrived(&mut self) {
        let (point, then, confirmed) = match &self.phase {
            Phase::Warp(state) => (
                state.point,
                state.then,
                state.confirmed.or_else(|| state.attempts.first().copied()),
            ),
            _ => return,
        };
        // Any button event lands on the surface under the cursor, so the overlays — the
        // surface actually under the cursor at the verified point — are hidden first, and a
        // motion to the same point is repeated to hand the pointer focus to what is beneath
        // (compositors re-evaluate it on motion, not on an unmap or a button press).
        let (button, press_only) = match then {
            WarpThen::Click { button } => (button, None),
            WarpThen::Press { button } => (button, Some(true)),
            WarpThen::Release { button } => (button, Some(false)),
            WarpThen::MoveOnly => {
                // A mid-chain move (Enter on a tile group) continues the session; a terminal
                // tile or bisect ends it here — the cursor is at the point it selected.
                let done = self.session.as_ref().is_some_and(Session::finished);
                if done {
                    self.finish(exit::OK);
                } else {
                    self.phase = Phase::Running;
                }
                return;
            }
        };
        if self.vptr.is_none() {
            return self.fail(
                "the compositor has no zwlr_virtual_pointer_manager_v1".to_string(),
                exit::NO_PROTOCOLS,
            );
        }
        debug_log!(
            self,
            "button {button:#x} {} at the confirmed position",
            match press_only {
                Some(true) => "down",
                Some(false) => "up",
                None => "click",
            }
        );
        if !self.click {
            self.hide_overlays();
        }
        if let Some(ms) = self.click_grace_ms {
            // The hide is applied through the compositor's transaction machinery; the focus
            // change that follows it needs a moment, and another motion to be evaluated.
            debug_log!(self, "letting the hide settle for {ms} ms");
            std::thread::sleep(std::time::Duration::from_millis(ms));
        }
        {
            let vptr = self.vptr.as_mut().expect("checked just above");
            let qh = self.qh.clone();
            if let Some(strategy) = confirmed {
                if let Err(message) = vptr.warp(
                    strategy,
                    self.last_input_time,
                    &self.layout,
                    point,
                    &self.wl_outputs,
                    &qh,
                ) {
                    // The cursor was verified at the point just before; the button stays there.
                    debug_log!(self, "cannot repeat the motion after hiding: {message}");
                }
                if let Some(ms) = self.click_grace_ms {
                    debug_log!(self, "letting the compositor settle the focus for {ms} ms");
                    std::thread::sleep(std::time::Duration::from_millis(ms));
                }
            }
            match press_only {
                Some(down) => vptr.send_button(button, down, self.last_input_time, &qh),
                None => vptr.click(button, self.last_input_time, &qh),
            }
        }
        match press_only {
            // A full click, or the release of a drag, ends the session.
            None | Some(false) => self.finish(exit::OK),
            Some(true) => self.begin_drag_second_pass(),
        }
    }

    /// The button is held. The session already wound itself back to its first mode when it
    /// emitted the press (drag stage 1); fresh overlays are built for the release selection.
    fn begin_drag_second_pass(&mut self) {
        // The press is only guaranteed delivered once the compositor acts on the motion that
        // followed it, which hintpoint sees as its own pointer `leave`. Destroying the layer
        // surfaces earlier dirties the compositor's window manager, the seat's event queue
        // stays back, and the press ends up delivered to whoever holds focus afterwards.
        self.remap_awaiting_leave = true;
        self.remap_deadline = Instant::now() + REMAP_MAX_WAIT;
        // Leave the warp phase right away: the press is done, and a second pass over the same
        // warp state would repeat it.
        self.phase = Phase::Remapping {
            deadline: Instant::now() + REMAP_MAX_WAIT + START_TIMEOUT,
        };
    }

    /// Take every overlay off the screen before a button event. The overlays are the surfaces
    /// under the cursor; left mapped they would take the button themselves (an empty input
    /// region does not help: river's scene pick skips such surfaces for focus but still routes
    /// buttons to them, observed 2026-12-17).
    fn hide_overlays(&mut self) {
        for overlay in self.overlays.values() {
            overlay.wl_surface.attach(None, 0, 0);
            overlay.wl_surface.commit();
        }
        let _ = self.conn.flush();
    }

    /// After a drag press: rebuild every overlay from scratch. An unmapped layer surface is
    /// never re-configured by river, so the second pass gets fresh surfaces, which the
    /// compositor treats like any new layer surface.
    fn start_remap(&mut self) {
        for id in self.overlays.keys().copied().collect::<Vec<_>>() {
            self.remove_overlay(id);
        }
        self.phase = Phase::Remapping {
            deadline: Instant::now() + START_TIMEOUT,
        };
    }

    /// End the session: release any held button, then wait for the compositor to catch up.
    fn finish(&mut self, code: i32) {
        self.remap_awaiting_leave = false;
        self.remap_at = None;
        if let Some(vptr) = self.vptr.as_mut() {
            let qh = self.qh.clone();
            vptr.release_if_held(&qh);
        }
        let _ = self.conn.flush();
        // The callback's `done` event ends the session. The deadline covers a compositor that
        // never answers.
        let _sync = self.conn.display().sync(&self.qh, ());
        self.phase = Phase::Finishing {
            deadline: Instant::now() + FINISH_TIMEOUT,
        };
        self.exit_code = code;
    }

    fn fail(&mut self, message: String, code: i32) {
        eprintln!("hintpoint: {message}");
        debug_log!(self, "exit with code {code}");
        self.finish(code);
    }

    /// Feed one key press to the session.
    fn on_key(&mut self, evdev: u32) {
        if !matches!(self.phase, Phase::Running) || self.remap_at.is_some() {
            // While the cursor moves or the drag's overlays are about to remap, only Esc is
            // honored: cancel before anything is clicked. `finish` releases a held button.
            let awaiting = matches!(self.phase, Phase::Warp(_) | Phase::Remapping { .. })
                || self.remap_at.is_some();
            if awaiting && special_key(evdev) == Some(SpecialKey::Cancel) {
                self.finish(self.cfg.general.cancellation_status_code);
            }
            return;
        }
        let outcome = match (self.session.as_mut(), self.kb_mapper.as_ref()) {
            (Some(session), Some(kb)) => session.on_key(evdev, kb),
            _ => return,
        };
        self.handle_outcome(outcome);
    }

    /// The cursor was reported at `(sx, sy)` on the overlay of `id`, in surface coordinates.
    fn record_cursor(&mut self, id: OutputId, sx: f64, sy: f64) {
        let Some(output) = self.layout.get(id) else {
            return;
        };
        let gl = OutputMap::new(output).ol_to_gl(sx, sy);
        self.cursor_seq += 1;
        self.cursor = Some(CursorReading {
            output: id,
            gl,
            seq: self.cursor_seq,
        });
        self.pointer_on_overlay = true;
        debug_log!(
            self,
            "cursor on output {} at ({:.1}, {:.1})",
            id.0,
            gl.0,
            gl.1
        );
        if self.click && !self.click_input_detached {
            // The position is in; the overlays must not take the button that follows. An
            // empty input region detaches them without an unmap, so the compositor hands
            // pointer focus straight to the surface under the cursor.
            self.click_input_detached = true;
            self.detach_overlay_input();
        }
    }

    /// Empty the input region of every overlay and commit.
    fn detach_overlay_input(&mut self) {
        let Some(compositor) = self.compositor.clone() else {
            return;
        };
        let region = compositor.create_region(&self.qh, ());
        region.add(0, 0, 0, 0);
        for overlay in self.overlays.values() {
            overlay.wl_surface.set_input_region(Some(&region));
            overlay.wl_surface.commit();
        }
        region.destroy();
        let _ = self.conn.flush();
        debug_log!(self, "the overlays no longer take input");
    }

    fn shutdown(&mut self) {
        for id in self.overlays.keys().copied().collect::<Vec<_>>() {
            self.remove_overlay(id);
        }
        let _ = self.conn.flush();
    }
}

/// Overlays destroy their own Wayland objects when dropped.
impl Drop for Overlay {
    fn drop(&mut self) {
        self.layer_surface.destroy();
        if let Some(viewport) = &self.viewport {
            viewport.destroy();
        }
        if let Some(frac_scale) = &self.frac_scale {
            frac_scale.destroy();
        }
        self.wl_surface.destroy();
    }
}

/// `--print-only`: the region and the point that would have been clicked, on stdout.
fn print_target(target: &Target, layout: &OutputLayout) {
    let output = layout
        .get(target.output)
        .map(|o| o.name.as_str())
        .unwrap_or("?");
    let r = target.region;
    println!(
        "{}x{}+{}+{} {output}",
        number(r.width),
        number(r.height),
        number(r.x),
        number(r.y)
    );
    println!("{} {}", number(target.point.0), number(target.point.1));
}

/// Integers without a fraction, otherwise two decimals.
fn number(value: f64) -> String {
    let rounded = value.round();
    if (value - rounded).abs() < 1e-3 {
        format!("{}", rounded as i64)
    } else {
        format!("{value:.2}")
    }
}

// ----- Wayland dispatch ------------------------------------------------------

impl Dispatch<wl_registry::WlRegistry, ()> for WaylandApp {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => match interface.as_str() {
                "wl_compositor" => {
                    state.compositor = Some(registry.bind::<wl_compositor::WlCompositor, _, _>(
                        name,
                        version.min(6),
                        qh,
                        (),
                    ));
                }
                "wl_shm" => {
                    state.shm =
                        Some(registry.bind::<wl_shm::WlShm, _, _>(name, version.min(2), qh, ()));
                }
                "wl_seat" => {
                    state.seat =
                        Some(registry.bind::<wl_seat::WlSeat, _, _>(name, version.min(9), qh, ()));
                }
                "wl_output" => {
                    // The registry name travels as user data: it is the output's identity, the
                    // proxy's own id is not.
                    let id = OutputId(name);
                    let wl_output = registry.bind::<wl_output::WlOutput, OutputId, _>(
                        name,
                        version.min(4),
                        qh,
                        id,
                    );
                    state.wl_outputs.insert(id, wl_output);
                    state.output_states.insert(id, OutputState::new(id));
                    state.outputs_dirty = true;
                    state.dirty_all = true;
                    state.attach_xdg_output(id, qh);
                }
                "zxdg_output_manager_v1" => {
                    state.xdg_output_mgr = Some(
                        registry.bind::<zxdg_output_manager_v1::ZxdgOutputManagerV1, _, _>(
                            name,
                            version.min(3),
                            qh,
                            (),
                        ),
                    );
                    // Outputs that were advertised before the manager get their xdg_output now.
                    let ids: Vec<OutputId> = state.wl_outputs.keys().copied().collect();
                    for id in ids {
                        state.attach_xdg_output(id, qh);
                    }
                }
                "zwlr_layer_shell_v1" => {
                    state.layer_shell = Some(
                        registry.bind::<zwlr_layer_shell_v1::ZwlrLayerShellV1, _, _>(
                            name,
                            version.min(4),
                            qh,
                            (),
                        ),
                    );
                }
                "wp_viewporter" => {
                    state.viewporter = Some(registry.bind::<wp_viewporter::WpViewporter, _, _>(
                        name,
                        version.min(1),
                        qh,
                        (),
                    ));
                }
                "wp_fractional_scale_manager_v1" => {
                    state.frac_scale_mgr = Some(registry.bind::<
                        wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
                        _,
                        _,
                    >(name, version.min(1), qh, ()));
                }
                "zwlr_virtual_pointer_manager_v1" => {
                    let version = version.min(2);
                    let manager = registry
                        .bind::<zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1, _, _>(
                        name,
                        version,
                        qh,
                        (),
                    );
                    state.vp_manager = Some((manager, version));
                }
                _ => {}
            },
            wl_registry::Event::GlobalRemove { name } => {
                let id = OutputId(name);
                if state.output_states.remove(&id).is_some() {
                    state.wl_outputs.remove(&id);
                    if let Some(xdg) = state.xdg_outputs.remove(&id) {
                        xdg.destroy();
                    }
                    state.remove_overlay(id);
                    state.outputs_dirty = true;
                }
            }
            _ => {}
        }
    }
}

impl WaylandApp {
    fn attach_xdg_output(&mut self, id: OutputId, qh: &QueueHandle<Self>) {
        let (Some(manager), Some(wl_output), None) = (
            self.xdg_output_mgr.as_ref(),
            self.wl_outputs.get(&id),
            self.xdg_outputs.get(&id),
        ) else {
            return;
        };
        let xdg = manager.get_xdg_output(wl_output, qh, id);
        self.xdg_outputs.insert(id, xdg);
    }
}

impl Dispatch<wl_output::WlOutput, OutputId> for WaylandApp {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        id: &OutputId,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(tracked) = state.output_states.get_mut(id) else {
            return;
        };
        use wl_output::Event as E;
        debug_log!(state, "wl_output {id:?}: {event:?}");
        // Any of these events may change the geometry, so the layout is re-read after each.
        state.outputs_dirty = true;
        match event {
            E::Geometry {
                x, y, transform, ..
            } => {
                // Only a fallback for compositors without xdg-output; river reports (0, 0) here.
                tracked.wl_geometry_position = Some((x, y));
                if let WEnum::Value(transform) = transform {
                    tracked.transform_raw = transform as u32;
                }
            }
            E::Mode {
                flags: WEnum::Value(flags),
                width,
                height,
                ..
            } if flags.contains(wl_output::Mode::Current) => {
                tracked.physical_size = Some((width, height));
            }
            E::Mode { .. } => {}
            E::Scale { factor } => {
                tracked.integer_scale = factor.max(1);
            }
            E::Name { name } => tracked.name = Some(name),
            E::Description { description } => tracked.description = Some(description),
            _ => {}
        }
    }
}

impl Dispatch<zxdg_output_manager_v1::ZxdgOutputManagerV1, ()> for WaylandApp {
    fn event(
        _: &mut Self,
        _: &zxdg_output_manager_v1::ZxdgOutputManagerV1,
        _: zxdg_output_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zxdg_output_v1::ZxdgOutputV1, OutputId> for WaylandApp {
    fn event(
        state: &mut Self,
        _: &zxdg_output_v1::ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        id: &OutputId,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(tracked) = state.output_states.get_mut(id) else {
            return;
        };
        use zxdg_output_v1::Event as E;
        debug_log!(state, "xdg_output {id:?}: {event:?}");
        match event {
            E::LogicalPosition { x, y } => tracked.logical_position = Some((x, y)),
            E::LogicalSize { width, height } => tracked.logical_size = Some((width, height)),
            E::Done => state.outputs_dirty = true,
            E::Name { name } => {
                if tracked.name.is_none() {
                    tracked.name = Some(name);
                }
            }
            E::Description { description } if tracked.description.is_none() => {
                tracked.description = Some(description);
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_compositor::WlCompositor, ()> for WaylandApp {
    fn event(
        _: &mut Self,
        _: &wl_compositor::WlCompositor,
        _: wl_compositor::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_region::WlRegion, ()> for WaylandApp {
    fn event(
        _: &mut Self,
        _: &wl_region::WlRegion,
        _: wl_region::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_shm::WlShm, ()> for WaylandApp {
    fn event(
        _: &mut Self,
        _: &wl_shm::WlShm,
        _: wl_shm::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // The only event reports a supported format; the overlays use ARGB8888, which every
        // compositor supports.
    }
}

impl Dispatch<wl_shm_pool::WlShmPool, ()> for WaylandApp {
    fn event(
        _: &mut Self,
        _: &wl_shm_pool::WlShmPool,
        _: wl_shm_pool::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_buffer::WlBuffer, usize> for WaylandApp {
    fn event(
        state: &mut Self,
        buffer: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        _: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event {
            for overlay in state.overlays.values() {
                overlay.shm.mark_released(buffer);
            }
        }
    }
}

impl Dispatch<wl_surface::WlSurface, OutputId> for WaylandApp {
    fn event(
        state: &mut Self,
        _: &wl_surface::WlSurface,
        event: wl_surface::Event,
        id: &OutputId,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_surface::Event::PreferredBufferScale { factor } = event {
            if let Some(overlay) = state.overlays.get_mut(id) {
                if overlay.preferred_buffer_scale != Some(factor) {
                    overlay.preferred_buffer_scale = Some(factor);
                    state.dirty.insert(*id);
                }
            }
        }
    }
}

impl Dispatch<wp_viewporter::WpViewporter, ()> for WaylandApp {
    fn event(
        _: &mut Self,
        _: &wp_viewporter::WpViewporter,
        _: wp_viewporter::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wp_viewport::WpViewport, OutputId> for WaylandApp {
    fn event(
        _: &mut Self,
        _: &wp_viewport::WpViewport,
        _: wp_viewport::Event,
        _: &OutputId,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1, ()> for WaylandApp {
    fn event(
        _: &mut Self,
        _: &wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
        _: wp_fractional_scale_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wp_fractional_scale_v1::WpFractionalScaleV1, OutputId> for WaylandApp {
    fn event(
        state: &mut Self,
        _: &wp_fractional_scale_v1::WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        id: &OutputId,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event {
            debug_log!(state, "output {id:?} prefers scale {scale}/120");
            if let Some(overlay) = state.overlays.get_mut(id) {
                if overlay.preferred_scale_120 != Some(scale) {
                    overlay.preferred_scale_120 = Some(scale);
                    state.dirty.insert(*id);
                }
            }
        }
    }
}

impl Dispatch<zwlr_layer_shell_v1::ZwlrLayerShellV1, ()> for WaylandApp {
    fn event(
        _: &mut Self,
        _: &zwlr_layer_shell_v1::ZwlrLayerShellV1,
        _: zwlr_layer_shell_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, OutputId> for WaylandApp {
    fn event(
        state: &mut Self,
        layer_surface: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        id: &OutputId,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure {
                serial,
                width,
                height,
            } => {
                layer_surface.ack_configure(serial);
                if let Some(overlay) = state.overlays.get_mut(id) {
                    // The compositor sends configure on every arrange pass; only a real size
                    // change, or the first one, needs a new frame.
                    let size_changed =
                        width > 0 && height > 0 && overlay.logical != (width, height);
                    if size_changed {
                        overlay.logical = (width, height);
                    }
                    overlay.configured_once = true;
                    state.dirty.insert(*id);
                }
                state.outputs_dirty = true;
            }
            zwlr_layer_surface_v1::Event::Closed => {
                debug_log!(state, "the compositor closed the overlay on output {id:?}");
                state.remove_overlay(*id);
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for WaylandApp {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(capabilities),
        } = event
        {
            let pointer = capabilities.contains(wl_seat::Capability::Pointer);
            let keyboard = capabilities.contains(wl_seat::Capability::Keyboard);
            debug_log!(
                state,
                "seat capabilities: pointer={pointer} keyboard={keyboard}"
            );
            if pointer && state.pointer.is_none() {
                state.pointer = Some(seat.get_pointer(qh, ()));
            }
            if keyboard && state.keyboard.is_none() {
                state.keyboard = Some(seat.get_keyboard(qh, ()));
            }
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for WaylandApp {
    fn event(
        state: &mut Self,
        _: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use wl_pointer::Event as E;
        match event {
            E::Button {
                button,
                state: button_state,
                ..
            } => {
                debug_log!(
                    state,
                    "hintpoint's own overlay got button {button:#x} {:?}",
                    if button_state == WEnum::Value(wl_pointer::ButtonState::Pressed) {
                        "down"
                    } else {
                        "up"
                    }
                );
            }
            E::Enter {
                surface,
                surface_x,
                surface_y,
                ..
            } => {
                if let Some(&id) = state.surface_to_output.get(&surface.id()) {
                    state.pointer_output = Some(id);
                    state.record_cursor(id, surface_x, surface_y);
                }
            }
            E::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                if let Some(id) = state.pointer_output {
                    state.record_cursor(id, surface_x, surface_y);
                }
            }
            E::Leave { surface, .. }
                if state.surface_to_output.get(&surface.id()) == state.pointer_output.as_ref() =>
            {
                // The position is no longer known until the pointer comes back.
                state.pointer_on_overlay = false;
                // Focus left the overlays: after a drag press this is the compositor saying the
                // press was processed, so the overlays may soon be rebuilt.
                if state.remap_awaiting_leave {
                    state.remap_awaiting_leave = false;
                    state.remap_at = Some(Instant::now() + REMAP_GRACE);
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for WaylandApp {
    fn event(
        state: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use wl_keyboard::Event as E;
        match event {
            E::Keymap {
                format, fd, size, ..
            } => {
                // `fd` is owned from here on and is closed when it is dropped, whatever the format.
                if format == WEnum::Value(wl_keyboard::KeymapFormat::XkbV1) {
                    let keys = &state.cfg.general.home_row_keys;
                    let confirm_codes = state.cfg.general.confirm_key_codes();
                    match KeyboardMapper::from_fd(fd, size as usize, keys, &confirm_codes) {
                        Ok(Some(mapper)) => state.kb_mapper = Some(mapper),
                        Ok(None) => debug_log!(state, "the compositor's keymap was rejected"),
                        Err(e) => debug_log!(state, "cannot read the compositor's keymap: {e}"),
                    }
                }
            }
            E::Modifiers { group, .. } => {
                if let Some(mapper) = state.kb_mapper.as_mut() {
                    mapper.set_active_layout(group);
                }
            }
            E::Key {
                key,
                state: key_state,
                time,
                ..
            } => {
                state.last_input_time = time;
                if key_state == WEnum::Value(wl_keyboard::KeyState::Pressed) {
                    // A label character is typed once: repeats are ignored.
                    if state.pressed.insert(key) {
                        state.on_key(key);
                    }
                } else {
                    state.pressed.remove(&key);
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for WaylandApp {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            if matches!(state.phase, Phase::Finishing { .. }) {
                debug_log!(state, "the compositor processed the last requests; exiting");
                state.phase = Phase::Done;
            }
        }
    }
}

impl Dispatch<zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1, ()> for WaylandApp {
    fn event(
        _: &mut Self,
        _: &zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1,
        _: zwlr_virtual_pointer_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1, ()> for WaylandApp {
    fn event(
        _: &mut Self,
        _: &zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
        _: zwlr_virtual_pointer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn printed_numbers_drop_empty_fractions() {
        assert_eq!(number(1920.0), "1920");
        assert_eq!(number(2040.24), "2040.24");
        assert_eq!(number(-300.0), "-300");
    }

    #[test]
    fn buffer_size_is_exact_at_every_scale() {
        let logical = (1920, 1080);
        assert_eq!(buffer_size(logical, 180), (2880, 1620), "1.5x");
        assert_eq!(buffer_size(logical, 150), (2400, 1350), "1.25x");
        assert_eq!(buffer_size(logical, 240), (3840, 2160), "2x");
        assert_eq!(buffer_size(logical, 120), (1920, 1080), "1x");
        // 1 px at 0.5x is half a buffer pixel: rounds away from zero, and never to nothing.
        assert_eq!(buffer_size((1, 3), 60), (1, 2));
        assert_eq!(buffer_size((0, 0), 120), (1, 1));
    }

    #[test]
    fn fractional_scale_wins_over_integer_sources() {
        assert_eq!(effective_scale_120(Some(180), Some(2), 1), 180);
        assert_eq!(
            effective_scale_120(None, Some(2), 1),
            240,
            "wl_surface.preferred_buffer_scale"
        );
        assert_eq!(effective_scale_120(None, None, 2), 240, "wl_output.scale");
        assert_eq!(
            effective_scale_120(None, Some(0), 1),
            120,
            "a zero scale is ignored"
        );
        assert_eq!(effective_scale_120(Some(0), None, 1), 120);
    }
}
