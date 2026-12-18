//! Double-buffered `wl_shm` memory pools with zero unsafe code (unlinked tmpfile + `memmap2`).

use std::cell::Cell;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use memmap2::{MmapMut, MmapOptions};
use wayland_client::protocol::{wl_buffer, wl_shm, wl_shm_pool};
use wayland_client::{Dispatch, Proxy, QueueHandle};

static NEXT_SHM_ID: AtomicU64 = AtomicU64::new(1);

/// Create an immediately-unlinked temporary file of `len` bytes suitable for `wl_shm_pool`.
fn create_shm_backing_file(len: usize) -> io::Result<File> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    let pid = std::process::id();
    let seq = NEXT_SHM_ID.fetch_add(1, Ordering::Relaxed);

    let mut last_err = None;
    for attempt in 0..16 {
        let path = dir.join(format!(".hintpoint-shm-{pid}-{seq}-{attempt}"));
        match OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .open(&path)
        {
            Ok(file) => {
                // Unlink immediately so the kernel reclaims the inode on process exit or crash.
                let _ = std::fs::remove_file(&path);
                file.set_len(len as u64)?;
                return Ok(file);
            }
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.unwrap_or_else(|| io::Error::other("failed to create shm backing file")))
}

/// Single mmap'd `wl_shm` buffer tracked by its `wl_buffer::Release` busy flag.
pub struct ShmBuffer {
    pub wl_buffer: wl_buffer::WlBuffer,
    mmap: MmapMut,
    pub width: u32,
    pub height: u32,
    busy: Cell<bool>,
}

impl ShmBuffer {
    /// Allocate a buffer of `width * height * 4` bytes (`wl_shm::Format::Argb8888`).
    pub fn create<D>(
        shm: &wl_shm::WlShm,
        width: u32,
        height: u32,
        qh: &QueueHandle<D>,
        slot_index: usize,
    ) -> io::Result<Self>
    where
        D: Dispatch<wl_shm_pool::WlShmPool, ()> + Dispatch<wl_buffer::WlBuffer, usize> + 'static,
    {
        let stride = width
            .checked_mul(4)
            .ok_or_else(|| io::Error::other("shm stride overflow"))?;
        let len = (stride as usize)
            .checked_mul(height as usize)
            .ok_or_else(|| io::Error::other("shm size overflow"))?;

        let file = create_shm_backing_file(len)?;
        let pool = shm.create_pool(file.as_fd(), len as i32, qh, ());
        let wl_buffer = pool.create_buffer(
            0,
            width as i32,
            height as i32,
            stride as i32,
            wl_shm::Format::Argb8888,
            qh,
            slot_index,
        );
        pool.destroy();

        // SAFETY: `file` is a private unlinked regular file of exact length `len`; no other process
        // maps it, and the compositor only accesses it while `busy == true` (between attach & Release).
        let mmap = unsafe { MmapOptions::new().len(len).map_mut(&file)? };
        Ok(Self {
            wl_buffer,
            mmap,
            width,
            height,
            busy: Cell::new(false),
        })
    }

    pub fn is_busy(&self) -> bool {
        self.busy.get()
    }

    pub fn mark_busy(&self) {
        self.busy.set(true);
    }

    pub fn mark_free(&self) {
        self.busy.set(false);
    }

    pub fn bytes_mut(&mut self) -> &mut [u8] {
        &mut self.mmap
    }
}

impl Drop for ShmBuffer {
    fn drop(&mut self) {
        self.wl_buffer.destroy();
    }
}

/// Double-buffered `wl_shm` storage for one overlay surface.
pub struct ShmDoubleBuffer {
    buffers: [Option<ShmBuffer>; 2],
    width: u32,
    height: u32,
    next_slot: usize,
}

impl ShmDoubleBuffer {
    pub fn new() -> Self {
        Self {
            buffers: [None, None],
            width: 0,
            height: 0,
            next_slot: 0,
        }
    }

    pub fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Ensure both slots match `(width, height)`. Reallocates only when dimensions change.
    pub fn ensure_size<D>(
        &mut self,
        shm: &wl_shm::WlShm,
        width: u32,
        height: u32,
        qh: &QueueHandle<D>,
    ) -> io::Result<()>
    where
        D: Dispatch<wl_shm_pool::WlShmPool, ()> + Dispatch<wl_buffer::WlBuffer, usize> + 'static,
    {
        if self.width == width && self.height == height && self.buffers.iter().all(Option::is_some)
        {
            return Ok(());
        }
        self.buffers = [None, None];
        let b0 = ShmBuffer::create(shm, width, height, qh, 0)?;
        let b1 = ShmBuffer::create(shm, width, height, qh, 1)?;
        self.buffers = [Some(b0), Some(b1)];
        self.width = width;
        self.height = height;
        self.next_slot = 0;
        Ok(())
    }

    /// Borrow a non-busy buffer if one is available.
    pub fn acquire_free(&mut self) -> Option<(usize, &mut ShmBuffer)> {
        let start = self.next_slot;
        let chosen = (0..2).find_map(|offset| {
            let idx = (start + offset) % 2;
            let free = self.buffers[idx].as_ref().is_some_and(|b| !b.is_busy());
            free.then_some(idx)
        })?;
        self.next_slot = (chosen + 1) % 2;
        self.buffers[chosen].as_mut().map(|b| (chosen, b))
    }

    /// Mark the buffer with matching `wl_buffer` protocol object as released by the compositor.
    pub fn mark_released(&self, wl_buf: &wl_buffer::WlBuffer) {
        let target_id = wl_buf.id();
        for buf in self.buffers.iter().flatten() {
            if buf.wl_buffer.id() == target_id {
                buf.mark_free();
            }
        }
    }
}

impl Default for ShmDoubleBuffer {
    fn default() -> Self {
        Self::new()
    }
}
