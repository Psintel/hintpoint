//! Wayland connection, global discovery, xdg-output layout tracking (M0.1, M0.2) and the
//! checks behind `--dry-run`.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use calloop::EventLoop;
use calloop_wayland_source::WaylandSource;
use wayland_client::protocol::{wl_output, wl_registry};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle};
use wayland_protocols::xdg::xdg_output::zv1::client::{zxdg_output_manager_v1, zxdg_output_v1};

use crate::layout::{LayoutBuilder, OutputId, OutputLayout, OutputState};

pub mod app;
pub mod pointer;
pub mod shm;

/// A single global advertised by the Wayland compositor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlobalInfo {
    pub name: u32,
    pub version: u32,
    pub interface: String,
}

/// Snapshot of Wayland globals collected from `wl_registry`.
#[derive(Debug, Default, Clone)]
pub struct RegistrySnapshot {
    pub globals: Vec<GlobalInfo>,
}

impl RegistrySnapshot {
    pub fn find(&self, interface: &str) -> Option<&GlobalInfo> {
        self.globals.iter().find(|g| g.interface == interface)
    }
}

#[derive(Debug)]
pub enum WaylandError {
    Connect(wayland_client::ConnectError),
    Dispatch(wayland_client::DispatchError),
    EventLoop(calloop::Error),
    /// The compositor does not advertise a protocol every session needs.
    MissingGlobal(&'static str),
    /// Anything else that prevents a session from starting, with a ready message.
    Other(String),
}

impl std::fmt::Display for WaylandError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Connect(e) => write!(f, "failed to connect to Wayland compositor: {e}"),
            Self::Dispatch(e) => write!(f, "Wayland dispatch error: {e}"),
            Self::EventLoop(e) => write!(f, "event loop error: {e}"),
            Self::MissingGlobal(g) => write!(
                f,
                "the compositor does not support {g}; hintpoint needs wlroots protocols"
            ),
            Self::Other(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for WaylandError {}

/// Connect to the running Wayland compositor and collect all advertised globals.
pub fn fetch_globals() -> Result<RegistrySnapshot, WaylandError> {
    let conn = Connection::connect_to_env().map_err(WaylandError::Connect)?;
    let mut queue = conn.new_event_queue();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());

    let mut state = RegistryCollector::default();
    queue
        .roundtrip(&mut state)
        .map_err(WaylandError::Dispatch)?;
    queue
        .roundtrip(&mut state)
        .map_err(WaylandError::Dispatch)?;

    let mut globals = state.globals;
    globals.sort_by(|a, b| a.interface.cmp(&b.interface).then(a.name.cmp(&b.name)));
    Ok(RegistrySnapshot { globals })
}

#[derive(Default)]
struct RegistryCollector {
    globals: Vec<GlobalInfo>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for RegistryCollector {
    fn event(
        state: &mut Self,
        _: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            state.globals.push(GlobalInfo {
                name,
                version,
                interface,
            });
        }
    }
}

/// Tracked per-output Wayland proxies and accumulated geometry state.
struct TrackedOutput {
    wl_output: wl_output::WlOutput,
    _xdg_output: Option<zxdg_output_v1::ZxdgOutputV1>,
    state: OutputState,
}

/// App state used for querying and watching multi-monitor output layouts.
struct OutputProbeState {
    xdg_output_mgr: Option<zxdg_output_manager_v1::ZxdgOutputManagerV1>,
    outputs: HashMap<OutputId, TrackedOutput>,
    dirty_count: u64,
}

impl OutputProbeState {
    fn new() -> Self {
        Self {
            xdg_output_mgr: None,
            outputs: HashMap::new(),
            dirty_count: 0,
        }
    }

    /// Attach `zxdg_output_v1` to any tracked `wl_output` that doesn't have one yet.
    fn attach_pending_xdg_outputs(&mut self, qh: &QueueHandle<Self>) {
        let Some(mgr) = &self.xdg_output_mgr else {
            return;
        };
        for tracked in self.outputs.values_mut() {
            if tracked._xdg_output.is_none() {
                let xdg = mgr.get_xdg_output(&tracked.wl_output, qh, tracked.state.id);
                tracked._xdg_output = Some(xdg);
            }
        }
    }

    fn layout(&self) -> OutputLayout {
        let mut builder = LayoutBuilder::new();
        for (&id, tracked) in &self.outputs {
            let dst = builder.insert(id);
            *dst = tracked.state.clone();
        }
        builder.snapshot()
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for OutputProbeState {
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
            } => {
                if interface == zxdg_output_manager_v1::ZxdgOutputManagerV1::interface().name {
                    // Bind up to v3 (v3 deprecates xdg_output.name/description/done in favor of wl_output v4).
                    let bind_ver = version.min(3);
                    let mgr = registry.bind::<zxdg_output_manager_v1::ZxdgOutputManagerV1, (), _>(
                        name,
                        bind_ver,
                        qh,
                        (),
                    );
                    state.xdg_output_mgr = Some(mgr);
                    state.attach_pending_xdg_outputs(qh);
                } else if interface == wl_output::WlOutput::interface().name {
                    let bind_ver = version.min(4);
                    // The registry name is the output's identity and travels as user data.
                    let id = OutputId(name);
                    let wl_out =
                        registry.bind::<wl_output::WlOutput, OutputId, _>(name, bind_ver, qh, id);
                    let id = OutputId(name);
                    state.outputs.insert(
                        id,
                        TrackedOutput {
                            wl_output: wl_out,
                            _xdg_output: None,
                            state: OutputState::new(id),
                        },
                    );
                    state.attach_pending_xdg_outputs(qh);
                    state.dirty_count += 1;
                }
            }
            wl_registry::Event::GlobalRemove { name } => {
                let id = OutputId(name);
                if let Some(removed) = state.outputs.remove(&id) {
                    if let Some(xdg) = removed._xdg_output {
                        xdg.destroy();
                    }
                    state.dirty_count += 1;
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_output::WlOutput, OutputId> for OutputProbeState {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        id: &OutputId,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(tracked) = state.outputs.get_mut(id) else {
            return;
        };
        use wl_output::Event as E;
        match event {
            E::Geometry {
                x, y, transform, ..
            } => {
                tracked.state.wl_geometry_position = Some((x, y));
                if let wayland_client::WEnum::Value(t) = transform {
                    tracked.state.transform_raw = t as u32;
                }
            }
            E::Mode {
                flags: wayland_client::WEnum::Value(f),
                width,
                height,
                ..
            } if f.contains(wl_output::Mode::Current) => {
                tracked.state.physical_size = Some((width, height));
            }
            E::Mode { .. } => {}
            E::Scale { factor } => {
                tracked.state.integer_scale = factor.max(1);
            }
            E::Name { name } => {
                tracked.state.name = Some(name);
            }
            E::Description { description } => {
                tracked.state.description = Some(description);
            }
            E::Done => {
                state.dirty_count += 1;
            }
            _ => {}
        }
    }
}

impl Dispatch<zxdg_output_manager_v1::ZxdgOutputManagerV1, ()> for OutputProbeState {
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

impl Dispatch<zxdg_output_v1::ZxdgOutputV1, OutputId> for OutputProbeState {
    fn event(
        state: &mut Self,
        _: &zxdg_output_v1::ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        output_id: &OutputId,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(tracked) = state.outputs.get_mut(output_id) else {
            return;
        };
        use zxdg_output_v1::Event as E;
        match event {
            E::LogicalPosition { x, y } => {
                tracked.state.logical_position = Some((x, y));
            }
            E::LogicalSize { width, height } => {
                tracked.state.logical_size = Some((width, height));
            }
            E::Done => {
                state.dirty_count += 1;
            }
            E::Name { name } => {
                if tracked.state.name.is_none() {
                    tracked.state.name = Some(name);
                }
            }
            E::Description { description } if tracked.state.description.is_none() => {
                tracked.state.description = Some(description);
            }
            _ => {}
        }
    }
}

/// A live connection with the outputs discovered: what capture and detection need to name
/// targets and place their results.
pub struct OutputView {
    pub conn: Connection,
    pub layout: OutputLayout,
    pub proxies: HashMap<OutputId, wl_output::WlOutput>,
}

/// Open an [`OutputView`]: connect, discover the outputs and keep their proxies.
pub fn open_output_view() -> Result<OutputView, WaylandError> {
    let conn = Connection::connect_to_env().map_err(WaylandError::Connect)?;
    let mut queue = conn.new_event_queue();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());

    let mut state = OutputProbeState::new();
    queue
        .roundtrip(&mut state)
        .map_err(WaylandError::Dispatch)?;
    state.attach_pending_xdg_outputs(&qh);
    queue
        .roundtrip(&mut state)
        .map_err(WaylandError::Dispatch)?;
    queue
        .roundtrip(&mut state)
        .map_err(WaylandError::Dispatch)?;

    let mut proxies = HashMap::new();
    for (&id, tracked) in &state.outputs {
        proxies.insert(id, tracked.wl_output.clone());
    }
    Ok(OutputView {
        conn,
        layout: state.layout(),
        proxies,
    })
}

/// Query the compositor for all outputs and their logical geometry via `xdg-output-unstable-v1`.
pub fn fetch_outputs() -> Result<OutputLayout, WaylandError> {
    let conn = Connection::connect_to_env().map_err(WaylandError::Connect)?;
    let mut queue = conn.new_event_queue();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());

    let mut state = OutputProbeState::new();
    // Pass 1: discover globals (binds xdg_output_manager_v1 and wl_output).
    queue
        .roundtrip(&mut state)
        .map_err(WaylandError::Dispatch)?;
    state.attach_pending_xdg_outputs(&qh);
    // Pass 2: receive wl_output + zxdg_output_v1 events.
    queue
        .roundtrip(&mut state)
        .map_err(WaylandError::Dispatch)?;

    Ok(state.layout())
}

/// Summary of a layout-watch run.
#[derive(Debug, Clone)]
pub struct WatchReport {
    pub initial: OutputLayout,
    pub updates: Vec<OutputLayout>,
}

/// Watch the compositor's `OutputLayout` for changes over `duration` using the `calloop` event loop.
pub fn watch_outputs(duration: Duration) -> Result<WatchReport, WaylandError> {
    let conn = Connection::connect_to_env().map_err(WaylandError::Connect)?;
    let queue = conn.new_event_queue();
    let qh = queue.handle();
    let mut event_loop: EventLoop<OutputProbeState> =
        EventLoop::try_new().map_err(WaylandError::EventLoop)?;
    let loop_handle = event_loop.handle();

    WaylandSource::new(conn.clone(), queue)
        .insert(loop_handle)
        .map_err(|e| WaylandError::EventLoop(calloop::Error::OtherError(Box::new(e))))?;

    conn.display().get_registry(&qh, ());

    // Driving through calloop directly keeps the queue owned by the WaylandSource.
    let mut state = OutputProbeState::new();
    let deadline = Instant::now() + duration;
    let mut initial: Option<OutputLayout> = None;
    let mut last_dirty = 0u64;
    let mut updates = Vec::new();

    // Kick an initial sync so we get initial output events immediately.
    event_loop
        .dispatch(Some(Duration::from_millis(50)), &mut state)
        .map_err(WaylandError::EventLoop)?;

    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        event_loop
            .dispatch(Some(remaining.min(Duration::from_millis(100))), &mut state)
            .map_err(WaylandError::EventLoop)?;

        if state.dirty_count != last_dirty {
            last_dirty = state.dirty_count;
            let current = state.layout();
            if initial.is_none() && !current.outputs().is_empty() {
                initial = Some(current);
            } else if let Some(prev) = updates.last().or(initial.as_ref()) {
                if prev.outputs() != current.outputs() {
                    updates.push(current);
                }
            }
        }
    }

    // Final drain in case an event landed right before deadline.
    let _ = event_loop.dispatch(Some(Duration::from_millis(5)), &mut state);
    if state.dirty_count != last_dirty {
        let current = state.layout();
        if initial.is_none() && !current.outputs().is_empty() {
            initial = Some(current);
        } else if let Some(prev) = updates.last().or(initial.as_ref()) {
            if prev.outputs() != current.outputs() {
                updates.push(current);
            }
        }
    }

    let initial = initial.unwrap_or_else(|| state.layout());
    Ok(WatchReport { initial, updates })
}

/// What `--dry-run` found: whether a session could start on this compositor right now.
#[derive(Debug, Clone)]
pub struct DryRun {
    /// Required protocols the compositor does not advertise.
    pub missing: Vec<&'static str>,
    /// Whether `wp_fractional_scale_manager_v1` is available. Without it, only integer scales
    /// render pixel-exact.
    pub fractional_scale: bool,
    /// Whether the virtual pointer manager is v2, so a pointer can be bound to one output.
    pub per_output_pointer: bool,
    pub layout: OutputLayout,
}

impl DryRun {
    pub fn can_run(&self) -> bool {
        self.missing.is_empty() && !self.layout.outputs().is_empty()
    }
}

/// The protocols a session is built on. The virtual pointer is not needed for `--print-only`.
const REQUIRED: [&str; 7] = [
    "wl_compositor",
    "wl_shm",
    "wl_seat",
    "zxdg_output_manager_v1",
    "zwlr_layer_shell_v1",
    "wp_viewporter",
    "zwlr_virtual_pointer_manager_v1",
];

/// Check, without showing anything, whether a session could start: protocols and outputs.
pub fn dry_run(print_only: bool) -> Result<DryRun, WaylandError> {
    let globals = fetch_globals()?;
    let needed = |name: &str| !(print_only && name == "zwlr_virtual_pointer_manager_v1");
    let missing = REQUIRED
        .into_iter()
        .filter(|name| needed(name) && globals.find(name).is_none())
        .collect();
    Ok(DryRun {
        missing,
        fractional_scale: globals.find("wp_fractional_scale_manager_v1").is_some(),
        per_output_pointer: globals
            .find("zwlr_virtual_pointer_manager_v1")
            .is_some_and(|g| g.version >= 2),
        layout: fetch_outputs()?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn globals_are_sorted_by_interface_then_name() {
        let mut snap = RegistrySnapshot {
            globals: vec![
                GlobalInfo {
                    name: 9,
                    version: 1,
                    interface: "wl_seat".into(),
                },
                GlobalInfo {
                    name: 3,
                    version: 1,
                    interface: "wl_shm".into(),
                },
            ],
        };
        snap.globals
            .sort_by(|a, b| a.interface.cmp(&b.interface).then(a.name.cmp(&b.name)));
        assert_eq!(snap.find("wl_shm").map(|g| g.name), Some(3));
        assert!(snap.find("wp_viewporter").is_none());
    }

    #[test]
    fn dry_run_can_run_only_with_protocols_and_outputs() {
        let ok = DryRun {
            missing: vec![],
            fractional_scale: true,
            per_output_pointer: true,
            layout: OutputLayout::default(),
        };
        assert!(!ok.can_run(), "no outputs");
        let missing = DryRun {
            missing: vec!["wp_viewporter"],
            ..ok.clone()
        };
        assert!(!missing.can_run());
    }
}
