#!/usr/bin/env bash
# Live end-to-end tests for hintpoint. Needs a running wlroots-style compositor with
# zwp_virtual_keyboard_manager_v1, and maps hintpoint's overlays on every run: each case takes
# the keyboard for about a second.
#
#   cargo build --release --example e2e && tests/e2e.sh
#
# Every "all" case runs with --print-only: nothing is moved or clicked. The real click needs the
# target window and is driven separately:
#
#   tests/e2e.sh click            # CLICK_OUTPUT=eDP-1 to choose the output
#
# Expected geometry is derived from the live layout (tests/tile_expect.py), so the suite works
# with any number of outputs in any arrangement.
set -u

cd "$(dirname "$0")/.."
HINTPOINT=${HINTPOINT_BIN:-target/release/hintpoint}
E2E=${E2E_BIN:-target/release/examples/e2e}
ACTIVE=${ACTIVE_BIN:-target/release/hintpoint-active-window}
EXPECT="python3 tests/tile_expect.py $HINTPOINT"
# Grid density for the tile expectations; 0 follows the label symbols.
DENSITY=${GRID_DENSITY:-0}

pass=0
fail=0
skip=0

# expect <name> <exit code> <expected stdout, lines separated by |> <keys> -- <hintpoint args...>
expect() {
    expect_in "" "$@"
}

# expect_in <stdin feed> <name> <exit code> <expected stdout |> <keys> -- <hintpoint args...>
expect_in() {
    local feed=$1 name=$2 want_code=$3 want_out=$4 keys=$5
    shift 5
    [ "$1" = "--" ] && shift
    local out code
    # -c /dev/null keeps the user's own configuration out of the tests.
    out=$("$E2E" keys --type "$keys" --feed "$feed" -- "$HINTPOINT" -c /dev/null "$@" 2>/tmp/hintpoint-e2e.log)
    code=$?
    if [ "$code" = "$want_code" ] && [ "$out" = "${want_out//|/$'\n'}" ]; then
        echo "ok   $name"
        pass=$((pass + 1))
    else
        echo "FAIL $name"
        echo "     exit $code, want $want_code"
        echo "     got:  $(echo "$out" | tr '\n' '|')"
        echo "     want: $want_out"
        echo "     log:  $(grep -v -E 'wl_output|xdg_output|prefers scale|\] output ' /tmp/hintpoint-e2e.log | tail -8 | tr '\n' '|')"
        fail=$((fail + 1))
    fi
}

# skip <name>
skip_case() {
    echo "skip $1"
    skip=$((skip + 1))
}

# A button that a killed hintpoint left held makes the compositor eat button pairs. One
# click through a fresh virtual pointer resets that state.
unstick_buttons() {
    "$E2E" warp 100 100 --button 272 >/dev/null 2>&1
    sleep 0.1
}

# Wait until the reported layout stops changing (mutations settle asynchronously).
stabilize() {
    local a b
    a=$("$HINTPOINT" --list-outputs)
    for _ in $(seq 10); do
        sleep 0.7
        b=$("$HINTPOINT" --list-outputs)
        [ "$a" = "$b" ] && return 0
        a=$b
    done
}

# has_output NAME
has_output() {
    "$HINTPOINT" --list-outputs 2>/dev/null | grep -q "  $1 "
}

# Format a (possibly fractional) coordinate the way hintpoint's number() does.
fmt() {
    awk -v v="$1" 'BEGIN { printf (v == int(v)) ? "%d" : "%.2f", v }'
}

# The tile the label selects on the scope, as hintpoint --print-only reports it.
# $EXPECT is a command line, deliberately unquoted so it splits into words.
want_tile() { # <label> <density: 0 follows the symbols> <scope or all>
    local out
    out=$($EXPECT "$1" "$2" "$3" 2>/dev/null)
    printf '%s' "${out//$'\n'/|}"
}

# Center of a tile, just the point.
want_point() { # <label> <density> <scope or all>
    $EXPECT "$1" "$2" "$3" 2>/dev/null | sed -n 2p
}

case "${1:-all}" in
click)
    # A real click, verified by a fullscreen window that prints where it was hit.
    #
    # rhine (and hyprland-like compositors) place new windows on the output the cursor hovers,
    # ignoring the fullscreen request's output, so the cursor is parked on the target output
    # first.
    click_output=${CLICK_OUTPUT:-eDP-1}
    if ! has_output "$click_output"; then
        skip_case "click (no output $click_output today)"
        exit 1
    fi
    # Center of tile "bh" on the scope output.
    click_point=$(want_point b ${DENSITY:-0} "$click_output")
    want_global=$(printf "(%.1f,%.1f)" $click_point)

    unstick_buttons
    "$E2E" warp $click_point >/dev/null 2>&1 || { echo "FAIL click: warp refused"; exit 1; }
    "$E2E" target --output "$click_output" --seconds 20 > /tmp/hintpoint-e2e-target.log 2>&1 &
    target_pid=$!
    for _ in $(seq 100); do
        grep -q -E '^READY|^WRONG-OUTPUT' /tmp/hintpoint-e2e-target.log && break
        sleep 0.05
    done
    if grep -q '^WRONG-OUTPUT' /tmp/hintpoint-e2e-target.log; then
        echo "FAIL click: the compositor placed the target on another output"
        cat /tmp/hintpoint-e2e-target.log
        kill $target_pid
        fail=$((fail + 1))
    else
        "$E2E" keys --type "b" -- "$HINTPOINT" -c /dev/null --scope "$click_output" \
            -o general.warp_strategy=per-output > /tmp/hintpoint-e2e.log 2>&1
        hp_code=$?
        for _ in $(seq 100); do
            grep -q -E '^RELEASE|^TIMEOUT' /tmp/hintpoint-e2e-target.log && break
            sleep 0.05
        done
        wait $target_pid
        target_code=$?
        if [ "$hp_code" = 0 ] && [ "$target_code" = 0 ] &&
           grep -q "PRESS.*global=$want_global" /tmp/hintpoint-e2e-target.log &&
           grep -q "RELEASE.*global=$want_global" /tmp/hintpoint-e2e-target.log; then
            echo "ok   click lands on the target window at $want_global"
            pass=$((pass + 1))
        else
            echo "FAIL click"
            echo "     hintpoint exit $hp_code, target exit $target_code, wanted $want_global"
            echo "     hintpoint log: $(grep -v -E 'wl_output|xdg_output|prefers scale|\] output |frame #' /tmp/hintpoint-e2e.log | tail -8 | tr '\n' '|')"
            echo "     target log: $(tr '\n' '|' < /tmp/hintpoint-e2e-target.log)"
            fail=$((fail + 1))
        fi
    fi
    ;;
pipeline)
    # The M3 pipeline: the active window's geometry feeds floating mode, and hintpoint really
    # clicks the center of that window. The e2e target is the active window here.
    pipe_output=${CLICK_OUTPUT:-eDP-1}
    if ! has_output "$pipe_output" || [ ! -x "$ACTIVE" ]; then
        skip_case "pipeline (needs output $pipe_output and a built $ACTIVE)"
        exit 1
    fi
    center=$("$HINTPOINT" --list-outputs |
        sed -n "s/^  $pipe_output  *logical \([0-9]*\)x\([0-9]*\)+\(-\{0,1\}[0-9]*\)+\(-\{0,1\}[0-9]*\).*/\1 \2 \3 \4/p" |
        awk '{printf "%d %d", $3 + $1 / 2, $4 + $2 / 2}')
    unstick_buttons
    "$E2E" warp $center >/dev/null 2>&1
    "$E2E" target --output "$pipe_output" --seconds 20 > /tmp/hintpoint-e2e-target.log 2>&1 &
    target_pid=$!
    for _ in $(seq 100); do
        grep -q '^READY' /tmp/hintpoint-e2e-target.log && break
        sleep 0.05
    done
    # The target is fullscreen and focused now: the helper must report exactly its rect.
    region=$("$ACTIVE")
    echo "active window reported as: $region"
    out=$("$E2E" keys --type "a" --feed "$region" -- "$HINTPOINT" -c /dev/null \
        --scope "$pipe_output" -o general.modes=floating,click 2>/tmp/hintpoint-e2e.log)
    hp_code=$?
    for _ in $(seq 100); do
        grep -q -E '^RELEASE|^TIMEOUT' /tmp/hintpoint-e2e-target.log && break
        sleep 0.05
    done
    wait $target_pid
    target_code=$?
    # The click lands at the center of the region clipped to the scope: rhine reports window
    # rects that may spill past the output, and invariant I1 keeps the click on the output.
    rw=${region%%x*}; rest=${region#*x}
    rh=${rest%%+*}; rest=${rest#*+}
    rx=${rest%%+*}; ry=${rest##*+}
    read -r ref_w ref_h ref_x ref_y <<< "$("$HINTPOINT" --list-outputs |
        sed -n "s/^  $pipe_output  *logical \([0-9]*\)x\([0-9]*\)+\(-\{0,1\}[0-9]*\)+\(-\{0,1\}[0-9]*\).*/\1 \2 \3 \4/p")"
    ccx=$(awk -v rx="$rx" -v rw="$rw" -v ox="$ref_x" -v ow="$ref_w" \
        'BEGIN { x0 = rx > ox ? rx : ox; x1 = rx + rw < ox + ow ? rx + rw : ox + ow; printf "%.1f", (x0 + x1) / 2 }')
    ccy=$(awk -v ry="$ry" -v rh="$rh" -v oy="$ref_y" -v oh="$ref_h" \
        'BEGIN { y0 = ry > oy ? ry : oy; y1 = ry + rh < oy + oh ? ry + rh : oy + oh; printf "%.1f", (y0 + y1) / 2 }')
    # The target's surface starts at its output's origin, so local == global minus that origin.
    lcx=$(awk "BEGIN{printf \"%.1f\", $ccx - $ref_x}"); lcy=$(awk "BEGIN{printf \"%.1f\", $ccy - $ref_y}")
    if [ "$hp_code" = 0 ] && [ "$target_code" = 0 ] &&
       grep -q "PRESS button=272 local=($lcx,$lcy) global=($ccx,$ccy)" \
           /tmp/hintpoint-e2e-target.log; then
        echo "ok   pipeline clicks the center of the active window"
        pass=$((pass + 1))
    else
        echo "FAIL pipeline"
        echo "     hintpoint exit $hp_code, target exit $target_code, got: $(echo "$out" | tr '\n' '|')"
        echo "     region: '$region' -> expect local=($lcx,$lcy) global=($ccx,$ccy)"
        echo "     hintpoint log: $(grep -v -E 'wl_output|xdg_output|prefers scale|\] output |frame #|cursor on' /tmp/hintpoint-e2e.log | tail -8 | tr '\n' '|')"
        echo "     target log: $(tr '\n' '|' < /tmp/hintpoint-e2e-target.log)"
        fail=$((fail + 1))
    fi
    ;;
drag)
    # A real drag: the button is pressed at tile "aa" and released at tile "bh" of the same
    # output, across a full second selection pass.
    drag_output=${CLICK_OUTPUT:-eDP-1}
    if ! has_output "$drag_output"; then
        skip_case "drag (no output $drag_output today)"
        exit 1
    fi
    read -r ref_w ref_h ref_x ref_y <<< "$("$HINTPOINT" --list-outputs |
        sed -n "s/^  $drag_output  *logical \([0-9]*\)x\([0-9]*\)+\(-\{0,1\}[0-9]*\)+\(-\{0,1\}[0-9]*\).*/\1 \2 \3 \4/p")"
    # Tile centers: a = top-left tile, x = the last tile.
    press_point=$(want_point a ${DENSITY:-0} "$drag_output")
    release_point=$(want_point x ${DENSITY:-0} "$drag_output")
    want_press=$(printf "(%.1f,%.1f)" $press_point)
    want_release=$(printf "(%.1f,%.1f)" $release_point)

    unstick_buttons
    "$E2E" warp $press_point >/dev/null 2>&1
    "$E2E" target --output "$drag_output" --seconds 25 > /tmp/hintpoint-e2e-target.log 2>&1 &
    target_pid=$!
    for _ in $(seq 100); do
        grep -q '^READY' /tmp/hintpoint-e2e-target.log && break
        sleep 0.05
    done
    "$E2E" keys --delay 700 --key-delay 90 --type "a wait600 x" -- "$HINTPOINT" -c /dev/null \
        --scope "$drag_output" -d > /tmp/hintpoint-e2e.log 2>&1
    hp_code=$?
    for _ in $(seq 200); do
        grep -q -E '^RELEASE.*global|^TIMEOUT' /tmp/hintpoint-e2e-target.log && break
        sleep 0.05
    done
    wait $target_pid
    target_code=$?
    if [ "$hp_code" = 0 ] && [ "$target_code" = 0 ] &&
       grep -q "PRESS.*global=$want_press" /tmp/hintpoint-e2e-target.log &&
       grep -q "RELEASE.*global=$want_release" /tmp/hintpoint-e2e-target.log; then
        echo "ok   drag presses at $want_press and releases at $want_release"
        pass=$((pass + 1))
    else
        echo "FAIL drag"
        echo "     hintpoint exit $hp_code, target exit $target_code"
        echo "     wanted press $want_press, release $want_release"
        echo "     hintpoint log: $(grep -v -E 'wl_output|xdg_output|prefers scale|\] output |frame #|cursor on' /tmp/hintpoint-e2e.log | tail -10 | tr '\n' '|')"
        echo "     target log: $(tr '\n' '|' < /tmp/hintpoint-e2e-target.log)"
        fail=$((fail + 1))
    fi
    ;;
all)
    # The tests below type tile labels. Labels and their geometry come from the live layout;
    # every case selects on eDP-1, which this suite treats as the reference output.
    # Reference output: eDP-1 on the dev machine, otherwise the first output listed.
    REF=eDP-1
    if ! has_output $REF; then
        REF=$("$HINTPOINT" --list-outputs | sed -n 's/^  \([^ ]*\)  *logical .*/\1/p' | head -1)
    fi

    if [ "$($HINTPOINT --list-outputs | grep -c '^  ')" -ge 2 ]; then
        # With two outputs in scope, "x" is the last tile of the whole layout: it must land on
        # the output that comes second in layout order, never on the first.
        last_label=$($EXPECT last ${DENSITY:-0} all label 2>/dev/null | tail -1)
        want=$(want_tile "$last_label" ${DENSITY:-0} all)
        second=$($EXPECT "$last_label" ${DENSITY:-0} all | sed -n '1s/.* //p')
        expect "print-only selects the last tile of the whole layout ($second)" 0 "$want" \
            "$last_label" -- --print-only
        expect "scope by output name" 0 "$(want_tile b ${DENSITY:-0} $REF)" "b" \
            -- --print-only --scope $REF
    else
        expect "print-only selects a tile on the single output" 0 "$(want_tile b ${DENSITY:-0} all)" \
            "b" -- --print-only
        expect "scope by output name" 0 "$(want_tile b ${DENSITY:-0} $REF)" "b" \
            -- --print-only --scope $REF
        skip_case "second output (only one output today)"
    fi
    expect "a chain without click mode reports the selected tile" 0 "$(want_tile b ${DENSITY:-0} $REF)" \
        "b" -- --print-only --scope $REF -o general.modes=tile
    # An explicit grid density: 8 cells on a 1080p output -> a 4x2 grid of 480x540 tiles.
    want=$($EXPECT 'b' 8 $REF 2>/dev/null | tr '\n' '|'); want=${want%|}
    expect "grid density override changes the grid" 0 "$want" "b" \
        -- --print-only --scope $REF -o mode_tile.grid_cells=8
    # A custom confirm key: d confirms instead of typing, so two descents plus d click the
    # level-three tile.
    want=$($EXPECT 'a>2' ${DENSITY:-0} $REF 2>/dev/null | tr '\n' '|'); want=${want%|}
    expect "a custom confirm key accepts the selection" 0 "$want" "a a a d" \
        -- --print-only --scope $REF -o general.modes=recursive,click -o general.confirm_keys=d
    # Recursive mode: three descents into tile a, Enter accepts the smallest tile. The
    # expected geometry comes from the helper (a>2 = tile a descended twice).
    want=$($EXPECT 'a>2' ${DENSITY:-0} $REF 2>/dev/null | tr '\n' '|')
    want=${want%|}
    expect "recursive descends twice and Enter clicks the small tile" 0 "$want" "a a a enter" \
        -- --print-only --scope $REF -o general.modes=recursive,click
    # Backspace undoes the descent (restoring the saved prefix); Enter then re-accepts the
    # level-one tile. 'a backspace enter' must report exactly what plain 'a' reports.
    expect "recursive Backspace climbs back, Enter accepts the level tile" 0 \
        "$(want_tile a ${DENSITY:-0} $REF)" \
        "a backspace enter" -- --print-only --scope $REF -o general.modes=recursive
    expect "Esc cancels without printing" 0 '' "z esc" -- --print-only --scope $REF
    expect "Esc returns the configured code" 7 '' "esc" -- --print-only -o general.cancellation_status_code=7
    # Keys after the selection ends are ignored: "b" finishes the session, the rest do
    # nothing (with single-character labels there are no multi-match groups to Enter on).
    expect "keys after the selection ends are ignored" 0 "$(want_tile b ${DENSITY:-0} $REF)" \
        "b z enter esc" -- --print-only --scope $REF
    expect "an unknown output is a configuration error" 2 '' "b h" -- --print-only --scope nope-1
    expect "an unknown mode is a configuration error" 2 '' "" -- --print-only -o general.modes=tile,nope

    # Bisect: `a` keeps the top-left quadrant, `f` the bottom-right of that; Enter hands the
    # quadrant to the click mode, which reports its center. Derived from the output's size.
    read -r ref_w ref_h ref_x ref_y <<< "$("$HINTPOINT" --list-outputs |
        sed -n "s/^  $REF  *logical \([0-9.]*\)x\([0-9.]*\)+\(-\{0,1\}[0-9.]*\)+\(-\{0,1\}[0-9.]*\).*/\1 \2 \3 \4/p")"
    qw=$(fmt $(awk -v w="$ref_w" 'BEGIN{printf "%.6f", w / 4}')); qh=$(fmt $(awk -v h="$ref_h" 'BEGIN{printf "%.6f", h / 4}'))
    # 'a' takes the top-left quadrant, 'f' its bottom-right: x and y shift by one quarter.
    qx=$(fmt $(awk -v a="$ref_x" -v w="$ref_w" 'BEGIN{printf "%.6f", a + w / 4}')); qy=$(fmt $(awk -v a="$ref_y" -v h="$ref_h" 'BEGIN{printf "%.6f", a + h / 4}'))
    want="${qw}x${qh}+${qx}+${qy} $REF|$(fmt $(awk -v a="$ref_x" -v w="$ref_w" 'BEGIN{printf "%.6f", a + w / 4 + w / 8}')) $(fmt $(awk -v a="$ref_y" -v h="$ref_h" 'BEGIN{printf "%.6f", a + h / 4 + h / 8}'))"
    expect "bisect divides into quadrants and hands one to click" 0 "$want" "a f enter" \
        -- --print-only --scope $REF -o general.modes=bisect,click
    # Backspace undoes the second quadrant: the top-left quadrant remains when Enter arrives.
    hw=$(fmt $(awk -v w="$ref_w" 'BEGIN{printf "%.6f", w / 2}')); hh=$(fmt $(awk -v h="$ref_h" 'BEGIN{printf "%.6f", h / 2}'))
    hcxf=$(fmt $(awk -v a="$ref_x" -v w="$ref_w" 'BEGIN{printf "%.6f", a + w / 4}')); hcyf=$(fmt $(awk -v a="$ref_y" -v h="$ref_h" 'BEGIN{printf "%.6f", a + h / 4}'))
    want="${hw}x${hh}+${ref_x}+${ref_y} $REF|${hcxf} ${hcyf}"
    expect "bisect Backspace undoes a quadrant" 0 "$want" "a f backspace enter" \
        -- --print-only --scope $REF -o general.modes=bisect,click
    # A terminal bisect moves the cursor to the quadrant's center and reports it.
    want="${hw}x${hh}+${ref_x}+${ref_y} $REF|${hcxf} ${hcyf}"
    expect "terminal bisect moves to the quadrant" 0 "$want" "a enter" \
        -- --print-only --scope $REF -o general.modes=bisect
    # Split: Left keeps the left part (the right edge moves in an eighth), Down keeps the
    # bottom part; Enter hands the rest to click.
    sw=$(fmt $(awk -v w="$ref_w" 'BEGIN{printf "%.6f", w - w / 8}')); sh=$(fmt $(awk -v h="$ref_h" 'BEGIN{printf "%.6f", h - h / 8}'))
    sy=$(fmt $(awk -v a="$ref_y" -v h="$ref_h" 'BEGIN{printf "%.6f", a + h / 8}'))
    y_center=$(fmt $(awk -v a="$ref_y" -v h="$ref_h" 'BEGIN{printf "%.6f", a + h / 8 + (h - h / 8) / 2}'))
    want="${sw}x${sh}+${ref_x}+${sy} $REF|$(fmt $(awk -v a="$ref_x" -v w="$ref_w" 'BEGIN{printf "%.6f", a + (w - w / 8) / 2}')) $y_center"
    expect "split carves the region with the arrows" 0 "$want" "left down enter" \
        -- --print-only --scope $REF -o general.modes=split,click
    sx=$(fmt $(awk -v a="$ref_x" -v w="$ref_w" 'BEGIN{printf "%.6f", a + w / 8}'))
    want="${sw}x${ref_h}+${sx}+${ref_y} $REF|$(fmt $(awk -v a="$ref_x" -v w="$ref_w" 'BEGIN{printf "%.6f", a + w / 8 + (w - w / 8) / 2}')) $(fmt $(awk -v a="$ref_y" -v h="$ref_h" 'BEGIN{printf "%.6f", a + h / 2}'))"
    expect "terminal split moves to the region center" 0 "$want" "right enter" \
        -- --print-only --scope $REF -o general.modes=split

    # Floating: regions arrive on stdin in output-local coordinates; labels run in order,
    # so typing 'b' selects the second one. The driver feeds stdin with --feed. The regions
    # are derived from the output's size: a nested compositor's window can be small, and a
    # region poking out of the output would be clipped.
    r1w=$(awk -v w="$ref_w" 'BEGIN{printf "%d", w / 3}'); r1h=$(awk -v h="$ref_h" 'BEGIN{printf "%d", h / 3}')
    r1x=$(awk -v w="$ref_w" 'BEGIN{printf "%d", w / 10}'); r1y=$(awk -v h="$ref_h" 'BEGIN{printf "%d", h / 8}')
    r2w=$(awk -v w="$ref_w" 'BEGIN{printf "%d", w / 4}'); r2h=$(awk -v h="$ref_h" 'BEGIN{printf "%d", h / 4}')
    r2x=$(awk -v w="$ref_w" 'BEGIN{printf "%d", w / 2}'); r2y=$(awk -v h="$ref_h" 'BEGIN{printf "%d", h / 2}')
    feeds="@${REF}:${r1w}x${r1h}+${r1x}+${r1y}
@${REF}:${r2w}x${r2h}+${r2x}+${r2y}"
    want="${r2w}x${r2h}+$((ref_x + r2x))+$((ref_y + r2y)) $REF|$(fmt $(awk -v a="$ref_x" -v x="$r2x" -v w="$r2w" 'BEGIN{printf "%.4f", a + x + w / 2}')) $(fmt $(awk -v a="$ref_y" -v y="$r2y" -v h="$r2h" 'BEGIN{printf "%.4f", a + y + h / 2}'))"
    expect_in "$feeds" "floating selects the region typed by label" 0 "$want" "b" \
        -- --print-only --scope $REF -o general.modes=floating,click
    # Without piped regions the configuration's [[regions]] apply — none here, so the session
    # refuses to start with a clear error.
    expect "floating without regions is a configuration error" 2 '' "" \
        -- --print-only --scope $REF -o general.modes=floating,click

    # Detection: the compositor's window list feeds floating mode. This case is rhine-specific
    # (zcode window + rhinectl IPC); M5 runs against other compositors skip it.
    if [ "${SKIP_DETECTION:-0}" = 0 ]; then
    zcode_rect=$(rhinectl -j clients 2>/dev/null | python3 -c '
import json, subprocess, sys
clients = json.load(sys.stdin)
outputs = []for line in subprocess.run(["./'$HINTPOINT'", "--list-outputs"], capture_output=True, text=True).stdout.splitlines():
    parts = line.split()
    if len(parts) >= 3 and parts[1] == "logical":
        geo = parts[2]
        w, h, x, y = [int(v) for v in geo.replace("x", "+").split("+")]
        outputs.append((parts[0], x, y, w, h))
for index, c in enumerate(clients):
    if c.get("class") == "zcode" and c.get("mapped") and not c.get("hidden") \\
            and c.get("size", [0, 0])[0] > 1 and c.get("size", [0, 0])[1] > 1:
        x, y = c["at"]; w, h = c["size"]
        label = ""
        n = index
        while True:
            label += chr(ord("a") + n % 26)
            n //= 26
            if n == 0:
                break
        cx, cy = x + w / 2, y + h / 2
        name = next((o[0] for o in outputs if o[1] <= cx < o[1] + o[3] and o[2] <= cy < o[2] + o[4]), "?")
        print(f"{int(w)}x{int(h)}+{int(x)}+{int(y)} {name}|{cx:.2f} {cy:.2f} {label}")
        break
')
    if [ -z "$zcode_rect" ]; then
        skip_case "detection (no zcode window found)"
    else
        want=$(echo "$zcode_rect" | awk '{printf "%s %s %s %s", $1, $2, $3, $4}')
        keys=$(echo "$zcode_rect" | awk '{print $5}')
        # Lead-in backspaces clear any prefix a collided user keystroke left behind.
        expect "detection feeds floating mode with the real windows" 0 "$want" \
            "backspace backspace backspace backspace $keys" \
            -- --print-only -o general.modes=floating,click --detect
    fi
    else
        skip_case "detection (not on rhine)"
    fi

    # The cursor scope, made deterministic: park the pointer at the center of the reference
    # output, then the session must start there without --scope.
    center=$("$HINTPOINT" --list-outputs |
        sed -n "s/^  $REF  *logical \([0-9]*\)x\([0-9]*\)+\(-\{0,1\}[0-9]*\)+\(-\{0,1\}[0-9]*\).*/\1 \2 \3 \4/p" |
        awk '{printf "%d %d", $3 + $1 / 2, $4 + $2 / 2}')
    "$E2E" warp $center >/dev/null 2>&1
    out=$("$E2E" keys --type "b" -- "$HINTPOINT" -c /dev/null --print-only --scope cursor 2>/tmp/hintpoint-e2e.log)
    code=$?
    started_on=$(sed -n 's/.*selection starts on \([^ ]*\) .*/\1/p' /tmp/hintpoint-e2e.log)
    want=$(want_tile b ${DENSITY:-0} $REF)
    if [ "$code" = 0 ] && [ "$out" = "${want//|/$'\n'}" ] && [ "$started_on" = "$REF" ]; then
        echo "ok   cursor scope selects in the output under the pointer ($started_on)"
        pass=$((pass + 1))
    else
        echo "FAIL cursor scope"
        echo "     exit $code, started on '$started_on', got: $(echo "$out" | tr '\n' '|')"
        fail=$((fail + 1))
    fi
    ;;
esac

echo "$pass passed, $fail failed, $skip skipped"
[ "$fail" = 0 ]
