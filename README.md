# hintpoint

Keyboard-driven mouse pointer for Wayland, with first-class multi-monitor support.

Press a key, the screen fills with labeled tiles, type a label, and the pointer moves there —
or clicks, or drags. No mouse needed for the things a mouse is bad at. Inspired by
[moverest/wl-kbptr](https://github.com/moverest/wl-kbptr); a clean-room Rust implementation
written with multi-monitor correctness as a release blocker rather than an afterthought.

- **Pure Rust, no GPU stack.** Overlays are rasterized on the CPU with `tiny-skia` + `fontdue`.
- **One binary, few dependencies.** Runtime system libraries: `libxkbcommon` only
  (`libwayland` is not even linked).
- **Multi-output by design.** Mixed scales, fractional scales, rotations, negative positions,
  gaps between outputs — tiles never straddle two monitors and every click lands on one.
- **Scriptable.** `--print-only`, JSON-free machine-readable output, `-o key=value` overrides.

## Requirements

A compositor that implements:

| Protocol | Used for |
|----------|----------|
| `zwlr_layer_shell_v1` | the hint overlay on every output |
| `zwlr_virtual_pointer_v1` | moving the cursor and clicking |
| `zxdg_output_manager_v1` | output positions in the global layout |
| `wp_fractional_scale_v1` + `wp_viewporter` | crisp overlays on fractional scales |
| `zwlr_screencopy_v1` | `--detect` (optional; everything else works without it) |

## Compositor support

Verified on real sessions; the full record, with evidence per check, is in
[`docs/compositor-matrix.md`](docs/compositor-matrix.md).

| Compositor | Selection | Click | Drag | Notes |
|------------|-----------|-------|------|-------|
| river (+ any WM) | ✅ | ✅ | ✅ | primary development target |
| sway | ✅ | ✅ | ✅ | headless and real sessions |
| niri | ✅ | ✅ | ✅ | works without any privileged-client configuration |
| labwc | ✅ | ⚠ | ⚠ | selection and overlays work; a click under a focused fullscreen window is not routed to hintpoint |
| Hyprland | ◻ | ◻ | ◻ | expected to work (same protocols); not yet verified |
| KWin, Mutter, GNOME | ❌ | | | no `zwlr_layer_shell` / `zwlr_virtual_pointer`; out of scope — use `--print-only` with another input tool |

The same binary runs on all of them: only the Wayland socket differs.

## Installation

### Arch Linux (AUR or local)

A [`PKGBUILD`](PKGBUILD) is included; it builds the tagged release tarball:

```sh
makepkg -si
```

### From source

Requires a recent stable Rust toolchain and `libxkbcommon` at runtime.

```sh
cargo build --release
install -Dm755 target/release/hintpoint target/release/hintpoint-active-window -t ~/.local/bin
```

## Usage

Bind it in your compositor, for example in river:

```
riverctl map normal Super M spawn hintpoint
riverctl map normal Super D spawn hintpoint -d
```

### A two-key, fully keyboard-free click

One binding selects the point, a second one clicks it — nothing is ever clicked by accident:

```
riverctl map normal Super G spawn hintpoint -o general.modes=tile      # aim: the cursor stays at the point
riverctl map normal Super F spawn hintpoint --click                    # fire: click at the cursor
```

`--click` sends the configured button at the cursor's current position; it opens no
selection UI. Pair it with `general.confirm_before_click = true` if you prefer Enter
inside a single session instead of two bindings.

A session shows the grid, waits for your keys, and exits. Esc always cancels and never clicks.

```
hintpoint [OPTIONS]
```

| Option | Meaning |
|--------|---------|
| `-c, --config PATH` | TOML configuration file (default `~XDG_CONFIG_HOME/hintpoint/config.toml`) |
| `-o, --option KEY=VALUE` | Override one configuration key; repeatable |
| `--scope SCOPE` | Start on `all` outputs, `cursor` (the output under the pointer), or an output name |
| `-d, --drag` | Press the button at the first selection, release at the second |
| `--detect` | Detect regions on screen and offer them in floating mode |
| `--detect-buttons` | Detect clickable elements on screen (buttons, icons, menu rows) and offer them in floating mode |
| `--detect-regions` | Print what the active detector finds and exit |
| `--print-only` | Print the selected region instead of moving or clicking |
| `--click` | Click wherever the cursor stands right now and exit — the second half of a keyboard-only two-step flow |
| `--dry-run` | Check config, protocols and outputs, then exit |
| `--warp-strategy …` | `auto`, `per-output` or `layout-absolute` cursor motion |
| `--list-outputs`, `--list-globals` | Diagnostics |
| `--help-config` | Every configuration key with its default |
| `-v, --verbose` | Wayland events and warp verification on stderr |

### Modes

Modes are chained; each one narrows the selection and hands it to the next. Backspace steps
back through the whole chain.

| Mode | What it does |
|------|--------------|
| `tile` | A grid of labeled tiles over the scope. Type a label; a single match selects at once. |
| `recursive` | Like `tile`, but a single match **descends** into that tile with a fresh grid, as deep as the cells stay readable. Enter accepts the tile you are on, Backspace climbs one level. The fastest way to reach a small target. |
| `bisect` | Divides the region into four quadrants (`a` `s` `d` `f`), the chosen quadrant divides again. Enter accepts, Backspace undoes. |
| `split` | Arrow keys move the region's edges inward by an eighth per press. Enter accepts. |
| `floating` | Regions given to hintpoint instead of derived from the screen: stdin, config, or `--detect`. |
| `click` | Clicks the center of whatever was selected. Last in the chain. With `general.confirm_before_click = true` it first shows a crosshair and waits for a confirm key: select the point with the keys, then Enter clicks — hands stay off the mouse. |

```sh
hintpoint -o general.modes=recursive,click     # descend, Enter to click
hintpoint -o general.modes=bisect              # quadrants, Enter just moves the pointer
hintpoint -d -o general.modes=tile             # drag: tile to press, tile to release
```

### Floating regions

One `WxH+X+Y` per line on stdin, in global logical coordinates — or output-local with an
`@output:` prefix:

```sh
printf '@eDP-1:800x600+100+50\n1920x1080+1920+0\n' | hintpoint -o general.modes=floating,click
```

The same lines can live in the configuration:

```toml
[[regions]]
rect = "800x600+100+50"
```

### Active window helper

`hintpoint-active-window` prints the focused window as a region, through the compositor's IPC
(sway's `SWAYSOCK`, or the Hyprland socket — which rhine implements too):

```sh
hintpoint-active-window | hintpoint -o general.modes=floating,click
hintpoint-active-window --json
```

### On-screen detection

`--detect` asks the compositor's IPC for the window list when one is available (Hyprland-style
socket), and otherwise falls back to a pixel heuristic on a `zwlr_screencopy` frame. The pixel
pass is useful on sparse desktops; the IPC path is the reliable one.

`--detect-buttons` scans the pixels for click targets instead of whole windows. It is a port
of [wl-kbptr](https://github.com/moverest/wl-kbptr)'s detection: Canny edges, a dilation that
fuses an icon's strokes with its label, then the boxes of the resulting contours minus the
ones its nesting filter drops. Flat icons, text buttons and menu rows without any fill are
found the same way filled buttons are, and it produces the same boxes wl-kbptr does. It needs
`wlr-screencopy` and finds several hundred targets on a full desktop. Combine it with
floating mode to click UI elements directly: the label of a target selects it, and the click
mode fires at once unless `general.confirm_before_click` is on.

```sh
hintpoint --detect-buttons -o general.modes=floating,click
hintpoint --detect-buttons -o general.modes=floating,click -o general.confirm_before_click=false
hintpoint --detect-buttons --detect-regions   # just print what was found
```

## Configuration

`~/.config/hintpoint/config.toml`, every key overridable with `-o`. `hintpoint --help-config`
is the authoritative list.

```toml
[general]
modes = ["tile", "click"]         # the mode chain
start_scope = "all"               # all, cursor, or an output name
confirm_keys = ["enter", "space", "kpenter"]
confirm_before_click = false      # true: select, then Enter clicks (no mouse)
cancellation_status_code = 0      # exit code on Esc

[mode_tile]
label_symbols = "abcdefghijklmnopqrstuvwxyz"   # their count is the grid density
grid_cells = 0                    # or force a cell count per grid level
selectable_bg_color = "#03030344"
unselectable_bg_color = "#22222299"

[mode_click]
button = "left"                   # left, middle, right
```

Colors are `#RGB`, `#RGBA`, `#RRGGBB` or `#RRGGBBAA`.

## Exit codes

| Code | Meaning |
|------|---------|
| 0 | selection completed (or cancelled, see `cancellation_status_code`) |
| 2 | configuration error |
| 3 | the compositor lacks a required protocol |
| 4 | the cursor could not be moved to the selected point |
| 5 | Wayland connection failure |

A click is only ever sent after the compositor confirmed the cursor is at the target.

## Development

```sh
cargo test                                   # 78 unit tests, no compositor needed
cargo build --release --example e2e          # the unattended end-to-end driver
tests/e2e.sh                                 # live suite — takes the keyboard for ~1 min
tests/m5-compositors.sh                      # the same suite on headless sway / labwc / nested niri
```

`tests/e2e.sh` expects the tile geometry live from `tests/tile_expect.py`, so it adapts to
whatever outputs are plugged in. `tests/t2-t7.sh` mutates the output layout with `wlr-randr`
and restores it afterwards.

## License

GPL-3.0-only. The embedded label font is a subset of DejaVu Sans Bold
(`assets/fonts/LICENSE-DejaVu.txt`).
