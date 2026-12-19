//! Virtual pointer management: one pointer per output, a layout-wide pointer, buttons, and the
//! receipts needed to verify every warp by reading the cursor position back (PLAN.md §3, I4, I6).

use std::collections::HashMap;

use wayland_client::protocol::{wl_output, wl_pointer, wl_seat};
use wayland_client::{Connection, Dispatch, QueueHandle};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1, zwlr_virtual_pointer_v1,
};

use crate::layout::{OutputId, OutputLayout};
use crate::pointer::{
    compute_layout_absolute_motion, compute_per_output_motion, AbsoluteMotion, WarpStrategy,
};

type Manager = zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1;
type Ptr = zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1;

/// Linux evdev button codes (`linux/input-event-codes.h`).
pub mod btn {
    pub const LEFT: u32 = 0x110;
    pub const RIGHT: u32 = 0x111;
    pub const MIDDLE: u32 = 0x112;
}

/// One `motion_absolute` request that was sent, kept for verification.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WarpReceipt {
    pub strategy: WarpStrategy,
    /// Point the cursor should be at now, in global logical coordinates.
    pub target_gl: (f64, f64),
    pub motion: AbsoluteMotion,
}

/// Outcome of checking the cursor position against the target of a warp.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WarpVerification {
    pub strategy: WarpStrategy,
    pub target_gl: (f64, f64),
    pub readback_gl: (f64, f64),
    pub error_px: f64,
    pub matched: bool,
}

impl WarpVerification {
    /// Largest accepted distance between the target and the reported cursor position, in logical px.
    pub const TOLERANCE_PX: f64 = 1.0;

    pub fn evaluate(
        strategy: WarpStrategy,
        target_gl: (f64, f64),
        readback_gl: (f64, f64),
    ) -> Self {
        let error_px = (readback_gl.0 - target_gl.0).hypot(readback_gl.1 - target_gl.1);
        Self {
            strategy,
            target_gl,
            readback_gl,
            error_px,
            matched: error_px <= Self::TOLERANCE_PX,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LastUsed {
    Layout,
    Output(OutputId),
}

/// Drives the cursor through `zwlr_virtual_pointer_v1`.
pub struct VirtualPointerController {
    conn: Connection,
    manager: Manager,
    manager_version: u32,
    seat: wl_seat::WlSeat,
    /// Unbound pointer; absolute coordinates cover the layout bounding box.
    layout_pointer: Option<Ptr>,
    /// Pointers created with `create_virtual_pointer_with_output`; absolute coordinates are
    /// output-local.
    output_pointers: HashMap<OutputId, Ptr>,
    last_used: Option<LastUsed>,
    /// The button that is currently held, if any. Tracked so that no exit path leaves it pressed.
    held_button: Option<u32>,
    /// Timestamp of the last input event, reused for the safety release.
    last_time: u32,
}

impl VirtualPointerController {
    pub fn new(
        conn: Connection,
        manager: Manager,
        manager_version: u32,
        seat: wl_seat::WlSeat,
    ) -> Self {
        Self {
            conn,
            manager,
            manager_version,
            seat,
            layout_pointer: None,
            output_pointers: HashMap::new(),
            last_used: None,
            held_button: None,
            last_time: 0,
        }
    }

    /// Whether the compositor's manager is v2 and thus can bind a pointer to an output.
    pub fn supports_per_output(&self) -> bool {
        self.manager_version >= 2
    }

    pub fn held_button(&self) -> Option<u32> {
        self.held_button
    }

    fn layout_pointer<D>(&mut self, qh: &QueueHandle<D>) -> &Ptr
    where
        D: Dispatch<Manager, ()> + Dispatch<Ptr, ()> + 'static,
    {
        if self.layout_pointer.is_none() {
            let ptr = self
                .manager
                .create_virtual_pointer(Some(&self.seat), qh, ());
            self.layout_pointer = Some(ptr);
        }
        self.layout_pointer
            .as_ref()
            .expect("layout pointer just created")
    }

    fn output_pointer<D>(
        &mut self,
        output_id: OutputId,
        wl_output: &wl_output::WlOutput,
        qh: &QueueHandle<D>,
    ) -> Option<&Ptr>
    where
        D: Dispatch<Manager, ()> + Dispatch<Ptr, ()> + 'static,
    {
        if !self.output_pointers.contains_key(&output_id) {
            let ptr = self.manager.create_virtual_pointer_with_output(
                Some(&self.seat),
                Some(wl_output),
                qh,
                (),
            );
            self.output_pointers.insert(output_id, ptr);
        }
        self.output_pointers.get(&output_id)
    }

    /// Move the cursor to `target_gl` with `strategy`.
    ///
    /// Invariant I1: a target that falls in a gap of the layout is snapped onto the nearest
    /// output first, so the cursor never lands outside every output.
    pub fn warp<D>(
        &mut self,
        strategy: WarpStrategy,
        time: u32,
        layout: &OutputLayout,
        target_gl: (f64, f64),
        wl_outputs: &HashMap<OutputId, wl_output::WlOutput>,
        qh: &QueueHandle<D>,
    ) -> Result<WarpReceipt, String>
    where
        D: Dispatch<Manager, ()> + Dispatch<Ptr, ()> + 'static,
    {
        self.last_time = time;
        let output = layout
            .output_at(target_gl.0, target_gl.1)
            .or_else(|| layout.nearest_output(target_gl.0, target_gl.1))
            .ok_or_else(|| "no output to move the cursor to".to_string())?;
        // Half a pixel inside the border: a point on the border belongs to no output either.
        let target =
            output
                .logical_rect
                .clamp_inside(target_gl.0, target_gl.1, 1.0 / output.render_scale());

        let (used, pointer, motion): (WarpStrategy, &Ptr, AbsoluteMotion) = match strategy {
            WarpStrategy::PerOutput if self.manager_version >= 2 => {
                let wl_output = wl_outputs.get(&output.id).ok_or_else(|| {
                    format!(
                        "no wl_output proxy for output {} ({}); cannot bind a pointer",
                        output.name, output.id.0
                    )
                })?;
                let motion = compute_per_output_motion(output, target.0, target.1);
                self.last_used = Some(LastUsed::Output(output.id));
                let ptr = self
                    .output_pointer(output.id, wl_output, qh)
                    .expect("per-output pointer just created");
                (WarpStrategy::PerOutput, ptr, motion)
            }
            WarpStrategy::Auto | WarpStrategy::PerOutput | WarpStrategy::LayoutAbsolute => {
                // `Auto` resolves to the layout-wide pointer here: callers pass a concrete strategy
                // from `WarpStrategy::plan`; `PerOutput` without a v2 manager degrades to this.
                let motion = compute_layout_absolute_motion(layout, target.0, target.1)
                    .ok_or_else(|| "the layout has no outputs".to_string())?;
                self.last_used = Some(LastUsed::Layout);
                let ptr = self.layout_pointer(qh);
                (WarpStrategy::LayoutAbsolute, ptr, motion)
            }
        };

        pointer.motion_absolute(time, motion.x, motion.y, motion.x_extent, motion.y_extent);
        pointer.frame();
        let _ = self.conn.flush();
        Ok(WarpReceipt {
            strategy: used,
            target_gl: target,
            motion,
        })
    }

    /// Press or release a mouse button through the pointer that moved the cursor last. Button
    /// state belongs to the seat, so any pointer of the seat would do; staying on one device keeps
    /// the gesture coherent for compositors that track it per device.
    pub fn send_button<D>(&mut self, button: u32, pressed: bool, time: u32, qh: &QueueHandle<D>)
    where
        D: Dispatch<Manager, ()> + Dispatch<Ptr, ()> + 'static,
    {
        self.last_time = time;
        // Create the unbound pointer if a button is requested before any warp.
        if self.layout_pointer.is_none() && self.output_pointers.is_empty() {
            self.layout_pointer(qh);
        }
        let pointer: &Ptr = match self.last_used {
            Some(LastUsed::Output(id)) => self.output_pointers.get(&id),
            _ => self.layout_pointer.as_ref(),
        }
        .or_else(|| self.output_pointers.values().next())
        .or(self.layout_pointer.as_ref())
        .expect("a virtual pointer exists: a warp always precedes a button event");
        let state = if pressed {
            wl_pointer::ButtonState::Pressed
        } else {
            wl_pointer::ButtonState::Released
        };
        pointer.button(time, button, state);
        pointer.frame();
        if pressed {
            self.held_button = Some(button);
        } else if self.held_button == Some(button) {
            self.held_button = None;
        }
        let _ = self.conn.flush();
    }

    /// Press and release a button at the current cursor position.
    pub fn click<D>(&mut self, button: u32, time: u32, qh: &QueueHandle<D>)
    where
        D: Dispatch<Manager, ()> + Dispatch<Ptr, ()> + 'static,
    {
        self.send_button(button, true, time, qh);
        self.send_button(button, false, time, qh);
    }

    /// A zero motion at the cursor's current position. A compositor re-evaluates pointer
    /// focus on every motion event, so this re-attaches the cursor to whatever surface is
    /// under it — `--click` needs it, because the devices of the session that parked the
    /// cursor are gone by the time the click arrives, and focus does not survive them.
    pub fn nudge<D>(&mut self, time: u32, qh: &QueueHandle<D>)
    where
        D: Dispatch<Manager, ()> + Dispatch<Ptr, ()> + 'static,
    {
        self.last_time = time;
        // The same device the button will use: compositors that track gestures per device
        // need the motion and the button on one pointer.
        let ptr: &Ptr = match self.last_used {
            Some(LastUsed::Output(id)) => self.output_pointers.get(&id),
            Some(LastUsed::Layout) | None => Some(self.layout_pointer(qh)),
        }
        .expect("a virtual pointer exists for the nudge");
        ptr.motion(time, 0.0, 0.0);
        ptr.frame();
        let _ = self.conn.flush();
    }

    /// Release the held button, if any (invariant I6).
    pub fn release_if_held<D>(&mut self, qh: &QueueHandle<D>)
    where
        D: Dispatch<Manager, ()> + Dispatch<Ptr, ()> + 'static,
    {
        if let Some(button) = self.held_button {
            self.send_button(button, false, self.last_time, qh);
        }
    }
}

impl Drop for VirtualPointerController {
    fn drop(&mut self) {
        // Invariant I6: never leave a button pressed, whatever the exit path. The seat owns the
        // button state, so one release through any of the seat's pointers is enough.
        if let Some(button) = self.held_button.take() {
            let pointer = self
                .output_pointers
                .values()
                .next()
                .or(self.layout_pointer.as_ref());
            if let Some(pointer) = pointer {
                pointer.button(self.last_time, button, wl_pointer::ButtonState::Released);
                pointer.frame();
            }
            let _ = self.conn.flush();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verification_uses_a_one_pixel_tolerance() {
        let target = (100.0, 200.0);
        assert!(
            WarpVerification::evaluate(WarpStrategy::PerOutput, target, (100.4, 200.8)).matched
        );
        assert!(
            !WarpVerification::evaluate(WarpStrategy::PerOutput, target, (101.0, 201.0)).matched
        );
        let v = WarpVerification::evaluate(WarpStrategy::LayoutAbsolute, target, (104.0, 200.0));
        assert_eq!(v.error_px, 4.0);
        assert!(!v.matched);
    }

    #[test]
    fn plan_orders_per_output_first_when_available() {
        assert_eq!(
            WarpStrategy::Auto.plan(true),
            vec![WarpStrategy::PerOutput, WarpStrategy::LayoutAbsolute]
        );
    }
}
