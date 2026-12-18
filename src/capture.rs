//! Screen capture through `zwlr_screencopy_v1` (spec §5, M4.1): one frame of one output into
//! shared memory, for the region detector to chew on.
//!
//! The capture blocks the caller for up to `timeout` on its own Wayland queue, so it is meant
//! to run before the session's overlays go up (or from the `--detect-regions` diagnostic).

use std::os::fd::AsFd;
use std::time::{Duration, Instant};

use wayland_client::protocol::{wl_buffer, wl_output, wl_registry, wl_shm, wl_shm_pool};
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum};
use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1, zwlr_screencopy_manager_v1,
};

/// One captured output frame, in the output's buffer pixel coordinates.
#[derive(Debug, Clone)]
pub struct CapturedFrame {
    pub width: u32,
    pub height: u32,
    /// Bytes per row as the compositor laid the frame out.
    pub stride: u32,
    /// `ARGB8888`/`XRGB8888` bytes, row-major, padded to `stride`.
    pub pixels: Vec<u8>,
    /// True when the bytes are stored R-first (`Xbgr8888`/`Abgr8888`), false for the
    /// `Xrgb8888`/`Argb8888` B-first order.
    pub rgb_first: bool,
}

impl CapturedFrame {
    /// The 32-bit pixel at buffer coordinates, normalized to `[r, g, b]`.
    pub fn rgb(&self, x: u32, y: u32) -> [u8; 3] {
        let row = (y * self.stride) as usize;
        let px = &self.pixels[row + (x * 4) as usize..row + (x * 4 + 4) as usize];
        if self.rgb_first {
            [px[0], px[1], px[2]]
        } else {
            [px[2], px[1], px[0]]
        }
    }
}

#[derive(Default)]
struct CaptureState {
    shm: Option<wl_shm::WlShm>,
    manager: Option<zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1>,
    /// (width, height, stride, shm format, rgb-first) of the first offer we can serve.
    shape: Option<(u32, u32, u32, wl_shm::Format, bool)>,
    /// Set by the frame's `ready` event: the copy is complete.
    ready: bool,
    failed: bool,
}

impl Dispatch<wl_registry::WlRegistry, ()> for CaptureState {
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
            "wl_shm" => state.shm = Some(registry.bind(name, version.min(1), qh, ())),
            "zwlr_screencopy_manager_v1" => {
                state.manager = Some(registry.bind(name, version.min(1), qh, ()));
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_shm::WlShm, ()> for CaptureState {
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

impl Dispatch<wl_shm_pool::WlShmPool, ()> for CaptureState {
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

impl Dispatch<wl_buffer::WlBuffer, ()> for CaptureState {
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

impl Dispatch<zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1, ()> for CaptureState {
    fn event(
        _: &mut Self,
        _: &zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
        _: zwlr_screencopy_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1, ()> for CaptureState {
    fn event(
        state: &mut Self,
        _: &zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1,
        event: zwlr_screencopy_frame_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwlr_screencopy_frame_v1::Event as E;
        match event {
            E::Buffer {
                format,
                width,
                height,
                stride,
            } => {
                // v3 may offer several formats; the first 32-bit one we can serve wins. The
                // formats name the byte order from the little end: ARGB8888 stores B first,
                // ABGR8888 stores R first.
                if let (WEnum::Value(format), true) = (format, state.shape.is_none()) {
                    let rgb_first =
                        matches!(format, wl_shm::Format::Abgr8888 | wl_shm::Format::Xbgr8888);
                    let served = matches!(
                        format,
                        wl_shm::Format::Argb8888
                            | wl_shm::Format::Xrgb8888
                            | wl_shm::Format::Abgr8888
                            | wl_shm::Format::Xbgr8888
                    );
                    if served {
                        state.shape = Some((width, height, stride, format, rgb_first));
                    }
                }
            }
            E::Flags { .. } => {
                // Canonical vs non-canonical copy is irrelevant for detection.
            }
            E::Ready { .. } => state.ready = true,
            E::Failed => state.failed = true,
            _ => {}
        }
    }
}

/// An unlinked private file with the frame's bytes, like the overlay buffers use.
fn scratch_file(len: usize) -> Result<std::fs::File, String> {
    use std::io::Write;
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|d| !d.is_empty())
        .map_or_else(
            || std::path::PathBuf::from("/tmp"),
            std::path::PathBuf::from,
        );
    let path = dir.join(format!(".hintpoint-capture-{}", std::process::id()));
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .open(&path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let _ = std::fs::remove_file(&path);
    file.set_len(len as u64)
        .map_err(|e| format!("truncate: {e}"))?;
    file.flush().ok();
    Ok(file)
}

/// Capture one frame of `output`. Blocks until the compositor's `ready` event or `timeout`.
pub fn capture_output(
    conn: &Connection,
    output: &wl_output::WlOutput,
    timeout: Duration,
) -> Result<CapturedFrame, String> {
    let mut queue = conn.new_event_queue::<CaptureState>();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());
    let mut state = CaptureState::default();
    queue
        .roundtrip(&mut state)
        .map_err(|e| format!("capture roundtrip: {e}"))?;
    let shm = state.shm.clone().ok_or("wl_shm is missing")?;
    let manager = state
        .manager
        .clone()
        .ok_or("zwlr_screencopy_manager_v1 is missing")?;

    let frame = manager.capture_output(0, output, &qh, ());
    conn.flush().map_err(|e| e.to_string())?;

    // Wait for the buffer offer, attach a matching shm buffer, copy.
    let deadline = Instant::now() + timeout;
    while state.shape.is_none() {
        if state.failed {
            return Err("the compositor failed the capture".to_string());
        }
        if Instant::now() >= deadline {
            eprintln!(
                "capture debug: deadline hit, ready={} failed={} shape={:?}",
                state.ready, state.failed, state.shape
            );
            return Err("the compositor offered no buffer format in time".to_string());
        }
        // A single roundtrip can complete before the compositor answers the capture request;
        // keep syncing until the offer shows up.
        let before = state.shape.is_some();
        queue
            .roundtrip(&mut state)
            .map_err(|e| format!("capture dispatch: {e}"))?;
        if !before && state.shape.is_none() {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    let (width, height, stride, format, rgb_first) =
        state.shape.expect("checked in the loop above");
    let len = stride as usize * height as usize;
    let file = scratch_file(len)?;
    let pool = shm.create_pool(file.as_fd(), len as i32, &qh, ());
    // The buffer must carry the offered format: `copy` validates it.
    let buffer = pool.create_buffer(
        0,
        width as i32,
        height as i32,
        stride as i32,
        format,
        &qh,
        (),
    );
    pool.destroy();
    frame.copy(&buffer);
    conn.flush().map_err(|e| e.to_string())?;

    // Wait for `ready`, then read the bytes out of the file.
    while !state.ready {
        if state.failed {
            return Err("the compositor failed the capture".to_string());
        }
        if Instant::now() >= deadline {
            return Err("the capture did not finish in time".to_string());
        }
        queue
            .roundtrip(&mut state)
            .map_err(|e| format!("capture dispatch: {e}"))?;
    }
    let mapping = unsafe {
        memmap2::MmapOptions::new()
            .len(len)
            .map_mut(&file)
            .map_err(|e| format!("mmap: {e}"))?
    };
    Ok(CapturedFrame {
        width,
        height,
        stride,
        pixels: mapping.to_vec(),
        rgb_first,
    })
}
