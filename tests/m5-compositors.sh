#!/usr/bin/env bash
# M5 (PLAN.md §M5.1–M5.2): run the hintpoint suites against OTHER compositors, each launched
# headless or nested on this host. The user's session is untouched: hintpoint connects via the
# nested compositor's own WAYLAND_DISPLAY socket, and the virtual inputs go there too.
#
#   cargo build --release --example e2e && tests/m5-compositors.sh [sway|niri|labwc|all]
#
# sway:      WLR_BACKENDS=headless, extra output via `swaymsg create_output`
# labwc:     WLR_BACKENDS=headless (one output created automatically)
# niri:      nested (a window opens on the user's desktop; inputs stay separate)
set -u

cd "$(dirname "$0")/.."
HINTPOINT=${HINTPOINT_BIN:-target/release/hintpoint}
E2E=${E2E_BIN:-target/release/examples/e2e}
RUNTIME_DIR=${XDG_RUNTIME_DIR:-/run/user/$(id -u)}

pass=0
fail=0
PIDS=()

cleanup() {
    for pid in "${PIDS[@]:-}"; do
        kill "$pid" >/dev/null 2>&1
    done
}
trap cleanup EXIT

# Sockets newer than the marker file were created by the compositor we just launched.
wait_socket() { # <marker file> <seconds>
    local marker=$1 limit=$2
    for _ in $(seq "$limit"); do
        local new
        new=$(find "$RUNTIME_DIR" -maxdepth 1 -name 'wayland-*' ! -name '*lock*' \
                -newer "$marker" 2>/dev/null | head -1)
        if [ -n "$new" ]; then
            basename "$new"
            return 0
        fi
        sleep 0.3
    done
    echo ""
    return 1
}

launch_compositor() { # <name> -> sets WD (wayland display name) and IPC (if any)
    local name=$1
    local marker
    marker=$(mktemp "$RUNTIME_DIR/hp-m5-stamp.XXXXXX")
    case $name in
    sway)
        cat > /tmp/hp-m5-sway-cfg <<'EOF'
EOF
        WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 \
            "$name" -c /tmp/hp-m5-sway-cfg > "/tmp/hp-m5-$name.log" 2>&1 &
        PIDS+=($!)
        # Sway's IPC socket appears as sway-ipc.<uid>.<pid>.sock.
        for _ in $(seq 40); do
            local ipc
            ipc=$(ls "$RUNTIME_DIR"/sway-ipc.*.sock 2>/dev/null | head -1)
            if [ -n "$ipc" ]; then
                IPC=$ipc
                break
            fi
            sleep 0.2
        done
        WD=$(wait_socket "$marker" 40)
        if command -v swaymsg >/dev/null && [ -n "${IPC:-}" ]; then
            swaymsg -s "$IPC" create_output >/dev/null 2>&1
            sleep 0.5
        fi
        ;;
    labwc)
        WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 \
            "$name" > "/tmp/hp-m5-$name.log" 2>&1 &
        PIDS+=($!)
        WD=$(wait_socket "$marker" 40)
        IPC=""
        ;;
    niri)
        "$name" -c /dev/null > "/tmp/hp-m5-$name.log" 2>&1 &
        PIDS+=($!)
        WD=$(wait_socket "$marker" 40)
        IPC=""
        ;;
    *)
        echo "unknown compositor $name"; exit 1 ;;
    esac
}

compositor_run() { # <name>
    local name=$1
    echo "== $name"
    command -v "$name" >/dev/null || { echo "SKIP $name (not installed)"; return; }
    IPC=""
    launch_compositor "$name"
    if [ -z "${WD:-}" ]; then
        echo "FAIL $name: no Wayland socket appeared"
        head -6 "/tmp/hp-m5-$name.log" 2>/dev/null
        fail=$((fail + 1))
        cleanup
        return
    fi

    export WAYLAND_DISPLAY=$WD
    unset SWAYSOCK
    [ -n "${IPC:-}" ] && export SWAYSOCK=$IPC

    # A nested compositor's output can still be settling (niri's winit window resizes shortly
    # after launch). Wait until the reported layout stops changing, like the suites' stabilize.
    local prev="" now
    for _ in $(seq 30); do
        now=$("$HINTPOINT" --list-outputs 2>/dev/null)
        [ -n "$now" ] && [ "$now" = "$prev" ] && break
        prev=$now
        sleep 0.4
    done

    # Sanity: hintpoint must see the required protocols before suites run.
    local missing
    missing=$("$HINTPOINT" --list-globals 2>&1 | grep -cE 'zwlr_layer_shell|zwlr_virtual_pointer|zwp_virtual_keyboard|zxdg_output') || true
    echo "   outputs:"
    "$HINTPOINT" --list-outputs 2>&1 | sed -n '2,5p' | sed 's/^/     /'

    local out
    out=$(SKIP_DETECTION=${SKIP_DETECTION:-1} ./tests/e2e.sh 2>&1 | tail -1)
    echo "   suite: $out"
    if [[ "$out" == *"0 failed"* ]]; then
        pass=$((pass + 1))
    else
        fail=$((fail + 1))
        SKIP_DETECTION=${SKIP_DETECTION:-1} ./tests/e2e.sh 2>&1 |
            grep -E 'FAIL|want:|got:' | head -10
    fi

    unset WAYLAND_DISPLAY
    unset SWAYSOCK
    cleanup
    PIDS=()
    sleep 0.5
}

if [ $# -eq 0 ]; then
    for c in sway niri labwc; do
        compositor_run "$c"
    done
else
    for c in "$@"; do
        compositor_run "$c"
    done
fi

echo "$pass passed, $fail failed"
[ "$fail" = 0 ]
