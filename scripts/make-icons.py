#!/usr/bin/env python3
"""Draws the icons in crates/apfs-tray/icons: a drive, grey without a disk, blue
for reading and with an orange dot for writing."""
import pathlib, struct, zlib

OUT = pathlib.Path(__file__).parent.parent / "crates/apfs-tray/icons"
SAMPLES = 6


def rounded(x, y, left, top, right, bottom, r):
    if not (left <= x <= right and top <= y <= bottom):
        return False
    dx = max(left + r - x, x - (right - r), 0)
    dy = max(top + r - y, y - (bottom - r), 0)
    return dx * dx + dy * dy <= r * r


def colour(x, y, body, dot):
    """Colour at a point of the unit square, or None."""
    if dot:
        d = (x - 0.76) ** 2 + (y - 0.76) ** 2
        if d <= 0.21**2:
            return dot
        if d <= 0.27**2:
            return None  # a gap, so that the dot stands out on any background
    if not rounded(x, y, 0.16, 0.05, 0.84, 0.95, 0.13):
        return None
    if rounded(x, y, 0.29, 0.18, 0.71, 0.31, 0.05) or rounded(x, y, 0.29, 0.41, 0.56, 0.50, 0.04):
        return (255, 255, 255)
    return body


def draw(size, body, dot):
    rows = []
    for py in range(size):
        row = []
        for px in range(size):
            hits = []
            for sy in range(SAMPLES):
                for sx in range(SAMPLES):
                    c = colour((px + (sx + 0.5) / SAMPLES) / size, (py + (sy + 0.5) / SAMPLES) / size, body, dot)
                    if c:
                        hits.append(c)
            n = len(hits)
            row.append(tuple(sum(c[i] for c in hits) // n for i in range(3)) + (255 * n // SAMPLES**2,) if n else (0,) * 4)
        rows.append(row)
    return rows


def png(rows):
    def chunk(kind, data):
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))
    size = len(rows)
    raw = b"".join(b"\0" + b"".join(bytes(p) for p in row) for row in rows)
    head = struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0)
    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", head) + chunk(b"IDAT", zlib.compress(raw, 9)) + chunk(b"IEND", b"")


def bmp(rows):
    size = len(rows)
    pixels = b"".join(bytes((b, g, r, a)) for row in reversed(rows) for r, g, b, a in row)
    mask = bytes((size + 31) // 32 * 4 * size)
    return struct.pack("<IiiHHIIiiII", 40, size, size * 2, 1, 32, 0, 0, 0, 0, 0, 0) + pixels + mask


def ico(name, sizes, body, dot=None):
    images = []
    for size in sizes:
        rows = draw(size, body, dot)
        images.append((size, png(rows) if size > 64 else bmp(rows)))
    offset = 6 + 16 * len(images)
    head = struct.pack("<HHH", 0, 1, len(images))
    for size, data in images:
        head += struct.pack("<BBBBHHII", size % 256, size % 256, 0, 0, 1, 32, len(data), offset)
        offset += len(data)
    (OUT / name).write_bytes(head + b"".join(d for _, d in images))


SMALL = [16, 20, 24, 32, 40, 48, 64]
BLUE = (30, 120, 215)
ico("off.ico", SMALL, (128, 132, 138))
ico("read.ico", SMALL + [256], BLUE)
ico("write.ico", SMALL, BLUE, (240, 130, 20))
