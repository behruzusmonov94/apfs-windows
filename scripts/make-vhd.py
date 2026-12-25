"""Copies a raw disk image to a fixed VHD, which Windows can attach as a disk.

Usage: make-vhd.py IMAGE OUT.vhd
"""

import os
import shutil
import struct
import sys
import uuid

image, out = sys.argv[1:]
size = os.path.getsize(image)
assert size % 512 == 0

# Disk geometry as defined in the VHD specification's appendix.
sectors = min(size // 512, 65535 * 16 * 255)
if sectors >= 65535 * 16 * 63:
    per_track, heads = 255, 16
    tracks = sectors // per_track
else:
    per_track = 17
    tracks = sectors // per_track
    heads = max((tracks + 1023) // 1024, 4)
    if tracks >= heads * 1024 or heads > 16:
        per_track, heads = 31, 16
        tracks = sectors // per_track
    if tracks >= heads * 1024:
        per_track, heads = 63, 16
        tracks = sectors // per_track

FIXED = 2
footer = bytearray(
    struct.pack(
        ">8sIIQI4sI4sQQHBBII16sB427x",
        b"conectix", 2, 0x10000, 2**64 - 1, 0, b"apfs", 0x10000, b"Wi2k",
        size, size, tracks // heads, heads, per_track, FIXED, 0, uuid.uuid4().bytes, 0,
    )
)
assert len(footer) == 512
footer[64:68] = struct.pack(">I", ~sum(footer) & 0xFFFFFFFF)

shutil.copyfile(image, out)
with open(out, "ab") as f:
    f.write(footer)
