#!/usr/bin/env python3
"""Compute the tile a label selects, for tests/e2e.sh.

Mirrors build_tiles (src/region/tiles.rs): each output rectangle is gridded into about one
cell per symbol (near-square cells, cells below 8 px are not produced), the symbol budget
shared by area across rectangles, labels over the alphabet with the last character counting
fastest.

    tile_expect.py HINTPOINT LABEL TILE_SIZE [SCOPE]

Prints two lines: `WxH+X+Y NAME` and `CX CY`, exactly what hintpoint --print-only reports.
Exits 1 when the label does not exist for this layout and tile size.
"""
import re
import subprocess
import sys

SYMBOLS = "abcdefghijklmnopqrstuvwxyz"


def layout(hintpoint: str) -> list[tuple[str, int, int, int, int]]:
    """(name, w, h, x, y) of every output, in layout order."""
    text = subprocess.run([hintpoint, "--list-outputs"], check=True, capture_output=True, text=True).stdout
    found = re.findall(r"^\s+(\S+)\s+logical (-?\d+)x(-?\d+)\+(-?\d+)\+(-?\d+)\s", text, re.M)
    return sorted(
        ((n, int(w), int(h), int(x), int(y)) for n, w, h, x, y in found),
        key=lambda o: (o[4], o[3], o[0]),
    )


def rust_round(x: float) -> int:
    """Matches Rust's f64::round (half away from zero), unlike Python's banker's round."""
    return int(x + 0.5) if x >= 0 else int(x - 0.5)


def grid_shape(w: float, h: float, target: int) -> tuple[int, int]:
    cell = max((max(w, 1) * max(h, 1) / target) ** 0.5, 1.0, 8.0)
    cols = max(rust_round(w / cell), 1)
    rows = max(rust_round(h / cell), 1)
    while cols * rows > target and max(cols, rows) > 1:
        if cols >= rows:
            cols -= 1
        else:
            rows -= 1
    return cols, rows


def main() -> int:
    hintpoint, label = sys.argv[1], sys.argv[2]
    # The third argument is the grid density (mode_tile.grid_cells); 0 follows the symbols.
    density = int(sys.argv[3]) if len(sys.argv) > 3 else 0
    scope = sys.argv[4] if len(sys.argv) > 4 else None
    if scope == "all":
        scope = None
    rects = []
    for name, w, h, x, y in layout(hintpoint):
        if scope in (None, name):
            rects.append((x, y, w, h, name))
    if not rects:
        return 1

    target = density if density > 0 else len(SYMBOLS)
    total_area = sum(w * h for _, _, w, h, _ in rects)
    tiles = []
    for x, y, w, h, name in rects:
        share = max(rust_round(w * h / total_area * target), 1)
        cols, rows = grid_shape(w, h, share)
        for row in range(rows):
            for col in range(cols):
                tiles.append(
                    (
                        x + w * col / cols,
                        y + h * row / rows,
                        w / cols,
                        h / rows,
                        name,
                    )
                )
    width, capacity = 1, len(SYMBOLS)
    while capacity < len(tiles):
        width += 1
        capacity *= len(SYMBOLS)

    def tile_label(i: int) -> str:
        chars = []
        rest = i
        for _ in range(width):
            chars.append(SYMBOLS[rest % len(SYMBOLS)])
            rest //= len(SYMBOLS)
        return "".join(reversed(chars))

    # "a>2" means: select tile a, then descend into it twice (recursive mode). A descent only
    # happens while the cells stay readable; deeper levels have no effect. The label "last"
    # selects the final tile of the grid.
    parts = label.split(">")
    index = 0
    if parts[0] == "last":
        if not tiles:
            return 1
        index = len(tiles) - 1
    else:
        for ch in parts[0]:
            if ch not in SYMBOLS:
                return 1
            index = index * len(SYMBOLS) + SYMBOLS.index(ch)
    if index >= len(tiles):
        return 1
    x, y, w, h, name = tiles[index]
    if len(sys.argv) > 5 and sys.argv[5] == "label":
        print(tile_label(index))
        return 0
    descents = int(parts[1]) if len(parts) > 1 else 0
    for _ in range(descents):
        cols, rows = grid_shape(w, h, target)
        if cols < 2 or rows < 2 or w / cols < 8.0:
            break
        w, h = w / cols, h / rows
    print(f"{format_num(w)}x{format_num(h)}+{format_num(x)}+{format_num(y)} {name}")
    print(f"{format_num(x + w / 2)} {format_num(y + h / 2)}")
    return 0


def format_num(value: float) -> str:
    """Matches hintpoint's number(): integers bare, everything else with two decimals."""
    return str(int(value)) if abs(value - round(value)) < 1e-3 else f"{value:.2f}"


if __name__ == "__main__":
    sys.exit(main())
