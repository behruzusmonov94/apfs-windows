"""Checks a mounted test image against the manifest macOS made.

Usage: check-mount.py ROOT MANIFEST

Runs on Windows against a drive opened by `apfs mount`, and on macOS against a
read-only native mount to check this script itself.
"""

import concurrent.futures
import hashlib
import os
import sys

root, manifest = sys.argv[1:]
WINDOWS = os.name == "nt"
SKIP = {".fseventsd", ".Spotlight-V100", ".Trashes"}


def host(name):
    """The name under which Windows shows a macOS file."""
    if not WINDOWS:
        return name
    out = "".join(chr(0xF000 + ord(c)) if c < " " or c in '<>:"|?*\\' else c for c in name)
    if out[-1] in ". ":
        out = out[:-1] + chr(0xF000 + ord(out[-1]))
    return out


expected = {}
with open(manifest, encoding="utf-8") as f:
    for line in f:
        digest, path = line.rstrip("\n").split("  ", 1)
        # shasum marks names containing a backslash this way.
        if digest.startswith("\\"):
            digest, path = digest[1:], path.replace("\\\\", "\\")
        expected[os.path.join(*map(host, path.split("/")[1:]))] = digest

found = set()
for folder, dirs, files in os.walk(root):
    if os.path.samefile(folder, root):
        dirs[:] = [d for d in dirs if d not in SKIP]
    for name in files:
        path = os.path.join(folder, name)
        if not os.path.islink(path):
            found.add(os.path.relpath(path, root))
assert found == set(expected), f"different files: {sorted(found ^ set(expected))[:10]}"


def check(item):
    path, digest = item
    with open(os.path.join(root, path), "rb") as f:
        data = f.read()
    assert len(data) == os.path.getsize(os.path.join(root, path)), path
    assert hashlib.sha256(data).hexdigest() == digest, path


with concurrent.futures.ThreadPoolExecutor(8) as pool:
    list(pool.map(check, expected.items()))

# Unaligned random access through the operating system's cache.
with open(os.path.join(root, "big.bin"), "rb") as f:
    whole = f.read()
with open(os.path.join(root, "big.bin"), "rb", buffering=0) as f:
    for offset in range(1, len(whole), 3_333_333):
        f.seek(offset)
        assert f.read(5000) == whole[offset : offset + 5000], offset

links = os.path.join(root, "links")
with open(os.path.join(links, "file"), "rb") as f:
    assert f.read() == b"salom dunyo\n"
assert os.path.isfile(os.path.join(links, "dir", "b", "c", "leaf.txt"))
assert os.path.islink(os.path.join(links, "broken")) and not os.path.exists(os.path.join(links, "broken"))
if WINDOWS:
    assert os.path.isdir(os.path.join(links, "absolute"))
    assert os.path.isfile(os.path.join(root, "HELLO.TXT"))

for what, change in {
    "create": lambda: open(os.path.join(root, "new.txt"), "w"),
    "write": lambda: open(os.path.join(root, "hello.txt"), "r+"),
    "delete": lambda: os.remove(os.path.join(root, "hello.txt")),
    "rename": lambda: os.rename(os.path.join(root, "hello.txt"), os.path.join(root, "x.txt")),
    "mkdir": lambda: os.mkdir(os.path.join(root, "newdir")),
}.items():
    try:
        change()
    except OSError:
        continue
    raise AssertionError(f"{what} succeeded on a read-only drive")

print(f"OK: {len(expected)} files match")
