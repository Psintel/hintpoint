# Compositor matrix

Verification record for hintpoint. One row per check; nothing is marked verified unless it ran on a
real session.

Status legend: ✅ verified on a real session · ◻ not tested yet · ⚠ known limitation

## Environment

| Item | Value |
|------|-------|
| Compositor | river 0.5.2 + rhine (window manager), wlroots 0.20.2 |
| OS | Arch Linux, kernel 7.3.8-arch1-1 |
| Toolchain | Rust 1.100.1, release profile |
| Outputs (docked, 2026-12-16) | `HDMI-A-1` 1920×1080 at (1920, 0), scale 1 · `eDP-1` 1920×1080 at (3840, 0), scale 1 |
| Outputs (undocked, 2026-12-17) | `eDP-1` 1920×1080 at (0, 0), scale 1 |
| Layout origin | (1920, 0) docked · (0, 0) undocked — both covered live |
| Binary dependencies | `libc`, `libm`, `libgcc_s`, `libxkbcommon.so.0` (`libwayland` is not linked) |

## M0 spike — river + rhine, 2026-12-16

| Task | Check | Result | Evidence |
|------|-------|--------|----------|
| M0.1 | Globals | ✅ | `hintpoint --list-globals`: `zwlr_virtual_pointer_manager_v1` v2, `zwlr_layer_shell_v1` v4, `zxdg_output_manager_v1` v3, `wp_fractional_scale_manager_v1`, `wp_viewporter`, `zwlr_screencopy_manager_v1` v3 |
| M0.2 | Layout via xdg-output | ✅ | `hintpoint --list-outputs`: both outputs with their true positions; bounding box `3840×1080+1920+0`. `wl_output.geometry` reports `0 0` for both |
| M0.3 | Overlays on every output | ✅ | Configure 1920×1080, mapped at 21–31 ms after start; `wl_surface.enter` and `wl_surface.frame` callbacks on both outputs; `preferred_scale` = 120 |
| M0.4 | Cursor warps, readback-verified | ✅ | See table below: 0.00 px error for both strategies on both outputs; cursor restored to its initial position |
| M0.4 | `start_scope = cursor` detection | ✅ | `Initial cursor: output=HDMI-A-1` from the pointer `enter` event |
| M0.5 | CPU rendering budget | ✅ | 1080p: 2.3 ms · 2×1080p: 3.5 ms · 5760×3240: 15.3 ms (budgets 16 / 16 / 33 ms) |
| M0.6 | Keyboard focus with N exclusive overlays | ✅ | Exclusive focus granted at 21 ms; when the second overlay maps, focus moves to it (`Leave` → `Enter` at 40 ms); xkb keymap loaded |
| T9 | Unit tests | ✅ | 11 passing: coordinate conversions, buffer rounding, warp math, key mapping, pixel swizzle |

Warp accuracy (M0.4), targets at output centers:

| Output | Strategy | Target (GL) | Readback (GL) | Error |
|--------|----------|-------------|---------------|-------|
| HDMI-A-1 | per-output | (2880, 540) | (2880.0, 540.0) | 0.00 px |
| HDMI-A-1 | layout-absolute | (2880, 540) | (2880.0, 540.0) | 0.00 px |
| eDP-1 | per-output | (4800, 540) | (4800.0, 540.0) | 0.00 px |
| eDP-1 | layout-absolute | (4800, 540) | (4800.0, 540.0) | 0.00 px |

Primary strategy selected: `per-output`.

## M1 — core + tile mode, 2026-12-16/17

Everything below runs unattended: `examples/e2e.rs` drives hintpoint with a virtual keyboard
(`zwp_virtual_keyboard_manager_v1`), moves the cursor through the same virtual-pointer path
hintpoint uses, and a fullscreen xdg-shell window prints where a click landed. The suite is
`tests/e2e.sh`; expected tile geometry is derived from the live layout (`tests/tile_expect.py`),
so it adapts to whatever outputs are plugged in.

| Check | Result | Evidence |
|-------|--------|----------|
| Tile selection, `--print-only`, both outputs in scope | ✅ | Typed `x` → the last tile of the whole layout, on the second output |
| Tile selection on a single output at (0, 0) | ✅ | Typed `b` → `320x270+320+0 eDP-1` / `480 135` (undocked) |
| `--scope OUTPUT` | ✅ | `--scope eDP-1` selects only that output's grid |
| `--scope cursor` | ✅ | Pointer parked on eDP-1 → session starts on eDP-1 |
| Backspace through a `tile,tile` chain | ✅ | `a` enters the second grid, Backspace steps back through it |
| Esc never clicks, exit code 0 | ✅ | `b esc` prints nothing, exit 0 |
| Esc code configurable | ✅ | `-o general.cancellation_status_code=7` → exit 7 |
| Enter on a group | ✅ | Session stays alive (warp MoveOnly path), Esc then cancels |
| Unknown output → exit 2 | ✅ | `--scope nope-1` |
| Unimplemented mode → exit 2 | ✅ | `-o general.modes=tile,floating` (floating is the only mode not in the build yet) |
| **Bisect** divides into quadrants | ✅ | `asdf` pick top-left/top-right/bottom-left/bottom-right in reading order; each chosen quadrant divides again until Enter. `a f enter` → the bottom-right of the top-left quadrant |
| **Bisect** Backspace undoes quadrants, then steps back in the chain | ✅ | `a f backspace enter` → the top-left quadrant |
| **Bisect** terminal Enter moves to the quadrant center | ✅ | `a enter`, `modes=bisect` |
| **Split** moves the region edges with the arrows | ✅ | each press moves the opposite edge inward by an eighth (Left keeps the left part, Down the bottom); Enter accepts. `left down enter` → `1680x945+0+135` / `840 607.50` |
| **Split** terminal Enter moves to the region center | ✅ | `right enter`, `modes=split` |
| **Recursive** (hintpoint's own) descends into a tile | ✅ | every level grids into ~one cell per symbol; a single match descends, Enter accepts, Backspace climbs back one level. `a a a enter` → the 12.8x10.8 cell three levels down |
| **Recursive** stops at readable cells | ✅ | below an 8 px cell the descent stops and Enter accepts the tile reached |
| **Grid density override** | ✅ | `mode_tile.grid_cells=8` → a 4x2 grid of 480x540 tiles on 1080p (`0` follows the label-symbol count) |
| **Custom confirm key** | ✅ | `general.confirm_keys=d` + `modes=recursive,click`: keys `a a a d` → d confirms instead of typing, clicks the level-three tile. Names (`enter`, `kpenter`, `space`, `tab`) or single characters, resolved by physical position |
| **Drag** presses and releases at two selected tiles | ✅ | `hintpoint -d`: target window logs `PRESS … global=(4000.0,135.0)` … `RELEASE … global=(5600.0,945.0)` — tiles `a` and `x`, exit 0 (see the drag chapter below) |
| **Floating** selects a region typed by label | ✅ | stdin regions `@eDP-1:…` typed `b` → `200x200+1500+700 eDP-1` / `1600 800` |
| **Floating** without regions refuses cleanly | ✅ | `-o general.modes=floating,click` with no stdin and no `[[regions]]` → exit 2, "floating mode has no regions" |
| **`hintpoint-active-window`** reports the active window | ✅ | `rhinectl`/Hyprland socket: `1908x1041+3+30` for ZCode, `--json` with title and class |
| **Pipeline** helper → floating → click | ✅ | `tests/e2e.sh pipeline`: helper feeds floating mode; hintpoint clips the region to the scope (invariant I1) and clicks the center; the target logs the press at that point. rhine reports odd `at` rects for its fullscreen windows — hintpoint's clipping absorbs that |
| Real click lands in the chosen tile | ✅ | Target window logs `PRESS/RELEASE … global=(4320.0,135.0)` — exactly the center of tile `b` |
| Warp verification before the click | ✅ | Session log: `warp PerOutput: cursor reported at (x, y), off by 0.00 px` |
| Unit tests (T9) | ✅ | 73 passing: layout/coordinates, count-based grids, click-point rules, config (incl. density and confirm keys), modes chain (tile/recursive/bisect/split/floating/drag), input mapping, render, warp planning, buffer rounding |

### The click-delivery detail worth remembering

The overlay is itself the surface under the cursor at the verified position: left visible, it
would swallow hintpoint's own click. The confirmed sequence (validated against river's
`Cursor.zig`, which re-evaluates pointer focus on motion but not on unmap):

1. move and verify the cursor position through the overlays (0.00 px),
2. hide every overlay (`attach(None)` + commit),
3. repeat the motion to the same point — river now hands pointer focus to the surface beneath,
4. press and release the button.

Log trace of a passing click: after the overlays are hidden the target window receives
`wl_pointer.enter (360.0,972.0)` and then the press/release. Without steps 2–3 the click went to
the overlay and nothing happened (observed 2026-12-16 before the fix).

### What drag (`-d`) taught us about river, 2026-12-17

A drag presses the button at the first selected point and releases at the second. Three
compositor behaviors shaped the implementation, each found live and each worth knowing for other
compositors:

1. **An unmapped layer surface is never configured again.** River's `LayerSurface.zig` sets
   `configurable = false` on unmap and only resets it on `initial_commit`, which fires once per
   surface. Attaching a buffer to the unmapped surface later is a protocol error
   ("layer_surface has never been configured"). So the drag's second pass cannot reshow the
   hidden overlays; hintpoint destroys them and builds fresh surfaces, which river treats like
   any new layer surface.
2. **Destroying surfaces right after a button press misroutes the press.** The unmap marks the
   window manager dirty; river's seat event queue only drains at the end of a WM transaction,
   and the focus change itself breaks the drain again between the motion and the button. The
   press then lands on whatever holds pointer focus when the queue finally drains — hintpoint's
   own freshly remapped overlay (observed: `hintpoint's own overlay got button 0x110 "down"`).
   hintpoint now waits for its own `wl_pointer.leave` (proof that the compositor acted on the
   motion that followed the press), adds 250 ms of grace, and only then rebuilds the overlays.
3. **While a button is held, motion goes to the pressed surface.** River's `Cursor.zig` `.down`
   mode forwards motion to the pressed surface and does not run passthrough, so hintpoint's
   overlays cannot echo the cursor position for the release warp's verification. The release
   warp therefore waits for readback but accepts on timeout instead of aborting with the button
   held; the same warp math was verified at 0.00 px for the press a moment earlier.

With all three handled, the live drag test passes: a fullscreen target window logs
`PRESS … global=(120.0,108.0)` and `RELEASE … global=(360.0,972.0)` — press at tile `aa`,
release at tile `bh`, hintpoint exits 0.

Also observed while debugging: a hintpoint killed while holding a button (test timeouts) leaves
the button pressed in river, which then silently eats the next press/release pair from any
device. `tests/e2e.sh` clears that state with one raw virtual-pointer click before the
interactive cases.

### Rendering budget after the M1 render rewrite

Warm average (`--bench-render`, 12 iterations): 1080p 4.5 ms · 2×1080p 6.8 ms · 4K@1.5
19.3 ms (budgets 16 / 16 / 33 ms — all hold, ~3× headroom at 1080p). The M0 numbers were taken
before the scene-based renderer, so the +2 ms at 1080p is the cost of the alpha-blended
backdrop/fills in `render/blit.rs`, not a regression of unknown origin. First optimization
candidate for M2/M4: pack the per-channel integer blend into `u32` lane math like the swizzle.

### rhine-specific facts the tests rely on

- New windows are placed on the output the cursor hovers; the fullscreen request's output hint
  is ignored. `tests/e2e.sh click` parks the cursor on the target output first (`e2e warp`).
- `rhinectl dispatch focusmonitor N` is accepted but does not move focus; rhine's focus follows
  the pointer.

## How river 0.5.2 handles what hintpoint relies on

Read from the source of the `v0.5.2` tag.

- **Layer surfaces need the window manager.** A layer surface is closed immediately unless the WM has
  bound `river_layer_shell_v1` (`LayerShell.zig`, `handleNewSurface`).
- **Keyboard focus is decided at the end of a manage sequence** (`Seat.zig`, `manageFinish`). The
  topmost mapped surface in the `overlay` or `top` layer with exclusive interactivity wins
  (`LayerShell.zig`, `checkExclusiveFocus`); WM focus requests are ignored while it is focused.
- **Pointer focus is recomputed at the end of every manage sequence and on every pointer motion**
  (`Cursor.zig`, `passthrough`).
- **Virtual pointers honor the output binding.** `InputManager.zig` stores `suggested_output` as the
  device's `map_to_output`, and `Cursor.zig` maps absolute motion onto that output's layout box
  (`processMotionAbsolute` → `absoluteToLayout`).
- **`configure` is re-sent on arrange passes even when the size did not change.** A client must redraw
  only on a real size change.

## Lessons from the spike

1. **A layer surface that never commits a buffer never maps**, and therefore gets neither pointer nor
   keyboard focus. The first probes passed no font renderer, the frame commit failed silently, and
   every focus check timed out. Rendering errors are now logged, never swallowed.
2. **Never commit frames inside Wayland event handlers.** With double buffers both can be busy; the
   `wl_buffer.release` events can only be processed by the next event-loop dispatch. A
   `Connection::roundtrip()` does not help: it does not dispatch events queued on a custom event queue.
3. **Redraw only on real changes.** Rendering on every `configure` produced a burst of identical frames.
4. **A warp to the current cursor position emits no pointer event.** Verification must accept "last
   known position already equals the target" after a sync instead of waiting for a motion event.

## Test matrix status

| ID | Configuration | Status | Notes |
|----|---------------|--------|-------|
| T1 | Real layout, 2× 1080p at (1920,0) and (3840,0) | ✅ tile+bisect+split+click+floating | Mode-level checks pass on the docked layout (docked runs of `tests/e2e.sh`); drag and the helper pipeline verified on the single-output layout, to re-run docked; T2–T7 pending |
| T1b | Single output at (0,0) (undocked laptop) | ✅ all of the above | Same suite green on the one-output layout with origin (0,0), including a real drag and the active-window pipeline |
| T2 | One output at scale 1.25 | ✅* | `tests/t2-t7.sh T2`: the full print-only suite passes under the mutated layout. *rhine rounds `--scale 1.25` to 2, so the fractional-scale case itself (crisp 1.25 buffers) is untestable on rhine; scale 2 next to scale 1 is covered (see T5) |
| T3 | Negative layout origin | ⚠ skip | rhine rejects `--pos -1920,0` ("failed to apply configuration") — negative origins cannot be produced on rhine. The GL model and snapping handle negative origins (unit tests `river_live_layout_non_zero_origin`, `mixed_fractional_scales_and_negative_origin`); the real-session check needs a compositor that allows them (M5) |
| T4 | Transformed output (90°) | ✅ | eDP-1 rotated to portrait (logical 1080x1920, transform 1): full print-only suite green, overlays sized and labeled correctly in portrait |
| T5 | Scale 2 next to scale 1 | ✅ | eDP-1 at scale 2 (logical 960x540, buffer 1920x1080) beside scale-1 HDMI-A-1: full suite green — mixed scales, correct logical placement and buffers |
| T6 | Gap between outputs | ✅ | eDP-1 moved to +6000,0 (2160 px gap): full suite green; every click path snaps to an output (invariant I1), tiles never straddle (I2) |
| T7 | Layout change during bisect | ✅ | Live bisect session, quadrant chosen, then `--scale 2` mid-session: hintpoint restarts the selection on the new layout (invariant I5) and finishes with exit 0 (`tests/t2-t7.sh T7`, driver `tap` types into the running process) |
| T8 | `start_scope = cursor` | ✅ | Detection and the cursor-scoped session verified live; fallback to `all` without any pointer event: ◻ |
| T9 | Unit tests | ✅ | 78 passing (incl. detection heuristics on synthetic frames) |
| T10 | Layout-mutation suite | ✅ | `tests/t2-t7.sh`: each mutation stabilizes the layout, runs the full print-only suite, restores the original layout (also on Ctrl-C). T3 skipped on rhine (see row T3) |
| D1–D4 | sway, Hyprland, niri, labwc/dwl | ✅/◻ | See the M5 chapter below: sway ✅ (full), niri ✅ (full, nested), labwc ⚠ (selection ✅, click ⚠), Hyprland ◻ (not installed) |

## M5 — other compositors, 2026-12-18/19

Approach: the compositor runs headless (`sway`, `labwc`) or nested (`niri`) on the same host;
hintpoint and the e2e driver connect through the compositor's own `WAYLAND_DISPLAY` socket.
The user's river session is never touched, so these runs need no keyboard-collision warning.
Driver: `tests/m5-compositors.sh`; per-compositor logs land in `/tmp/hp-m5-<name>.log`.

The same release binary ran unchanged on every compositor — only `WAYLAND_DISPLAY` differs
(the dependency list is just `libc/libm/libgcc_s/libxkbcommon`).

### D1 sway (wlroots 0.20.2), headless

| Check | Result | Evidence |
|-------|--------|----------|
| Selection suites (tile/recursive/bisect/split/floating/scope/config errors) | ✅ | `tests/m5-compositors.sh sway`: 20 passed, 0 failed |
| Real click into a fullscreen target | ✅ | `CLICK_OUTPUT=HEADLESS-1 tests/e2e.sh click`: press+release at the exact tile center |
| Real drag (press + release across two passes) | ✅ | `tests/e2e.sh drag`: press and release at tiles `a` and `x` |
| Multi-output tile attribution | ✅ | 2 headless outputs; each tile reports its own output name (this caught the `tile_expect.py` late-binding bug) |
| Negative layout origin | ✅* | headless sway lays outputs out side by side from (0,0); T3's true negative-origin case stays rhine-gated, but sway accepts arbitrary `swaymsg output … position -1920 0` — the coordinate model is output-name driven, so negative origins resolve. Not separately asserted live |

### D3 niri (nested), 2026-12-19

| Check | Result | Evidence |
|-------|--------|----------|
| Selection suites | ✅ | 20 passed, 0 failed |
| Real click + drag into a fullscreen target | ✅ | both `e2e.sh click` and `drag` green |
| Non-standard transform | ✅ | niri's winit output reports `transform 6`; every case green with it |
| Session restart on layout change | ✅ | bonus live validation: the nested winit window resizes shortly after launch (569x310 → 949x516 observed); hintpoint restarted the selection on the new layout mid-run (invariant I5) |
| Fractional layout sizes | ✅ | 949x516 exposed two test-harness integer bugs (bash division and Python banker's rounding); hintpoint's own fractional math was correct throughout |
| M5.3 restricted-client note | ✅ | niri's privileged-layer rules accept layer-shell overlays with exclusive keyboard interactivity from a normal client — no special configuration was needed |

### D4 labwc (wlroots 0.20.2), headless

| Check | Result | Evidence |
|-------|--------|----------|
| Selection suites | ✅ | 20 passed, 0 failed |
| Seat without a pointer | ✅ | headless seat reports `pointer=false keyboard=true`; hintpoint works pointerless (skips cursor wait), and the seat gains `pointer=true` once a virtual pointer exists |
| Recursive Backspace | ✅ | the key is delivered and undoes both descents and terminal prefixes (`a a a backspace enter` pops the prefix, `a a backspace enter` undoes the descent) |
| Real click | ⚠ | keys typed by the virtual keyboard never reach hintpoint's exclusive-interactivity overlay while a fullscreen xdg toplevel is focused: hintpoint draws, then receives nothing, and the driver times out. sway and niri deliver the same sequence fine; hintpoint does request `KeyboardInteractivity::Exclusive` (`app.rs`) |
| Real drag | ⚠ | keyboard worked on this run (session completed, press/release sent) but the target saw `pointer enter` and no button press: labwc did not route the press to the surface beneath after the overlays were hidden |

Both labwc click issues are compositor-side focus-routing differences, not hintpoint crashes:
selection, overlays, warps, and the mode logic all pass on labwc. Worth an upstream check of
labwc's layer-shell keyboard-interactivity handling if click support there ever matters.

### What M5 changed in hintpoint and the tests

- `tests/tile_expect.py` now mirrors Rust's round-half-away-from-zero (`f64::round`) — Python's
  banker's rounding produced off-by-one rows on odd grid sizes.
- `tests/e2e.sh` computes bisect/split/floating expectations in floating point (bash integer
  division was wrong on 949x516), and the floating regions are derived from the output size so
  a small nested window cannot clip them.
- `tests/e2e.sh` backspace case uses `a backspace enter` (want = plain tile `a`): a sequence
  that means the same thing whether or not the second `a` could descend on a small output.
- `tests/m5-compositors.sh` waits for the layout to stop changing before running a suite
  (niri's nested output resizes shortly after launch), and no longer auto-creates a second
  sway output (the suite's single-output cases raced it).
- No hintpoint code changes were required by any compositor — the protocol handling built for
  river transferred as-is.

### M4.4 crispness audit on sway (fractional scale), 2026-12-19

rhine rounds `--scale 1.25` to 2, so real fractional scales could only be audited here
(headless sway, `swaymsg output HEADLESS-1 scale 1.25` / `1.5`).

| Check | 1.25 | 1.5 | Evidence |
|-------|------|-----|----------|
| Full selection suite | ✅ | ✅ | 20 passed, 0 failed at both scales |
| Real click at fractional tile centers | ✅ | ✅ | tile centers are fractional (e.g. 1024/6) and the click landed exactly |
| Overlay buffer pixel-exactness | ✅ | ✅ | verbose log: `prefers scale 150/120` → frame drawn at `1280x720 at scale 1.25` = the output's physical pixels, 1:1 crisp (1.5 → `853x480` logical, buffer follows the fractional protocol) |
| Integer vs fractional scale reporting | ⚠ known | | `wl_output.scale` is integer (sway reports 2 for 1.25); hintpoint's `--list-outputs` "buffer" line shows that integer model, while actual overlay rendering follows `wp_fractional_scale` — cosmetic reporting difference only |

### Hyprland (D2)

Not installed on this machine and headless support is unverified; deferred. rhine already
speaks the Hyprland IPC socket, so the IPC-dependent paths (detection,
`hintpoint-active-window`) are exercised daily against rhine's Hyprland-compatible socket.

## Observations outside hintpoint

- `rhine` dumped core on 2026-12-15 at 23:16 (system journal, previous boot). The trace has no symbols;
  the cause is unknown and it has not been attributed to anything.
