//! `hintpoint-active-window` — the active window's geometry, for floating mode (spec §6, M3.2).
//!
//! Prints the active window as `WxH+X+Y` in global logical coordinates, ready to pipe into
//! hintpoint:
//!
//! ```text
//! hintpoint-active-window | hintpoint -o general.modes=floating,click
//! ```
//!
//! `--json` prints the same as a JSON object instead. Backends are chosen by environment, in
//! order: `SWAYSOCK` (sway's IPC), then `HYPRLAND_INSTANCE_SIGNATURE` (the Hyprland socket,
//! which rhine also implements). Without either, this binary cannot know which window is
//! active: identifying windows through ext-foreign-toplevel-list gives titles but no geometry.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::process::ExitCode;

/// The active window, in global logical coordinates.
struct Window {
    x: i64,
    y: i64,
    width: i64,
    height: i64,
    title: String,
    class: String,
}

impl Window {
    /// The `WxH+X+Y` line floating mode reads.
    fn region_line(&self) -> String {
        format!("{}x{}+{}+{}", self.width, self.height, self.x, self.y)
    }

    fn json(&self) -> String {
        format!(
            "{{\"x\":{},\"y\":{},\"width\":{},\"height\":{},\"title\":{},\"class\":{}}}",
            self.x,
            self.y,
            self.width,
            self.height,
            quote(&self.title),
            quote(&self.class)
        )
    }
}

/// A JSON string with quotes and escapes.
fn quote(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn main() -> ExitCode {
    let json = std::env::args().any(|arg| arg == "--json");
    match active_window() {
        Ok(window) => {
            if window.width <= 0 || window.height <= 0 {
                eprintln!(
                    "hintpoint-active-window: the active window '{}' has no area",
                    window.title
                );
                return ExitCode::from(1);
            }
            println!(
                "{}",
                if json {
                    window.json()
                } else {
                    window.region_line()
                }
            );
            ExitCode::SUCCESS
        }
        Err(message) => {
            eprintln!("hintpoint-active-window: {message}");
            ExitCode::from(1)
        }
    }
}

fn active_window() -> Result<Window, String> {
    if let Some(socket) = std::env::var_os("SWAYSOCK") {
        return sway_window(socket.as_bytes());
    }
    if let Some(signature) = std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE") {
        return hyprland_window(&signature.to_string_lossy());
    }
    Err(
        "neither SWAYSOCK nor HYPRLAND_INSTANCE_SIGNATURE is set; this helper supports sway and \
         Hyprland (and compositors that speak their IPC, like rhine)"
            .to_string(),
    )
}

// ----- Hyprland IPC (also spoken by rhine) ------------------------------------

/// Ask `j/activewindow` over Hyprland's command socket.
fn hyprland_window(signature: &str) -> Result<Window, String> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").ok_or("XDG_RUNTIME_DIR is not set")?;
    let path = std::path::Path::new(&runtime)
        .join("hypr")
        .join(signature)
        .join(".socket.sock");
    let mut stream = UnixStream::connect(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    stream
        .write_all(b"j/activewindow")
        .map_err(|e| format!("{}: {e}", path.display()))?;
    stream.flush().ok();
    let reply = read_to_end(&mut stream)?;
    let value: serde_json::Value = serde_json::from_slice(&reply)
        .map_err(|e| format!("the compositor's answer is not JSON: {e}"))?;
    window_from_json(&value, "activewindow")
}

/// The fields Hyprland and rhine put into their window objects.
fn window_from_json(value: &serde_json::Value, source: &str) -> Result<Window, String> {
    let get = |name: &str| {
        value
            .get(name)
            .ok_or(format!("{source}: no '{name}' field"))
    };
    let at = get("at")?
        .as_array()
        .ok_or(format!("{source}: 'at' is not a list"))?;
    let size = get("size")?
        .as_array()
        .ok_or(format!("{source}: 'size' is not a list"))?;
    if at.len() < 2 || size.len() < 2 {
        return Err(format!("{source}: 'at' and 'size' need two numbers each"));
    }
    let int_at = |item: &serde_json::Value| {
        item.as_i64()
            .ok_or_else(|| format!("{source}: 'at' holds a non-number"))
    };
    let int_size = |item: &serde_json::Value| {
        item.as_i64()
            .ok_or_else(|| format!("{source}: 'size' holds a non-number"))
    };
    let text = |name: &str| -> Result<String, String> {
        Ok(get(name)?.as_str().unwrap_or_default().to_string())
    };
    if value.get("mapped").and_then(serde_json::Value::as_bool) == Some(false) {
        return Err("the active window is not mapped".to_string());
    }
    Ok(Window {
        x: int_at(&at[0])?,
        y: int_at(&at[1])?,
        width: int_size(&size[0])?,
        height: int_size(&size[1])?,
        title: text("title")?,
        class: text("class")?,
    })
}

// ----- sway IPC ----------------------------------------------------------------

/// The two magic bytes words of the i3/sway IPC protocol.
const IPC_MAGIC: &[u8] = b"i3-ipc";
/// `GET_TREE` in sway's IPC message type numbering.
const IPC_GET_TREE: u32 = 4;

fn sway_window(socket: &[u8]) -> Result<Window, String> {
    use std::os::unix::net::UnixStream;
    let mut stream = UnixStream::connect(std::path::PathBuf::from(std::ffi::OsStr::from_bytes(
        socket,
    )))
    .map_err(|e| format!("SWAYSOCK: {e}"))?;
    // Request: magic, u32 length (0), u32 type, no payload.
    let mut request = Vec::with_capacity(IPC_MAGIC.len() + 8);
    request.extend_from_slice(IPC_MAGIC);
    request.extend_from_slice(&0u32.to_ne_bytes());
    request.extend_from_slice(&IPC_GET_TREE.to_ne_bytes());
    stream
        .write_all(&request)
        .map_err(|e| format!("SWAYSOCK: {e}"))?;
    let reply = read_to_end(&mut stream)?;
    let framed = parse_ipc_frame(&reply).ok_or("SWAYSOCK: the reply is not an i3-ipc frame")?;
    let tree: serde_json::Value = serde_json::from_slice(framed)
        .map_err(|e| format!("SWAYSOCK: the reply is not JSON: {e}"))?;
    let node = find_focused(&tree).ok_or("no focused window in the sway tree")?;
    let rect = node
        .get("rect")
        .ok_or("the focused sway node has no rect")?;
    let num = |name: &str| -> Result<i64, String> {
        rect.get(name)
            .and_then(serde_json::Value::as_i64)
            .ok_or_else(|| format!("the focused sway node's rect has no numeric '{name}'"))
    };
    Ok(Window {
        x: num("x")?,
        y: num("y")?,
        width: num("width")?,
        height: num("height")?,
        title: node
            .get("name")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_string(),
        class: node
            .get("app_id")
            .or_else(|| node.get("window_properties.class"))
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
    })
}

/// Read the magic, the u32 payload length, the u32 type, then the payload.
fn parse_ipc_frame(reply: &[u8]) -> Option<&[u8]> {
    if reply.len() < IPC_MAGIC.len() + 8 || &reply[..IPC_MAGIC.len()] != IPC_MAGIC {
        return None;
    }
    let len = u32::from_ne_bytes(
        reply[IPC_MAGIC.len()..IPC_MAGIC.len() + 4]
            .try_into()
            .ok()?,
    ) as usize;
    let start = IPC_MAGIC.len() + 8;
    reply.get(start..start + len)
}

/// Depth-first search for the node with `focused: true`.
fn find_focused(node: &serde_json::Value) -> Option<&serde_json::Value> {
    if node.get("focused").and_then(serde_json::Value::as_bool) == Some(true) {
        return Some(node);
    }
    for key in ["nodes", "floating_nodes"] {
        if let Some(children) = node.get(key).and_then(serde_json::Value::as_array) {
            for child in children {
                if let Some(found) = find_focused(child) {
                    return Some(found);
                }
            }
        }
    }
    None
}

fn read_to_end(stream: &mut UnixStream) -> Result<Vec<u8>, String> {
    let mut reply = Vec::new();
    stream
        .read_to_end(&mut reply)
        .map_err(|e| format!("cannot read the reply: {e}"))?;
    Ok(reply)
}

// `OsStr::from_bytes` is unix-only; the whole binary is.
use std::os::unix::ffi::OsStrExt;
