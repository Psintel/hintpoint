//! Process exit codes. A successful click and a cancellation are both `0`; every other code
//! means nothing was clicked.

/// The session ended as the user intended: a click was made, the target was printed, or the
/// selection was cancelled (unless `general.cancellation_status_code` says otherwise).
pub const OK: i32 = 0;
/// The configuration is invalid, names an unknown output, or uses an unimplemented mode.
pub const CONFIG: i32 = 2;
/// The compositor lacks a protocol the session needs.
pub const NO_PROTOCOLS: i32 = 3;
/// The cursor could not be moved to the target; nothing was clicked.
pub const WARP_FAILED: i32 = 4;
/// The Wayland connection failed or the compositor never mapped the overlays.
pub const WAYLAND: i32 = 5;
