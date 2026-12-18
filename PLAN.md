# hintpoint — work plan

> Spec: [spec.txt](spec.txt). Written 2026-12-15; the decisions in §7 were taken the same day.
> Main emphasis: multi-monitor. The spec makes multi-output correctness a release blocker, so the
> N-output coordinate model is built in from the first milestone instead of being retrofitted in M2
> on top of single-screen code.

## Status

| Milestone | State | Notes |
|-----------|-------|-------|
| M0 | done 2026-12-16 | All six spike tasks verified on the live river + rhine session; results and lessons in [docs/compositor-matrix.md](docs/compositor-matrix.md) |
| M1 | done 2026-12-17 | Core + tile mode end to end; 55 unit tests; live unattended e2e (`tests/e2e.sh`, 12 cases incl. a real verified click) green on the docked two-output and the undocked single-output setups |
| M2 | done 2026-12-17 | Bisect (quadrants, per the original), split (edge-nudging arrows) and drag (`-d`) implemented, unit-tested and live-verified on river + rhine, including a real press/release drag. T2–T7 layout-mutation suite green (`tests/t2-t7.sh`): scale 2, transform 90°, 2160 px gap, and a layout change during a live bisect all pass; rhine rejects negative origins and rounds 1.25 to scale 2 (both documented) |
| M3.5 | done 2026-12-17 | `recursive` mode (hintpoint's own, beyond the spec): constant cell count per level, a single match descends into the tile, Enter accepts, Backspace climbs back; stops below an 8 px cell. Grid density is configurable (`mode_tile.grid_cells`, default: one cell per label symbol), and the confirm keys are too (`general.confirm_keys`, default Enter/Space/Keypad-Enter) |
| M3 | done 2026-12-17 | Floating mode (stdin / `[[regions]]`, `@output:` prefix), `hintpoint-active-window` (sway IPC + Hyprland socket, which rhine speaks natively), live pipeline `helper | hintpoint -o modes=floating,click` clicks the active window's center. niri deferred: its IPC exposes no window geometry |

## 1. Verified before planning

**Development machine.** river 0.5.2 + rhine (wlroots 0.20.2), Rust 1.100.1. Two outputs, 1920×1080 at
scale 1: `HDMI-A-1` at (1920, 0) and `eDP-1` at (3840, 0). The layout does **not** start at (0, 0).
`wlr-randr` is the only relevant tool installed; `sway`, `niri`, `Hyprland`, `wtype` and `ydotool` are absent.

**Protocols advertised by the running session** (registry read with a small probe):
`zwlr_virtual_pointer_manager_v1` v2, `zwlr_layer_shell_v1` v4, `zxdg_output_manager_v1` v3,
`wp_fractional_scale_manager_v1`, `wp_viewporter`, `zwlr_screencopy_manager_v1` v3,
`ext_image_copy_capture_manager_v1`, `ext_foreign_toplevel_list_v1`, `zwlr_foreign_toplevel_manager_v1` v3,
`zwlr_output_manager_v1` v4. Everything the spec needs is present.

**Protocol facts** (checked against compositor sources, and with the probe on the live session):

| # | Fact | Source | Consequence |
|---|------|--------|-------------|
| 1 | On river, `wl_output.geometry x/y` is always `0 0` for both outputs; the protocol text says to use `xdg_output.logical_position` instead | probe; `wayland.xml` | Output positions come from xdg-output only |
| 2 | `motion_absolute` without a bound output is mapped linearly onto the bounding box of the **whole** layout (gaps and negative origin included) | wlroots 0.16.2 / 0.17.4 / 0.18.2 / 0.19.0 / 0.20.2 / master (`wlr_cursor_absolute_to_layout_coords`); Hyprland v0.50.0 (`CPointerManager::warpAbsolute`) | Coordinates must never be assumed output-relative — a likely source of upstream's multi-monitor bugs |
| 3 | Manager v2 has `create_virtual_pointer_with_output(seat, output)`: a pointer bound to one output, whose absolute coordinates are computed in that output's logical box | wlroots (`suggested_output`; sway applies `wlr_cursor_map_input_to_output`), Hyprland (`m_boundOutput`), smithay/niri (`Option<WeakOutput>`) | Primary cursor-warp strategy |
| 4 | fractional-scale-v1: buffer at `buffer_scale = 1` sized "logical × scale", `wp_viewporter.set_destination` = logical size | protocol text | Viewporter is mandatory; without fractional-scale the same viewporter yields 1:1 (buffer at physical resolution) |
| 5 | wayland-protocols 0.32.13 has a new module layout (`wayland_protocols::xdg::xdg_output::zv1::client`, feature `unstable`); the xkbcommon 0.9.0 crate is a thin binding to the system library (`extern "C"`, `libxkbcommon.so.0` is linked); wayland-client 0.31.15 uses its pure-Rust backend by default, so libwayland is not linked | crates.io; `ldd` of the M0 binary | Native runtime dependencies: libc and libxkbcommon only — within the spec's bound |

**Not verified**: niri behavior (per-output binding, and the rule that marks clients "restricted" — the
source hides virtual pointer and screencopy from restricted clients, but the rule deciding this was not
found); Hyprland main; labwc and dwl. All of these are closed in M5.

## 2. Deviations from the spec

| Topic | Spec says | This plan | Why |
|-------|-----------|-----------|-----|
| M1 | "overlay on a single output" | Core built on the global coordinate model from the start, validated on ≥ 2 outputs | Otherwise M2 becomes a rewrite of the coordinate system — the classic way to break multi-monitor |
| Active window geometry | "via sway IPC / ext-foreign-toplevel-list" | Backends for sway IPC, Hyprland IPC, niri IPC; ext-foreign-toplevel-list only to identify the window | That protocol does not carry geometry |
| Target compositors | Sway, Hyprland, niri, dwl, labwc | Add river | It is the development machine (wlroots family) |
| Output positions | not specified | xdg-output only | Fact 1 |

## 3. Architecture

One crate: a library plus the `hintpoint` binary; a second binary `hintpoint-active-window` behind the
`hintpoint-active-window` binary.

| Module | Responsibility |
|--------|----------------|
| `layout/` | `Output`, `OutputLayout`: xdg-output tracking, add/remove/change events, `OutputMap` — every coordinate conversion |
| `region/` | `Rect<f64>`, bisection, split, tiles, intersection with the layout, selection space |
| `modes/` | State machine: `tile`, `bisect`, `split`, `floating`, `click`; the chain and Backspace |
| `input/` | Keyboard through xkbcommon, key matching by physical position; reading the cursor position |
| `pointer/` | Virtual pointer: warp strategies, buttons, safety |
| `render/` | tiny-skia + fontdue: backdrop, regions, labels, glyph cache, damage |
| `wayland/` | Connection, registry, shm pools, layer surfaces, event loop (calloop) |
| `config/`, `cli/`, `script/` | TOML + `-o` + `--help-config`; clap; output formats for scripts |

**Coordinate spaces** (the core of multi-monitor correctness; conversions live in `OutputMap` only):

1. **Global logical (GL)** — the compositor's single space, `f64`, possibly negative. All selection math lives here.
2. **Output-local logical (OL)** — `GL − output position`. Used for rendering and for the bound pointer's absolute motion.
3. **Buffer pixels (BP)** — `OL × render_scale`, rounded. The physical transform (rotation) is applied by the compositor.

**Startup sequence.** Connect → bind globals → build `OutputLayout` → map an overlay on every output →
commit the first frame on each → resolve the start scope → accept input.

Measured on river (M0): a surface is mapped only after its first buffer is committed; keyboard and
pointer focus arrive 10–25 ms after that. The session therefore waits for a readiness gate — first frame
committed on every overlay — before acting on input. For `start_scope = cursor` the scope needs the pointer
`enter` event; if none arrives within a couple of frames, the scope falls back to `all`.

**Rendering rule** (lesson of M0). Frames are never committed inside Wayland event handlers. Each
event-loop iteration dispatches pending events (including `wl_buffer.release`) and only then commits
frames for dirty overlays; an overlay is dirty only when its size, scale or selection state changed.

**Start scope** (`general.start_scope`, overridden by `--scope`): `all` (default) — union of all enabled
outputs; `cursor` — the output under the pointer at start; `<output name>` — a fixed output such as
`HDMI-A-1`. Overlays stay on every output; outputs outside the scope are dimmed and not selectable.

**Cursor warp strategies** (in order; selected automatically, overridden by `--warp-strategy`):

1. `per-output` — one pointer per output, `motion_absolute(OL × 1000, extent = logical size × 1000)`.
2. `layout-absolute` — a single pointer, coordinates measured from the layout bounding box minimum.
3. `relative` — motion along a chain of adjacent outputs. Build only if the matrix shows the need.

Every warp is **verified by reading the cursor position back** through the overlay's pointer events.
A deviation of more than 1 logical px moves to the next strategy; if none matches, cancel without clicking.
Not clicking at all is safer than clicking in the wrong place.

**Invariants** (enforced by unit and property tests):

- **I1.** A selectable region always lies inside the selection space; a click point is always inside some
  output (a point in a gap snaps to the nearest output area).
- **I2.** A tile never straddles two outputs — the grid is built per output, labels are shared.
- **I3.** Buffer size = `round(logical size × preferred_scale)` → pixel-exact at any scale and transform.
- **I4.** Warp = target GL → (output, OL) → request; verified by readback.
- **I5.** A layout change during a session (hotplug, scale, position) resets the chain to the start; no click is ever made from stale geometry.
- **I6.** Any exit with a button held sends a release and waits for a roundtrip (drag safety).
- **I7.** Esc — no click, no button press.

**Keyboard with N overlays.** One `wl_seat` / `wl_keyboard`; every overlay requests exclusive
interactivity and events are handled the same way regardless of the source surface. Action keys (`g/h/b`)
and labels are matched by physical key position, so any keyboard layout works.

**Rendering.** One layer surface per output (all edges anchored, `exclusive_zone = -1`, `overlay` layer),
shm `ARGB8888`, two buffers per output, rendering straight into the pool's mmapped memory, damage via
`wl_surface.damage_buffer`. Scale: `wp_fractional_scale_v1.preferred_scale`, else `wl_output.scale`;
the viewporter is always used. A label of a region spanning several outputs is drawn on each output at
the center of its visible part. Budget: ≤ 16 ms per redraw at 2×1080p, ≤ 33 ms at 4K@1.5; outputs render
in parallel.

**Config** (TOML, mirroring upstream): `[general]` (`modes`, `start_scope`, `home_row_keys`,
`cancellation_status_code`, `warp_strategy`), `[mode_tile]`, `[mode_bisect]`, `[mode_split]`,
`[mode_click]`, `[mode_drag]`, `[mode_floating]` (`source = stdin | config | detect`, new key `regions`).

## 4. Milestones

### M0 — spike on the multi-monitor risks

| Task | Content | Done when |
|------|---------|-----------|
| M0.1 | Crate skeleton, dependencies, `wayland/`: connection and registry dump | `--list-globals` prints the globals |
| M0.2 | `layout/`: xdg-output → `OutputLayout` | Both outputs visible on river at (1920,0) and (3840,0); reacts to `wlr-randr` |
| M0.3 | N overlays: scale 1.25, transform 90, negative position | Buffers have the right size, labels are crisp on every output |
| M0.4 | Pointers: `per-output` vs `layout-absolute`, with readback; cursor output detection for `start_scope = cursor` | Accuracy table on river; primary strategy chosen |
| M0.5 | tiny-skia redraw benchmark (1080p, 4K@1.5) | Within budget, or the amount of optimization work is known |
| M0.6 | Keyboard focus with two exclusive overlays | Events arrive predictably; fallback "exclusive on one" if not |

Result: the decisions of §3 confirmed or corrected; first draft of `docs/compositor-matrix.md`.

### M1 — core + tile, end to end

- **M1.1** Project structure, config skeleton (TOML, `-o`, `--help-config`), CLI.
- **M1.2** Event loop (calloop), keyboard, key routing by position.
- **M1.3** `region/`, selection space, start scope, tile mode (grid per output, shared labels).
- **M1.4** `render/`: backdrop, regions, labels, glyph cache, damage; embedded font subset.
- **M1.5** `pointer/`: `per-output` warp, click, verification, safety.
- **M1.6** Chain skeleton, Backspace, Esc.

**Done when:** `hintpoint -o modes=tile,click` works on both monitors; the click lands inside the chosen
tile on each; Esc never clicks; the latency budget holds; geometry is covered by unit tests.

**Result (2026-12-17):** all six sub-tasks done. 55 unit tests cover geometry, config, modes,
input, render and warp planning. The live verification is unattended: `examples/e2e.rs` drives
hintpoint with a virtual keyboard (`zwp_virtual_keyboard_manager_v1`), moves the cursor through
the same `VirtualPointerController` hintpoint uses, and a fullscreen window reports where the
click landed. 12 cases in `tests/e2e.sh` — tile selection on each output, scope by name and by
cursor, tile-size override, Backspace, Esc (default and configured code), Enter on a group,
config-error exit codes, and a real click hitting the target window at the tile center
(`PRESS/RELEASE … global=(x,y)`). One lesson changed the click sequence: the overlay is the
surface under the cursor, so it is hidden before the click, and a motion to the target point is
repeated afterwards so the compositor re-evaluates pointer focus to the surface beneath
(confirmed against river's `Cursor.zig`). Bench after the render rewrite (warm avg): 1080p
4.5 ms, 2×1080p 6.8 ms, 4K@1.5 19.3 ms — within the 16/16/33 ms budgets; the alpha blend in
`render/blit.rs` is the main cost and the first optimization candidate.

### M2 — bisect/split, drag, config, multi-output hardening (release blocker)

- **M2.1** bisect: recursive quadrant division, Enter/Space with a verified warp. — done: the
  first four home-row keys pick top-left/top-right/bottom-left/bottom-right (reading order),
  each chosen quadrant divides again until Enter accepts (a terminal bisect moves the cursor to
  the quadrant center), Backspace undoes quadrants and then steps back through the chain.
- **M2.2** split: arrow keys move the region's edges inward (each press an eighth, the kept
  side is the one the arrow points at), Enter accepts, same chain/back rules.
- **M2.3** drag (`-d`): press at the start, release at the second selection, across outputs;
  invariant I6. — done; three river behaviors had to be handled first (see the drag chapter in
  `docs/compositor-matrix.md`: unmapped layer surfaces are never re-configured; a press right
  before surface destruction is misrouted by the seat queue; motion while a button is held is
  invisible to the overlays).
- **M2.4** Full config, `--scope`, reset on layout change (I5). — config/scope/reset already in
  place since M1; layout-change restart is implemented but only unit-tested so far.
- **M2.5** Fallback `layout-absolute`, automatic strategy selection, debug log. — in place since
  M1 (`WarpStrategy::plan`, verification, `-v`).
- **M2.6** Run the test matrix T1–T9 (§5) on river + rhine. — T1, T1b, T8, T9 done; T2–T7 need
  `wlr-randr` layout changes on the live session.
- **M2.7** Results into `docs/compositor-matrix.md`, fixes. — ongoing; M2 tables written.

**Done when:** T1–T9 pass on river + rhine; no misdirected click in any row; known limitations listed.

### M3 — floating, active-window helper

- **M3.1** floating from stdin and config: `WxH+X+Y` in GL; optional `@OUTPUT:` prefix for
  output-local coordinates. — done: `region/floating.rs` parses and places regions; regions are
  clipped to the current selection and labeled like tiles; piped stdin replaces the
  configuration's `[[regions]]` tables.
- **M3.2** `hintpoint-active-window`: sway / Hyprland / niri IPC backends, output `WxH+X+Y` in
  GL and JSON. — done for sway (native `i3-ipc` framing, `GET_TREE`, focused node) and Hyprland
  (native `j/activewindow` over the command socket); `--json` prints the same data as an object.
- **M3.3** Identifying the active window through ext-foreign-toplevel-list. — deferred: every
  compositor with a geometry source identifies the active window in the same IPC call, and
  toplevel protocols carry no geometry, so identification alone adds nothing yet.
- **M3.4** rhine. — resolved better than expected: rhine implements the Hyprland IPC socket
  (`$XDG_RUNTIME_DIR/hypr/$HYPRLAND_INSTANCE_SIGNATURE/.socket.sock`), so the Hyprland backend
  covers it with no rhine-specific code.

**Done when:** `hintpoint-active-window | hintpoint -o modes=floating,click` works on river +
rhine where a geometry source exists, and the helper compiles for the other compositors. —
**met (2026-12-17)**: the live `pipeline` case in `tests/e2e.sh` runs exactly this chain and
clicks the active window's center; niri is documented as deferred since its IPC exposes no
window geometry.

### M4 — auto-detection, scale polish, scripting

- **M4.1** Capture per output via wlr-screencopy — done: `capture.rs`, any 32-bit shm format
  (rhine offers `Xbgr8888`), blocking capture on a dedicated queue. Transform handling: the
  capture is in the output's buffer pixels; non-identity transforms are still pending (T4).
  The ext-image-copy-capture fallback is not needed yet.
- **M4.2** Heuristic — done: `detect.rs`, ~4–8× downsample → color buckets → boundary and
  pocket components → iterative merge → rank by area. Two sources, best wins: the compositor's
  window list over the Hyprland socket (rhine speaks it natively — real rects), the pixel pass
  as fallback. On the tiled desktop the pixel pass finds gaps and text strips rather than
  whole windows; the limitation is documented, the IPC path is what ships in practice.
  Budget: ~40 ms per output (pixel), ~5 ms (IPC).
- **M4.3** `--print-only`, `--dry-run`, JSON, exit codes.
- **M4.4** ✅ crispness audited on headless sway at scale 1.25 and 1.5 (2026-12-19, the
  rhine-blocked case): the fractional-scale protocol's preferred scale drives overlay
  rendering, buffers land on the output's physical pixels (1:1 crisp), and the full suite +
  real click pass at both scales. See the matrix's M4.4 chapter.

### M5 — real-world tests on other compositors (after the build) — DONE 2026-12-19

- **M5.1** ✅ headless sway + headless labwc + nested niri on the host (dwl is not packaged for
  Arch — skipped; Hyprland not installed — deferred, see the matrix). hintpoint connects via
  `WAYLAND_DISPLAY`; the user's river session is untouched and the tests are collision-free.
- **M5.2** ✅ D1 (sway), D3 (niri), D4 (labwc) recorded in `docs/compositor-matrix.md`.
  sway and niri fully green, including real click and drag. labwc: selection suites green,
  real click/drag blocked by labwc-side keyboard-focus/pointer-routing behavior (documented).
- **M5.3** ✅ niri accepts hintpoint unconfigured: layer-shell overlays with exclusive
  keyboard interactivity work from a normal client, no special launch rules needed.
- **M5.4** ✅ no hintpoint code changes needed; the fixes were all in the test harness
  (`tests/tile_expect.py` rounding, float math in `tests/e2e.sh`, layout-settling wait in
  `tests/m5-compositors.sh`).

**Done when:** the matrix is complete and the README support table lists every compositor with its verified status.

## 5. Multi-monitor test matrix

**Runs now — river + rhine.** Rows T2–T7 change the live layout with `wlr-randr`; restore it afterwards.

| ID | Configuration | Checks |
|----|---------------|--------|
| T1 | 2× 1920×1080 @1 at (1920,0) and (3840,0) — the real layout | Every mode on both outputs, bisect across the boundary, drag between outputs |
| T2 | One output `wlr-randr --scale 1.25`, the other @1 | Label crispness, warp accuracy, tile sizes |
| T3 | `wlr-randr --pos -1920 -300` | Negative layout origin, fallback math |
| T4 | `--transform 90`, `270`, `180` on one output | Logical size, overlay, warp |
| T5 | scale 2 next to scale 1; `preferred_scale` 240 vs 120 | HiDPI |
| T6 | Gap between outputs (`pos 0 0` and `pos 3840 0`) | I1: regions in the gap are unselectable, markers snap |
| T7 | `wlr-randr` during bisect | I5: reset, no misfire |
| T8 | `start_scope = cursor` with the pointer on each output in turn; then with no pointer event arriving | Correct scope; fallback to `all` |
| T9 | No compositor | Invariants I1–I7, key sequences, rendering golden images (`cargo test`) |

**Deferred to M5 — other compositors.**

| ID | Compositor | Configuration | Checks |
|----|-----------|---------------|--------|
| D1 | sway (headless or nested) | 2–3 outputs, scales 1.5 + 1 + 2, negative positions, transform | Same as T1–T4 |
| D2 | Hyprland | Two outputs, different scales | Basic overlay + warp |
| D3 | niri | Two outputs | Basic overlay + warp; restricted-client rule |
| D4 | labwc, dwl | Two outputs | Basic |

A misdirected click in any row is a release blocker.

## 6. Risks

| # | Risk | Mitigation |
|---|------|-----------|
| R1 | A compositor ignores the pointer-to-output binding (or exposes only a v1 manager) | Readback verification + fallback; M0.4, M5.2 |
| R2 | niri hides virtual pointer from "restricted" clients | Find the rule in M5.3, document the launch method |
| R3 | Keyboard focus with several exclusive overlays depends on the compositor | M0.6; fallback to one exclusive overlay |
| R4 | CPU rasterization performance at 4K with a fractional scale | Budget, glyph cache, damage, parallel rendering; M0.5 |
| R5 | The wayland-protocols crate changes its module layout again | Pin the exact version; protocol imports live in `wayland/` only |
| R6 | The xkbcommon crate links the system `libxkbcommon.so.0` at load time | Allowed by the spec (libxkbcommon is present on every Wayland desktop); record it in the packaging notes |
| R7 | Cross-compositor tests are deferred to M5 (decision §7.4), so a protocol-behavior difference may surface late | The strategy abstraction and readback verification contain it to `pointer/`; until M5 passes, documentation lists only river (+ rhine) as verified |
| R8 | Layouts with gaps and non-rectangular shapes | Selection-space model, marker snapping, T6 |

## 7. Decisions

1. **Start scope — configurable.** `general.start_scope` = `all` (default) | `cursor` | `<output name>`;
   `--scope` overrides it on the command line.
2. **Region coordinates in stdin/config** — global logical by default, optional `@OUTPUT:` prefix for
   output-local coordinates.
3. **`--dry-run`** — validates config, regions and compositor protocols without showing the UI.
   `--print-only` prints the point and the region; `--format json` for machines.
4. **Cross-compositor tests** — deferred to M5, after the build. Until then validation runs on river + rhine only.
5. **Documentation language** — English (this plan, `docs/`, README).
