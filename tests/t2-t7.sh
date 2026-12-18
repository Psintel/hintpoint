#!/usr/bin/env bash
# T2–T7 (PLAN.md §5): live layout mutations with wlr-randr, each followed by the hintpoint
# suites. WINDOWS WILL MOVE — the original layout is restored at the end (and on Ctrl-C).
#
#   cargo build --release --example e2e && tests/t2-t7.sh [T2|T3|T4|T5|T6|T7|all]
#
# Requires wlr-randr and a compositor that applies runtime output changes (river + rhine do).
set -u

cd "$(dirname "$0")/.."
HINTPOINT=${HINTPOINT_BIN:-target/release/hintpoint}
E2E=${E2E_BIN:-target/release/examples/e2e}

pass=0
fail=0

command -v wlr-randr >/dev/null || { echo "wlr-randr is required"; exit 1; }

# Wait until the reported layout stops changing (mutations settle asynchronously).
stabilize() {
    local a b
    a=$("$HINTPOINT" --list-outputs)
    for _ in $(seq 12); do
        sleep 0.6
        b=$("$HINTPOINT" --list-outputs)
        [ "$a" = "$b" ] && return 0
        a=$b
    done
}

# The original layout, one "name x y" line per output.
declare -a ORIG_NAMES=()
declare -a ORIG_X=()
declare -a ORIG_Y=()
while read -r name x y; do
    ORIG_NAMES+=("$name"); ORIG_X+=("$x"); ORIG_Y+=("$y")
done < <("$HINTPOINT" --list-outputs |
    sed -n 's/^  \([^ ]*\)  *logical [0-9]*x[0-9]*+\(-\{0,1\}[0-9]*\)+\(-\{0,1\}[0-9]*\).*/\1 \2 \3/p')

restore_layout() {
    for i in "${!ORIG_NAMES[@]}"; do
        wlr-randr --output "${ORIG_NAMES[$i]}" --scale 1 --transform normal \
            --pos "${ORIG_X[$i]}","${ORIG_Y[$i]}" >/dev/null 2>&1
    done
    sleep 1.5
}
trap restore_layout EXIT

# Run the print-only suite under the current layout; count the case.
suite_run() { # <case name>
    local name=$1
    local out
    out=$(./tests/e2e.sh 2>&1 | tail -1)
    echo "   suite: $out"
    if [[ "$out" == *"0 failed"* ]]; then
        pass=$((pass + 1))
    else
        fail=$((fail + 1))
        ./tests/e2e.sh 2>&1 | grep -E 'FAIL|want:|got:' | head -12
    fi
}

case_run() { # <case name> <mutate command>
    local name=$1 mutate=$2
    echo "== $name: $mutate"
    if ! bash -c "$mutate"; then
        echo "SKIP $name (wlr-randr rejected the change)"
        restore_layout
        return
    fi
    stabilize
    "$HINTPOINT" --list-outputs | sed -n '2,4p'
    suite_run "$name"
    restore_layout
}

run_one() {
    case "$1" in
    T2) case_run "T2 scale 1.25 on eDP-1" "wlr-randr --output eDP-1 --scale 1.25" ;;
    T3) case_run "T3 negative origin" "wlr-randr --output HDMI-A-1 --pos -1920,0" ;;
    T4) case_run "T4 transform 90 on eDP-1" "wlr-randr --output eDP-1 --transform 90" ;;
    T5) case_run "T5 scale 2 on eDP-1" "wlr-randr --output eDP-1 --scale 2" ;;
    T6) case_run "T6 gap between outputs" "wlr-randr --output eDP-1 --pos 6000,0" ;;
    T7)
        echo "== T7 layout change during a live bisect session"
        "$HINTPOINT" -v -o general.modes=bisect > /tmp/hintpoint-t7.log 2>&1 &
        hp=$!
        sleep 0.8
        "$E2E" tap --type "a" --key-delay 90
        sleep 0.3
        wlr-randr --output eDP-1 --scale 1.25 >/dev/null 2>&1
        sleep 1
        "$E2E" tap --type "a enter" --key-delay 90
        wait "$hp"
        code=$?
        restore_layout
        if [ "$code" = 0 ] && grep -q "restarting the selection" /tmp/hintpoint-t7.log; then
            echo "ok   T7 session restarted and finished on the new layout"
            pass=$((pass + 1))
        else
            echo "FAIL T7 (exit $code)"
            grep -v -E 'wl_output|xdg_output|prefers scale|frame #|cursor on' /tmp/hintpoint-t7.log | tail -8
            fail=$((fail + 1))
        fi
        ;;
    all)
        for t in T2 T3 T4 T5 T6 T7; do
            run_one "$t"
        done
        ;;
    *)
        echo "usage: $0 [T2|T3|T4|T5|T6|T7|all]"; exit 1 ;;
    esac
}

if [ $# -eq 0 ]; then
    for t in T2 T3 T4 T5 T6 T7; do
        run_one "$t"
    done
else
    run_one "$1"
fi

echo "$pass passed, $fail failed"
[ "$fail" = 0 ]
