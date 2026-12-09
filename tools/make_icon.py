#!/usr/bin/env python3
"""Draw ra-engine's icon: the letters "RA", sunset orange on a dark,
asphalt-grey rounded square with a sand-coloured border.

Original artwork made of simple strokes (no font, nothing from the game).
Writes, next to this script's ../assets/:
  ra-engine.ico      every size Windows uses (16-256 px, PNG-compressed)
  ra-engine-64.rgba  64x64 raw RGBA, the window icon on other systems
  ra-engine-256.png  a preview
Standard library only:  python3 tools/make_icon.py
"""

import math
import struct
import zlib
from pathlib import Path

ASSETS = Path(__file__).resolve().parent.parent / "assets"
SIZES = [16, 24, 32, 48, 64, 128, 256]

BACKGROUND = (34, 34, 38)
BORDER = (196, 150, 92)
GOLD = (242, 128, 44)

# Letters as strokes on a 256-unit canvas: (points, width). Joins are round.
STROKES = [
    # R: stem, bowl, leg
    ([(44, 186), (44, 70), (92, 70), (112, 84), (114, 102), (104, 120), (84, 128), (44, 128)], 22),
    ([(80, 128), (118, 186)], 22),
    # A
    ([(146, 186), (186, 70), (226, 186)], 22),
    ([(164, 146), (208, 146)], 18),
]


def segment_distance(px, py, ax, ay, bx, by):
    dx, dy = bx - ax, by - ay
    t = max(0.0, min(1.0, ((px - ax) * dx + (py - ay) * dy) / (dx * dx + dy * dy)))
    return math.hypot(px - (ax + t * dx), py - (ay + t * dy))


def in_letters(x, y, boldness):
    for points, width in STROKES:
        for (ax, ay), (bx, by) in zip(points, points[1:]):
            if segment_distance(x, y, ax, ay, bx, by) <= width * boldness / 2:
                return True
    return False


def in_rounded_square(x, y, lo, hi, r):
    cx = min(max(x, lo + r), hi - r)
    cy = min(max(y, lo + r), hi - r)
    return math.hypot(x - cx, y - cy) <= r


def colour_at(x, y, small):
    """The colour at a point of the 256-unit canvas, or None outside.
    Small icons (24 px and less) drop the border ring and draw the letters
    larger, so each stroke gets a few more pixels."""
    if not in_rounded_square(x, y, 6, 250, 44):
        return None
    if not small and not in_rounded_square(x, y, 14, 242, 36):
        return BORDER
    if small:
        # Enlarge the letters about the canvas centre.
        x, y = 128 + (x - 128) / 1.06, 128 + (y - 128) / 1.06
    return GOLD if in_letters(x, y, 0.95 if small else 1.0) else BACKGROUND


def render(size, samples=4):
    """RGBA rows, supersampled samples x samples per pixel."""
    scale = 256 / size
    rows = []
    for py in range(size):
        row = bytearray()
        for px in range(size):
            r = g = b = a = 0
            for sy in range(samples):
                for sx in range(samples):
                    c = colour_at((px + (sx + 0.5) / samples) * scale, (py + (sy + 0.5) / samples) * scale, size <= 24)
                    if c is not None:
                        r, g, b, a = r + c[0], g + c[1], b + c[2], a + 1
            n = samples * samples
            row += bytes((r // a, g // a, b // a, 255 * a // n)) if a else bytes(4)
        rows.append(bytes(row))
    return rows


def png(size, rows):
    def chunk(tag, data):
        return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", zlib.crc32(tag + data))

    raw = b"".join(b"\0" + r for r in rows)
    return (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0))
        + chunk(b"IDAT", zlib.compress(raw, 9))
        + chunk(b"IEND", b"")
    )


def ico(images):
    header = struct.pack("<HHH", 0, 1, len(images))
    offset = len(header) + 16 * len(images)
    entries, data = b"", b""
    for size, blob in images:
        entries += struct.pack("<BBBBHHII", size % 256, size % 256, 0, 0, 1, 32, len(blob), offset + len(data))
        data += blob
    return header + entries + data


def main():
    ASSETS.mkdir(exist_ok=True)
    images = []
    for size in SIZES:
        rows = render(size)
        images.append((size, png(size, rows)))
        if size == 64:
            (ASSETS / "ra-engine-64.rgba").write_bytes(b"".join(rows))
        if size == 256:
            (ASSETS / "ra-engine-256.png").write_bytes(images[-1][1])
    (ASSETS / "ra-engine.ico").write_bytes(ico(images))
    print("wrote", ", ".join(p.name for p in sorted(ASSETS.glob("ra-engine*"))))


if __name__ == "__main__":
    main()
