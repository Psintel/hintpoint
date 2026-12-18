//! Compositor IPC for region detection (spec §5, M4): where the compositor tells us the
//! windows directly, that beats pixel archaeology. The Hyprland command socket is the common
//! dialect — Hyprland speaks it, and rhine implements it too.

use crate::region::Rect;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;

/// One mapped window, in global logical coordinates.
#[derive(Debug, Clone)]
pub struct ClientWindow {
    pub rect: Rect,
    pub title: String,
    pub class: String,
}

/// Every mapped, visible window the compositor reports, in compositor order.
///
/// Speaks the Hyprland command socket, which rhine implements as well: reads
/// `$XDG_RUNTIME_DIR/hypr/$HYPRLAND_INSTANCE_SIGNATURE/.socket.sock` and asks for `j/clients`.
pub fn hyprland_client_windows() -> Result<Vec<ClientWindow>, String> {
    let signature = std::env::var("HYPRLAND_INSTANCE_SIGNATURE")
        .map_err(|_| "HYPRLAND_INSTANCE_SIGNATURE is not set".to_string())?;
    let runtime = std::env::var("XDG_RUNTIME_DIR").map_err(|_| "XDG_RUNTIME_DIR is not set")?;
    let path = std::path::Path::new(&runtime)
        .join("hypr")
        .join(&signature)
        .join(".socket.sock");
    let mut stream = UnixStream::connect(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    stream
        .write_all(b"j/clients")
        .map_err(|e| format!("{}: {e}", path.display()))?;
    stream.flush().ok();
    let mut reply = Vec::new();
    stream
        .read_to_end(&mut reply)
        .map_err(|e| format!("cannot read the reply: {e}"))?;
    let value: serde_json::Value =
        serde_json::from_slice(&reply).map_err(|e| format!("not JSON: {e}"))?;
    let clients = value
        .as_array()
        .ok_or_else(|| "the reply is not a list of clients".to_string())?;

    let mut windows = Vec::new();
    for client in clients {
        let mapped = client.get("mapped").and_then(serde_json::Value::as_bool);
        let hidden = client.get("hidden").and_then(serde_json::Value::as_bool);
        if mapped != Some(true) || hidden == Some(true) {
            continue;
        }
        let at = client
            .get("at")
            .and_then(serde_json::Value::as_array)
            .ok_or("a client has no 'at'")?;
        let size = client
            .get("size")
            .and_then(serde_json::Value::as_array)
            .ok_or("a client has no 'size'")?;
        if at.len() < 2 || size.len() < 2 {
            continue;
        }
        let (x, y) = (at[0].as_f64().unwrap_or(0.0), at[1].as_f64().unwrap_or(0.0));
        let (w, h) = (
            size[0].as_f64().unwrap_or(0.0),
            size[1].as_f64().unwrap_or(0.0),
        );
        if w <= 1.0 || h <= 1.0 {
            continue;
        }
        windows.push(ClientWindow {
            rect: Rect::new(x, y, w, h),
            title: client
                .get("title")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_string(),
            class: client
                .get("class")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_string(),
        });
    }
    Ok(windows)
}

/// Restrict windows to those whose center lies inside `scope` (any output's rect).
pub fn windows_in_scope(
    windows: Vec<ClientWindow>,
    scope: &crate::region::SelectionSpace,
) -> Vec<ClientWindow> {
    windows
        .into_iter()
        .filter(|w| {
            let (cx, cy) = w.rect.center();
            scope.contains(cx, cy)
        })
        .collect()
}
