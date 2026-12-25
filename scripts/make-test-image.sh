#!/bin/bash
# Builds an APFS test image on macOS plus a manifest of what macOS itself reads
# from it. Usage: make-test-image.sh OUT_DIR ["APFS"|"Case-sensitive APFS"]
set -euo pipefail
out=$1; fs=${2:-APFS}
mkdir -p "$out"; out=$(cd "$out" && pwd)
img="$out/test.dmg"; mnt="$out/mnt"
[ ! -e "$img" ] || { echo "$img already exists" >&2; exit 1; }
hdiutil create -size 200m -fs "$fs" -volname TestVol -layout GPTSPUD -type UDIF "$img" >/dev/null
mkdir -p "$mnt"
hdiutil attach "$img" -nobrowse -mountpoint "$mnt" >/dev/null
trap 'cd /; hdiutil detach "$mnt" >/dev/null 2>&1 || true' EXIT
cd "$mnt"
mkdir -p docs/deep/a/b/c many z
echo "salom dunyo" > hello.txt
: > empty.txt
echo uz > "O‘zbekcha fayl.txt"
echo cafe > "Café.txt"
echo deep > docs/deep/a/b/c/leaf.txt
dd if=/dev/urandom of=big.bin bs=1m count=40 2>/dev/null
for i in $(seq 1 3000); do echo "file $i" > "many/f$i.txt"; done
dd if=/dev/urandom of=sparse.bin bs=4096 count=1 2>/dev/null
dd if=/dev/urandom of=sparse.bin bs=4096 count=1 seek=1000 conv=notrunc 2>/dev/null
cp -c big.bin clone.bin
dd if=/dev/urandom of=clone.bin bs=4096 seek=77 count=3 conv=notrunc 2>/dev/null
ln -s docs/deep link
ln hello.txt hard.txt
mkdir links names
ln -s ../hello.txt links/file
ln -s ../docs/deep/../deep/a links/dir
ln -s /Volumes/TestVol/docs links/absolute
ln -s missing links/broken
ln -s loop links/loop
# Names Windows cannot represent as they are.
for n in 'a:b.txt' 'savol?.txt' 'nuqta.' "bo'shliq " 'back\slash'; do echo "$n" > "names/$n"; done
xattr -w user.test qiymat hello.txt
# Transparent compression: large (resource fork) and tiny (inline) files.
src=$(mktemp -d)
seq 1 400000 > "$src/large.txt"
head -c 300000 /dev/urandom > "$src/random.bin"
echo "kichik siqilgan fayl kichik siqilgan fayl kichik siqilgan fayl" > "$src/small.txt"
ditto --hfsCompression "$src" z
rm -r "$src"
# The other compression formats, written the way macOS stores them. The manifest
# below comes from the kernel's own decoder, so it checks this encoder too.
/usr/bin/python3 - z <<'PY'
import ctypes, os, struct, sys, zlib
libc = ctypes.CDLL(None, use_errno=True)
comp = ctypes.CDLL("/usr/lib/libcompression.dylib")
comp.compression_encode_buffer.restype = ctypes.c_size_t
LZFSE, LZVN = 0x801, 0x900

def encode(alg, data):
    if alg == "zlib":
        return zlib.compress(data)
    out = ctypes.create_string_buffer(len(data) * 2 + 4096)
    n = comp.compression_encode_buffer(out, ctypes.c_size_t(len(out)), data, ctypes.c_size_t(len(data)), None, alg)
    assert n, "encoder failed"
    return out.raw[:n]

def setx(path, name, value):
    if libc.setxattr(path.encode(), name, value, ctypes.c_size_t(len(value)), 0, 0x20):
        raise OSError(ctypes.get_errno(), "setxattr " + path)

def write(name, kind, size, inline=b"", fork=None):
    path = os.path.join(sys.argv[1], name)
    open(path, "w").close()
    if fork is not None:
        setx(path, b"com.apple.ResourceFork", fork)
    setx(path, b"com.apple.decmpfs", b"fpmc" + struct.pack("<IQ", kind, size) + inline)
    os.chflags(path, 0x20)

def offsets_fork(alg, data):
    chunks = [encode(alg, data[i:i + 65536]) for i in range(0, len(data), 65536)]
    pos, table = 4 * (len(chunks) + 1), []
    for c in chunks + [b""]:
        table.append(pos)
        pos += len(c)
    return struct.pack("<%dI" % len(table), *table) + b"".join(chunks)

def zlib_fork(data):
    chunks = [encode("zlib", data[i:i + 65536]) for i in range(0, len(data), 65536)]
    pos, table = 4 + 8 * len(chunks), b""
    for c in chunks:
        table += struct.pack("<II", pos, len(c))
        pos += len(c)
    body = struct.pack("<I", len(chunks)) + table + b"".join(chunks)
    head = struct.pack(">4I", 0x100, 0x104 + len(body), 4 + len(body), 50).ljust(0x100, b"\0")
    # The kernel rejects forks whose resource map differs from this one.
    tail = bytes(24) + struct.pack(">HHH4sII8x", 0x1C, 0x32, 0, b"cmpf", 10, 0x1FFFF)
    return head + struct.pack(">I", len(body)) + body + tail

small = b"qisqa matn, qisqa matn, qisqa matn. " * 40
large = b"".join(b"%d qator\n" % (i * i) for i in range(40000))
write("t3-zlib", 3, len(small), encode("zlib", small))
write("t3-stored", 3, 5, b"\xffsalom")
write("t4-zlib", 4, len(large), fork=zlib_fork(large))
write("t4-embedded", 4, len(small), fork=zlib_fork(small))
write("t7-lzvn", 7, len(small), encode(LZVN, small))
write("t7-stored", 7, 5, b"\x06salom")
write("t8-lzvn", 8, len(large), fork=offsets_fork(LZVN, large))
write("t11-lzfse", 11, len(small), encode(LZFSE, small))
write("t12-lzfse", 12, len(large), fork=offsets_fork(LZFSE, large))
PY
sync
# Manifest: "sha256  path" for every regular file outside macOS's own folders.
find . \( -name .fseventsd -o -name .Spotlight-V100 -o -name .Trashes \) -prune -o -type f -print0 \
  | xargs -0 shasum -a 256 | sort -k2 > "$out/manifest.txt"
ls -lO z
