//! End-to-end test driver: runs hintpoint without a person at the keyboard.
//!
//! ```text
//! e2e keys --type "bh" -- hintpoint --print-only   run hintpoint and type through a virtual keyboard
//! e2e target --output HDMI-A-1                     a fullscreen window that prints where it was clicked
//! ```
//!
//! `keys` needs the compositor's `zwp_virtual_keyboard_manager_v1`. `target` is a plain
//! xdg-shell window covering one output, so that a real click can only ever land on it and never
//! on whatever else the desktop has at that spot.
//!
//! ```text
//! cargo build --release --example e2e
//! target/release/examples/e2e target --output HDMI-A-1 &      # prints READY ...
//! target/release/examples/e2e keys --type "bh" -- target/release/hintpoint -o modes=tile,click
//! ```

use std::io::Write;
use std::os::fd::AsFd;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use calloop::EventLoop;
use calloop_wayland_source::WaylandSource;
use clap::Parser;
use memmap2::{MmapMut, MmapOptions};
use wayland_client::protocol::{
    wl_buffer, wl_callback, wl_compositor, wl_keyboard, wl_output, wl_pointer, wl_registry,
    wl_seat, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, WEnum};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};
use wayland_protocols::xdg::xdg_output::zv1::client::{zxdg_output_manager_v1, zxdg_output_v1};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1, zwp_virtual_keyboard_v1,
};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1, zwlr_virtual_pointer_v1,
};

use hintpoint::input::{evdev, qwerty_char_to_evdev};
use hintpoint::layout::{LayoutBuilder, OutputId, OutputState};
use hintpoint::pointer::WarpStrategy;
use hintpoint::wayland::pointer::VirtualPointerController;

#[derive(Parser)]
#[command(name = "e2e", about = "End-to-end test driver for hintpoint")]
enum Cli {
    /// Run hintpoint and type keys through a virtual keyboard. Exits with the code of hintpoint.
    Keys {
        /// Keys to type, separated by spaces: a character, esc, enter, backspace, space,
        /// left, right, up, down, wait<ms> or key<evdev code>.
        #[arg(long = "type", value_name = "KEYS", default_value = "")]
        keys: String,
        /// Time to let hintpoint map its overlays before the first key.
        #[arg(long, value_name = "MS", default_value_t = 600)]
        delay: u64,
        /// Pause after each key.
        #[arg(long, value_name = "MS", default_value_t = 80)]
        key_delay: u64,
        /// How long to wait for hintpoint to exit before killing it.
        #[arg(long, value_name = "MS", default_value_t = 8000)]
        timeout: u64,
        /// Text to feed to hintpoint's stdin (floating regions), one line per region.
        #[arg(long = "feed", value_name = "TEXT", default_value = "")]
        feed: String,
        /// Hintpoint and its arguments.
        #[arg(last = true)]
        hintpoint: Vec<String>,
    },
    /// Type keys into the currently focused surface (drives a hintpoint the caller spawned).
    Tap {
        /// Keys to type, same syntax as for `keys`.
        #[arg(long = "type", value_name = "KEYS", default_value = "")]
        keys: String,
        /// Pause after each key press and release.
        #[arg(long, value_name = "MS", default_value_t = 80)]
        key_delay: u64,
    },
    /// Move the cursor to a global position through a virtual pointer, and optionally click.
    /// Compositors that focus the hovered output place new windows there afterwards.
    Warp {
        /// Global x coordinate.
        x: f64,
        /// Global y coordinate.
        y: f64,
        /// evdev button code to press and release after moving.
        #[arg(long, value_name = "CODE")]
        button: Option<u32>,
    },
    /// Show a fullscreen window and print where it is clicked. Exits with 0 once clicked.
    Target {
        /// Output to cover; the first one when omitted.
        #[arg(long)]
        output: Option<String>,
        /// Give up after this many seconds without a click.
        #[arg(long, default_value_t = 20)]
        seconds: u64,
    },
}

fn main() {
    let code = match Cli::parse() {
        Cli::Keys {
            keys,
            delay,
            key_delay,
            timeout,
            feed,
            hintpoint,
        } => run_keys(&keys, delay, key_delay, timeout, &feed, &hintpoint),
        Cli::Tap { keys, key_delay } => run_tap(&keys, key_delay),
        Cli::Warp { x, y, button } => run_warp(x, y, button),
        Cli::Target { output, seconds } => run_target(output.as_deref(), seconds),
    };
    std::process::exit(code);
}

/// Milliseconds of a monotonic clock, as input events are timestamped.
fn now_millis() -> u32 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u32)
        .unwrap_or(0)
}

// ----- keys -------------------------------------------------------------------

/// One thing to do while hintpoint runs.
enum Step {
    Key(u32),
    Wait(u64),
}

fn parse_keys(keys: &str) -> Result<Vec<Step>, String> {
    keys.split_whitespace()
        .map(|word| {
            Ok(match word {
                "esc" => Step::Key(evdev::KEY_ESC),
                "enter" => Step::Key(evdev::KEY_ENTER),
                "backspace" => Step::Key(evdev::KEY_BACKSPACE),
                "space" => Step::Key(evdev::KEY_SPACE),
                "left" => Step::Key(evdev::KEY_LEFT),
                "right" => Step::Key(evdev::KEY_RIGHT),
                "up" => Step::Key(evdev::KEY_UP),
                "down" => Step::Key(evdev::KEY_DOWN),
                other => match other.strip_prefix("wait") {
                    Some(ms) => Step::Wait(ms.parse().map_err(|_| format!("bad wait '{other}'"))?),
                    None => match other.strip_prefix("key") {
                        Some(code) => {
                            Step::Key(code.parse().map_err(|_| format!("bad key '{other}'"))?)
                        }
                        None => {
                            let [ch] = other.chars().collect::<Vec<char>>()[..] else {
                                return Err(format!("'{other}' is not a single key"));
                            };
                            Step::Key(
                                qwerty_char_to_evdev(ch)
                                    .ok_or_else(|| format!("'{ch}' has no key of its own"))?,
                            )
                        }
                    },
                },
            })
        })
        .collect()
}

#[derive(Default)]
struct Keys {
    manager: Option<zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1>,
    seat: Option<wl_seat::WlSeat>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for Keys {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        else {
            return;
        };
        match interface.as_str() {
            "zwp_virtual_keyboard_manager_v1" => {
                state.manager = Some(registry.bind(name, version.min(1), qh, ()));
            }
            "wl_seat" => state.seat = Some(registry.bind(name, version.min(1), qh, ())),
            _ => {}
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for Keys {
    fn event(
        _: &mut Self,
        _: &wl_seat::WlSeat,
        _: wl_seat::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1, ()> for Keys {
    fn event(
        _: &mut Self,
        _: &zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1,
        _: zwp_virtual_keyboard_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1, ()> for Keys {
    fn event(
        _: &mut Self,
        _: &zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
        _: zwp_virtual_keyboard_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for Keys {
    fn event(
        _: &mut Self,
        _: &wl_callback::WlCallback,
        _: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

/// A US keymap as text, for the virtual keyboard.
fn us_keymap() -> Result<String, String> {
    use xkbcommon::xkb;
    let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
    let keymap = xkb::Keymap::new_from_names(
        &context,
        "evdev",
        "pc105",
        "us",
        "",
        None,
        xkb::KEYMAP_COMPILE_NO_FLAGS,
    )
    .ok_or("the system has no US XKB keymap")?;
    Ok(keymap.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1))
}

/// A private, already unlinked file with the keymap, as the `keymap` request expects.
fn keymap_file(text: &str) -> Result<std::fs::File, String> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|d| !d.is_empty())
        .map_or_else(|| PathBuf::from("/tmp"), PathBuf::from);
    let path = dir.join(format!(".hintpoint-e2e-keymap-{}", std::process::id()));
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .open(&path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let _ = std::fs::remove_file(&path);
    file.write_all(text.as_bytes())
        .map_err(|e| format!("cannot write the keymap: {e}"))?;
    Ok(file)
}

/// The hintpoint binary that was built next to this driver, unless `HINTPOINT_BIN` says otherwise.
fn hintpoint_binary() -> Result<PathBuf, String> {
    if let Some(path) = std::env::var_os("HINTPOINT_BIN") {
        return Ok(PathBuf::from(path));
    }
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    // `target/release/examples/e2e` -> `target/release/hintpoint`.
    let dir = exe
        .parent()
        .and_then(std::path::Path::parent)
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    Ok(dir.join("hintpoint"))
}

fn run_keys(
    keys: &str,
    delay: u64,
    key_delay: u64,
    timeout: u64,
    feed: &str,
    hintpoint_args: &[String],
) -> i32 {
    match try_run_keys(keys, delay, key_delay, timeout, feed, hintpoint_args) {
        Ok(code) => code,
        Err(message) => {
            eprintln!("e2e: {message}");
            125
        }
    }
}

/// A virtual keyboard bound to the compositor: connection, queue, keyboard.
fn open_virtual_keyboard() -> Result<
    (
        Connection,
        wayland_client::EventQueue<Keys>,
        zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
        Keys,
    ),
    String,
> {
    let conn = Connection::connect_to_env().map_err(|e| e.to_string())?;
    let mut queue = conn.new_event_queue::<Keys>();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());
    let mut state = Keys::default();
    queue.roundtrip(&mut state).map_err(|e| e.to_string())?;
    let (Some(manager), Some(seat)) = (state.manager.clone(), state.seat.clone()) else {
        return Err("the compositor has no zwp_virtual_keyboard_manager_v1".to_string());
    };
    let keyboard = manager.create_virtual_keyboard(&seat, &qh, ());
    let keymap = us_keymap()?;
    let file = keymap_file(&keymap)?;
    keyboard.keymap(
        wl_keyboard::KeymapFormat::XkbV1 as u32,
        file.as_fd(),
        keymap.len() as u32,
    );
    keyboard.modifiers(0, 0, 0, 0);
    conn.flush().map_err(|e| e.to_string())?;
    // The compositor attaches the keyboard once it has the keymap.
    let _sync = conn.display().sync(&qh, ());
    queue.roundtrip(&mut state).map_err(|e| e.to_string())?;
    drop(file);
    Ok((conn, queue, keyboard, state))
}

/// Type keys into whatever surface the compositor has focused: for driving a hintpoint
/// process that the caller spawned itself (T7).
fn run_tap(keys: &str, key_delay: u64) -> i32 {
    match try_run_tap(keys, key_delay) {
        Ok(()) => 0,
        Err(message) => {
            eprintln!("e2e: {message}");
            125
        }
    }
}

fn try_run_tap(keys: &str, key_delay: u64) -> Result<(), String> {
    let steps = parse_keys(keys)?;
    let (conn, queue, keyboard, _state) = open_virtual_keyboard()?;
    let mut time = now_millis();
    for step in steps {
        match step {
            Step::Wait(ms) => std::thread::sleep(Duration::from_millis(ms)),
            Step::Key(code) => {
                keyboard.key(time, code, wl_keyboard::KeyState::Pressed as u32);
                conn.flush().map_err(|e| e.to_string())?;
                time = time.saturating_add(12);
                std::thread::sleep(Duration::from_millis(key_delay));
                keyboard.key(time, code, wl_keyboard::KeyState::Released as u32);
                conn.flush().map_err(|e| e.to_string())?;
                time = time.saturating_add(12);
                std::thread::sleep(Duration::from_millis(key_delay));
            }
        }
    }
    // Let the keys drain before the process (and its keyboard) disappears.
    std::thread::sleep(Duration::from_millis(120));
    drop(queue);
    Ok(())
}

fn try_run_keys(
    keys: &str,
    delay: u64,
    key_delay: u64,
    timeout: u64,
    feed: &str,
    hintpoint_args: &[String],
) -> Result<i32, String> {
    let steps = parse_keys(keys)?;
    // A path after `--` names the binary to run; anything else is an argument of the built one.
    let (binary, hintpoint_args) = match hintpoint_args.split_first() {
        Some((first, rest)) if first.contains('/') && std::path::Path::new(first).exists() => {
            (PathBuf::from(first), rest)
        }
        _ => (hintpoint_binary()?, hintpoint_args),
    };

    let (conn, _queue, keyboard, _state) = open_virtual_keyboard()?;

    // -v unless hintpoint's own arguments already asked for it: a duplicate -v is a CLI error.
    let verbose_already = hintpoint_args
        .iter()
        .any(|arg| arg == "-v" || arg == "--verbose");
    let mut child = Command::new(&binary)
        .args(hintpoint_args)
        .args(if verbose_already {
            Vec::<String>::new()
        } else {
            vec!["-v".to_string()]
        })
        // Floating regions arrive on stdin; without them the child must not inherit the
        // driver's stdin.
        .stdin(if feed.is_empty() {
            Stdio::null()
        } else {
            Stdio::piped()
        })
        .spawn()
        .map_err(|e| format!("cannot run {}: {e}", binary.display()))?;
    if !feed.is_empty() {
        let mut stdin = child.stdin.take().expect("piped just above");
        stdin
            .write_all(feed.as_bytes())
            .map_err(|e| format!("cannot feed stdin: {e}"))?;
        drop(stdin); // EOF: hintpoint reads to the end and starts.
    }
    std::thread::sleep(Duration::from_millis(delay));

    // Typing collisions: a keystroke of the user typing while hintpoint holds the grab lands
    // in hintpoint and pollutes the sequence. If hintpoint did not exit shortly after the
    // sequence, resend it, led by backspaces that clear any polluted prefix.
    let mut time = now_millis();
    let send = |keyboard: &zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
                conn: &Connection,
                time: &mut u32,
                code: u32,
                key_delay: u64|
     -> Result<(), String> {
        keyboard.key(*time, code, wl_keyboard::KeyState::Pressed as u32);
        conn.flush().map_err(|e| e.to_string())?;
        *time = time.saturating_add(12);
        std::thread::sleep(Duration::from_millis(key_delay));
        keyboard.key(*time, code, wl_keyboard::KeyState::Released as u32);
        conn.flush().map_err(|e| e.to_string())?;
        *time = time.saturating_add(12);
        std::thread::sleep(Duration::from_millis(key_delay));
        Ok(())
    };
    // Sway (wlroots headless) grants the keyboard focus lazily: the very first press after a
    // virtual keyboard attaches can be swallowed into the focus hand-off (it arrives as an
    // already-pressed key inside wl_keyboard.enter instead of a key event). One harmless
    // backspace shakes the focus awake — it pops an empty prefix, so it changes nothing — and
    // the real sequence starts once the hand-off has settled.
    {
        let mut time = now_millis();
        send(&keyboard, &conn, &mut time, evdev::KEY_BACKSPACE, key_delay)?;
        std::thread::sleep(Duration::from_millis(200));
    }
    'resend: for attempt in 0..3u32 {
        if attempt > 0 {
            for _ in 0..8 {
                send(&keyboard, &conn, &mut time, evdev::KEY_BACKSPACE, key_delay)?;
            }
        }
        for step in &steps {
            // The moment hintpoint is gone, not a single key may be sent: the user's own
            // window has the focus then.
            if let Ok(Some(status)) = child.try_wait() {
                return Ok(status
                    .code()
                    .unwrap_or(if status.success() { 0 } else { 1 }));
            }
            match step {
                Step::Wait(ms) => std::thread::sleep(Duration::from_millis(*ms)),
                Step::Key(code) => send(&keyboard, &conn, &mut time, *code, key_delay)?,
            }
        }
        // Give hintpoint a moment; a live session gets the sequence resent.
        let settle = Instant::now() + Duration::from_millis(2500);
        while Instant::now() < settle {
            if let Ok(Some(status)) = child.try_wait() {
                return Ok(status
                    .code()
                    .unwrap_or(if status.success() { 0 } else { 1 }));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        if attempt == 2 {
            break 'resend;
        }
        eprintln!("e2e: hintpoint is still running; resending the sequence");
    }

    let deadline = Instant::now() + Duration::from_millis(timeout);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return Ok(status
                    .code()
                    .unwrap_or(if status.success() { 0 } else { 1 }));
            }
            Ok(None) => {}
            Err(e) => return Err(format!("cannot wait for hintpoint: {e}")),
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!(
                "hintpoint did not exit within {timeout} ms and was killed"
            ));
        }
        std::thread::sleep(Duration::from_millis(15));
    }
}

// ----- warp -------------------------------------------------------------------

/// State for the `warp` subcommand: everything needed to drive the cursor.
#[derive(Default)]
struct WarpState {
    manager: Option<(
        zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1,
        u32,
    )>,
    seat: Option<wl_seat::WlSeat>,
    xdg_output_mgr: Option<zxdg_output_manager_v1::ZxdgOutputManagerV1>,
    outputs: Vec<(wl_output::WlOutput, OutputState)>,
}

impl WarpState {
    fn ready(&self) -> bool {
        self.manager.is_some()
            && self.seat.is_some()
            && !self.outputs.is_empty()
            && self.outputs.iter().all(|(_, s)| s.is_ready())
    }

    fn proxies(&self) -> std::collections::HashMap<OutputId, wl_output::WlOutput> {
        self.outputs
            .iter()
            .map(|(p, s)| (s.id, p.clone()))
            .collect()
    }

    fn layout(&self) -> hintpoint::layout::OutputLayout {
        let mut builder = LayoutBuilder::new();
        for (_, state) in &self.outputs {
            *builder.insert(state.id) = state.clone();
        }
        builder.snapshot()
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for WarpState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        else {
            return;
        };
        match interface.as_str() {
            "wl_seat" => state.seat = Some(registry.bind(name, version.min(9), qh, ())),
            "zwlr_virtual_pointer_manager_v1" => {
                let version = version.min(2);
                let manager = registry.bind(name, version, qh, ());
                state.manager = Some((manager, version));
            }
            "zxdg_output_manager_v1" => {
                let mgr = registry.bind::<zxdg_output_manager_v1::ZxdgOutputManagerV1, _, _>(
                    name,
                    version.min(3),
                    qh,
                    (),
                );
                for (wl_output, output_state) in &state.outputs {
                    let _xdg = mgr.get_xdg_output(wl_output, qh, output_state.id);
                }
                state.xdg_output_mgr = Some(mgr);
            }
            "wl_output" => {
                let id = OutputId(name);
                let wl_output =
                    registry.bind::<wl_output::WlOutput, OutputId, _>(name, version.min(4), qh, id);
                state.outputs.push((wl_output, OutputState::new(id)));
                // The manager may already be bound; outputs usually arrive after it.
                if let Some(mgr) = &state.xdg_output_mgr {
                    let _xdg = mgr.get_xdg_output(&state.outputs.last().unwrap().0, qh, id);
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for WarpState {
    fn event(
        _: &mut Self,
        _: &wl_callback::WlCallback,
        _: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for WarpState {
    fn event(
        _: &mut Self,
        _: &wl_seat::WlSeat,
        _: wl_seat::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1, ()> for WarpState {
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

impl Dispatch<zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1, ()> for WarpState {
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

impl Dispatch<zxdg_output_manager_v1::ZxdgOutputManagerV1, ()> for WarpState {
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

impl Dispatch<zxdg_output_v1::ZxdgOutputV1, OutputId> for WarpState {
    fn event(
        state: &mut Self,
        _: &zxdg_output_v1::ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        id: &OutputId,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some((_, tracked)) = state.outputs.iter_mut().find(|(_, s)| s.id == *id) else {
            return;
        };
        use zxdg_output_v1::Event as E;
        match event {
            E::LogicalPosition { x, y } => tracked.logical_position = Some((x, y)),
            E::LogicalSize { width, height } => tracked.logical_size = Some((width, height)),
            E::Name { name } if tracked.name.is_none() => {
                tracked.name = Some(name);
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_output::WlOutput, OutputId> for WarpState {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        id: &OutputId,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some((_, tracked)) = state.outputs.iter_mut().find(|(_, s)| s.id == *id) else {
            return;
        };
        use wl_output::Event as E;
        match event {
            E::Geometry {
                x, y, transform, ..
            } => {
                tracked.wl_geometry_position = Some((x, y));
                if let WEnum::Value(t) = transform {
                    tracked.transform_raw = t as u32;
                }
            }
            E::Mode {
                flags,
                width,
                height,
                ..
            } => {
                if matches!(flags, WEnum::Value(f) if f.contains(wl_output::Mode::Current)) {
                    tracked.physical_size = Some((width, height));
                }
            }
            E::Scale { factor } => tracked.integer_scale = factor.max(1),
            E::Name { name } => tracked.name = Some(name),
            E::Description { description } => tracked.description = Some(description),
            _ => {}
        }
    }
}

/// Move the cursor (and optionally click) through hintpoint's own controller.
fn run_warp(x: f64, y: f64, button: Option<u32>) -> i32 {
    match try_run_warp(x, y, button) {
        Ok(()) => 0,
        Err(message) => {
            eprintln!("e2e: {message}");
            125
        }
    }
}

fn try_run_warp(x: f64, y: f64, button: Option<u32>) -> Result<(), String> {
    let conn = Connection::connect_to_env().map_err(|e| e.to_string())?;
    let mut queue = conn.new_event_queue();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());
    let mut state = WarpState::default();
    queue.roundtrip(&mut state).map_err(|e| e.to_string())?;
    // A second roundtrip delivers the wl_output and xdg_output events.
    queue.roundtrip(&mut state).map_err(|e| e.to_string())?;
    queue.roundtrip(&mut state).map_err(|e| e.to_string())?;
    if !state.ready() {
        return Err("outputs or the virtual pointer manager are not ready".to_string());
    }

    let layout = state.layout();
    let Some(output) = layout
        .output_at(x, y)
        .or_else(|| layout.nearest_output(x, y))
    else {
        return Err("the compositor advertised no outputs".to_string());
    };
    let (manager, version) = state.manager.clone().expect("checked in ready()");
    let seat = state.seat.clone().expect("checked in ready()");
    let mut controller = VirtualPointerController::new(conn.clone(), manager, version, seat);
    let time = now_millis();
    let receipt = controller.warp(
        WarpStrategy::PerOutput,
        time,
        &layout,
        (x, y),
        &state.proxies(),
        &qh,
    )?;
    println!(
        "WARPED to ({:.1},{:.1}) on {} via {}",
        receipt.target_gl.0, receipt.target_gl.1, output.name, receipt.strategy
    );
    if let Some(button) = button {
        controller.click(button, time.saturating_add(10), &qh);
        println!("CLICKED button={button}");
    }
    let _sync = conn.display().sync(&qh, ());
    queue.roundtrip(&mut state).map_err(|e| e.to_string())?;
    Ok(())
}

// ----- target -----------------------------------------------------------------

/// One output of the compositor.
struct TrackedOutput {
    wl_output: wl_output::WlOutput,
    name: Option<String>,
    scale: i32,
}

/// A fullscreen window that reports clicks.
struct Target {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    wm_base: Option<xdg_wm_base::XdgWmBase>,
    seat: Option<wl_seat::WlSeat>,
    xdg_output_mgr: Option<zxdg_output_manager_v1::ZxdgOutputManagerV1>,
    outputs: Vec<TrackedOutput>,
    /// Index in `outputs` of the output to cover.
    chosen: Option<usize>,
    /// Global logical position and logical size of the chosen output.
    position: Option<(i32, i32)>,
    logical_size: Option<(i32, i32)>,
    surface: Option<wl_surface::WlSurface>,
    xdg_surface: Option<xdg_surface::XdgSurface>,
    configure_serial: Option<u32>,
    /// Size configured by the compositor for the fullscreen window.
    configured: Option<(i32, i32)>,
    pointer: Option<wl_pointer::WlPointer>,
    pointer_pos: (f64, f64),
    /// The mapped buffer, kept alive until exit.
    mapping: Option<MmapMut>,
    pressed: bool,
    done: bool,
}

impl Target {
    fn new() -> Self {
        Self {
            compositor: None,
            shm: None,
            wm_base: None,
            seat: None,
            xdg_output_mgr: None,
            outputs: Vec::new(),
            chosen: None,
            position: None,
            logical_size: None,
            surface: None,
            xdg_surface: None,
            configure_serial: None,
            configured: None,
            pointer: None,
            pointer_pos: (0.0, 0.0),
            mapping: None,
            pressed: false,
            done: false,
        }
    }

    fn globals_ready(&self) -> bool {
        self.compositor.is_some()
            && self.shm.is_some()
            && self.wm_base.is_some()
            && self.seat.is_some()
            && !self.outputs.is_empty()
            && self.outputs.iter().any(|o| o.name.is_some())
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for Target {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        else {
            return;
        };
        match interface.as_str() {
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
            "xdg_wm_base" => {
                state.wm_base = Some(registry.bind::<xdg_wm_base::XdgWmBase, _, _>(
                    name,
                    version.min(6),
                    qh,
                    (),
                ));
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
            }
            "wl_output" => {
                let index = state.outputs.len();
                let wl_output =
                    registry.bind::<wl_output::WlOutput, usize, _>(name, version.min(4), qh, index);
                state.outputs.push(TrackedOutput {
                    wl_output,
                    name: None,
                    scale: 1,
                });
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_output::WlOutput, usize> for Target {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        index: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(output) = state.outputs.get_mut(*index) else {
            return;
        };
        match event {
            wl_output::Event::Name { name } => output.name = Some(name),
            wl_output::Event::Scale { factor } => output.scale = factor.max(1),
            _ => {}
        }
    }
}

impl Dispatch<zxdg_output_manager_v1::ZxdgOutputManagerV1, ()> for Target {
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

impl Dispatch<zxdg_output_v1::ZxdgOutputV1, ()> for Target {
    fn event(
        state: &mut Self,
        _: &zxdg_output_v1::ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } => state.position = Some((x, y)),
            zxdg_output_v1::Event::LogicalSize { width, height } => {
                state.logical_size = Some((width, height))
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_compositor::WlCompositor, ()> for Target {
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

impl Dispatch<wl_shm::WlShm, ()> for Target {
    fn event(
        _: &mut Self,
        _: &wl_shm::WlShm,
        _: wl_shm::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_shm_pool::WlShmPool, ()> for Target {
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

impl Dispatch<wl_buffer::WlBuffer, ()> for Target {
    fn event(
        _: &mut Self,
        _: &wl_buffer::WlBuffer,
        _: wl_buffer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_surface::WlSurface, ()> for Target {
    fn event(
        state: &mut Self,
        _: &wl_surface::WlSurface,
        event: wl_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_surface::Event::Enter { output } = event {
            let name = state
                .outputs
                .iter()
                .find(|o| o.wl_output.id() == output.id())
                .and_then(|o| o.name.as_deref())
                .unwrap_or("?");
            eprintln!("e2e-target: surface entered output {name}");
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for Target {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities { capabilities } = event {
            if matches!(capabilities, WEnum::Value(c) if c.contains(wl_seat::Capability::Pointer))
                && state.pointer.is_none()
            {
                state.pointer = Some(seat.get_pointer(qh, ()));
            }
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for Target {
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
            E::Enter {
                surface_x,
                surface_y,
                ..
            } => {
                eprintln!("e2e-target: pointer enter ({surface_x:.1},{surface_y:.1})");
                state.pointer_pos = (surface_x, surface_y);
            }
            E::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                eprintln!("e2e-target: pointer motion ({surface_x:.1},{surface_y:.1})");
                state.pointer_pos = (surface_x, surface_y);
            }
            E::Leave { .. } => {
                eprintln!("e2e-target: pointer leave");
            }
            E::Button {
                button,
                state: button_state,
                time,
                ..
            } => {
                let pressed = button_state == WEnum::Value(wl_pointer::ButtonState::Pressed);
                let (sx, sy) = state.pointer_pos;
                // Global coordinates are only meaningful while the window covers its output.
                let (gx, gy) = match state.position {
                    Some((x, y)) => (f64::from(x) + sx, f64::from(y) + sy),
                    None => (sx, sy),
                };
                let what = if pressed { "PRESS" } else { "RELEASE" };
                println!(
                    "{what} button={button} local=({sx:.1},{sy:.1}) global=({gx:.1},{gy:.1}) time={time}"
                );
                let _ = std::io::stdout().flush();
                if state.pressed && !pressed {
                    state.done = true;
                }
                state.pressed = pressed;
            }
            _ => {}
        }
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for Target {
    fn event(
        _: &mut Self,
        wm_base: &xdg_wm_base::XdgWmBase,
        event: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // A compositor that pings expects a pong, or it may close the window.
        if let xdg_wm_base::Event::Ping { serial } = event {
            wm_base.pong(serial);
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, ()> for Target {
    fn event(
        state: &mut Self,
        _: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            state.configure_serial = Some(serial);
        }
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, ()> for Target {
    fn event(
        state: &mut Self,
        _: &xdg_toplevel::XdgToplevel,
        event: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            xdg_toplevel::Event::Configure { width, height, .. } => {
                if width > 0 && height > 0 {
                    state.configured = Some((width, height));
                }
            }
            xdg_toplevel::Event::Close => state.done = true,
            _ => {}
        }
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for Target {
    fn event(
        _: &mut Self,
        _: &wl_callback::WlCallback,
        _: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

/// Dispatch until `ready` holds or the time is up.
fn pump(
    event_loop: &mut EventLoop<Target>,
    state: &mut Target,
    limit: Duration,
    ready: impl Fn(&Target) -> bool,
) -> Result<bool, String> {
    let deadline = Instant::now() + limit;
    while !ready(state) {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(false);
        }
        event_loop
            .dispatch(Some(left.min(Duration::from_millis(20))), state)
            .map_err(|e| e.to_string())?;
    }
    Ok(true)
}

fn run_target(want: Option<&str>, seconds: u64) -> i32 {
    match try_run_target(want, seconds) {
        Ok(()) => 0,
        Err(message) => {
            eprintln!("e2e: {message}");
            125
        }
    }
}

fn try_run_target(want: Option<&str>, seconds: u64) -> Result<(), String> {
    let conn = Connection::connect_to_env().map_err(|e| e.to_string())?;
    let queue = conn.new_event_queue();
    let qh = queue.handle();
    let mut event_loop = EventLoop::<Target>::try_new().map_err(|e| e.to_string())?;
    WaylandSource::new(conn.clone(), queue)
        .insert(event_loop.handle())
        .map_err(|e| e.to_string())?;
    let mut state = Target::new();
    conn.display().get_registry(&qh, ());

    // Every output reports its name before the window is placed.
    if !pump(
        &mut event_loop,
        &mut state,
        Duration::from_secs(3),
        Target::globals_ready,
    )? {
        return Err("the compositor did not advertise the needed globals and outputs".to_string());
    }
    let chosen = match want {
        Some(name) => state
            .outputs
            .iter()
            .position(|o| o.name.as_deref() == Some(name))
            .ok_or_else(|| format!("no output named '{name}'"))?,
        None => 0,
    };
    state.chosen = Some(chosen);
    let wl_output = state.outputs[chosen].wl_output.clone();
    let scale = state.outputs[chosen].scale;
    // Where the output lies globally, to report clicks in the same coordinates hintpoint uses.
    if let Some(manager) = state.xdg_output_mgr.clone() {
        let _xdg_output = manager.get_xdg_output(&wl_output, &qh, ());
        pump(
            &mut event_loop,
            &mut state,
            Duration::from_millis(800),
            |s| s.logical_size.is_some(),
        )?;
    }
    let logical = state.logical_size.unwrap_or((1920, 1080));
    let (ox, oy) = state.position.unwrap_or((0, 0));

    // A fullscreen window on the chosen output.
    let surface = state
        .compositor
        .clone()
        .ok_or("wl_compositor is missing")?
        .create_surface(&qh, ());
    let xdg_surface = state
        .wm_base
        .clone()
        .ok_or("xdg_wm_base is missing")?
        .get_xdg_surface(&surface, &qh, ());
    let toplevel = xdg_surface.get_toplevel(&qh, ());
    toplevel.set_title("hintpoint e2e target".to_string());
    toplevel.set_app_id("hintpoint.e2e.target".to_string());
    toplevel.set_fullscreen(Some(&wl_output));
    surface.commit();
    conn.flush().map_err(|e| e.to_string())?;
    state.surface = Some(surface.clone());
    state.xdg_surface = Some(xdg_surface.clone());

    if !pump(&mut event_loop, &mut state, Duration::from_secs(3), |s| {
        s.configure_serial.is_some()
    })? {
        return Err("the compositor never configured the window".to_string());
    }
    xdg_surface.ack_configure(state.configure_serial.expect("checked just above"));

    // One solid buffer. The compositor's size wins; the logical size is the fallback.
    let (lw, lh) = state.configured.unwrap_or(logical);
    let (bw, bh) = (lw * scale.max(1), lh * scale.max(1));
    let file = keymap_file("")?;
    file.set_len(u64::from(bw as u32) * u64::from(bh as u32) * 4)
        .map_err(|e| e.to_string())?;
    let pool = state.shm.clone().ok_or("wl_shm is missing")?.create_pool(
        file.as_fd(),
        bw * bh * 4,
        &qh,
        (),
    );
    let buffer = pool.create_buffer(0, bw, bh, bw * 4, wl_shm::Format::Argb8888, &qh, ());
    pool.destroy();
    // SAFETY: a private unlinked file of exactly this length; no one else maps it.
    let mut mapping = unsafe {
        MmapOptions::new()
            .len(bw as usize * bh as usize * 4)
            .map_mut(&file)
    }
    .map_err(|e| e.to_string())?;
    paint(&mut mapping, bw.unsigned_abs(), bh.unsigned_abs());
    state.mapping = Some(mapping);
    surface.attach(Some(&buffer), 0, 0);
    surface.set_buffer_scale(scale.max(1));
    surface.commit();
    conn.flush().map_err(|e| e.to_string())?;
    println!(
        "READY output={} logical={}x{}+{}+{} buffer={}x{}",
        state.outputs[chosen]
            .name
            .clone()
            .unwrap_or_else(|| "?".to_string()),
        lw,
        lh,
        ox,
        oy,
        bw,
        bh
    );
    let _ = std::io::stdout().flush();

    let clicked = pump(
        &mut event_loop,
        &mut state,
        Duration::from_secs(seconds),
        |s| s.done,
    )?;
    if !clicked {
        println!("TIMEOUT no click within {seconds} s");
        let _ = std::io::stdout().flush();
        std::process::exit(3);
    }
    // Let the compositor process the last requests; then the window goes away.
    std::thread::sleep(Duration::from_millis(60));
    Ok(())
}

/// Dark green with a light border, as ARGB8888.
fn paint(mapping: &mut MmapMut, width: u32, height: u32) {
    const FILL: u32 = 0xff_18_58_18;
    const BORDER: u32 = 0xff_e0_e0_e0;
    let bytes = &mut mapping[..];
    for y in 0..height {
        for x in 0..width {
            let border = x < 6 || y < 6 || x + 6 >= width || y + 6 >= height;
            let color = if border { BORDER } else { FILL }.to_le_bytes();
            let i = ((y * width + x) * 4) as usize;
            bytes[i..i + 4].copy_from_slice(&color);
        }
    }
}
