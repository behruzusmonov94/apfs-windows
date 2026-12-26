"""Treats a drive opened by the Windows service badly: fills it up, and unplugs
its disk again and again while programs write to it. Measures the speed too.

Usage (as Administrator): check-rough.py APFS_EXE VHD VOLUME MANIFEST

The VHD must hold an empty volume. MANIFEST gets the SHA-256 and macOS path of
the files on it at the end, for checking on a Mac.
"""

import concurrent.futures
import errno
import faulthandler
import hashlib
import os
import random
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import time

apfs, vhd, volume, manifest = sys.argv[1:]
vhd = os.path.abspath(vhd)
LOG = os.path.join(os.environ["ProgramFiles"], "APFS for Windows", "log.txt")
MB = 1 << 20
seen = 0
# Something that hangs is a bug too; show where.
faulthandler.dump_traceback_later(400, exit=True)


def powershell(command):
    subprocess.run(["powershell", "-NoProfile", "-Command", command], check=True, timeout=120)


def plug_in():
    powershell(f"$ErrorActionPreference = 'Stop'; Mount-DiskImage '{vhd}' | Out-Null")


def unplug():
    powershell(f"$ErrorActionPreference = 'Stop'; Dismount-DiskImage '{vhd}' | Out-Null")


def log():
    with open(LOG, encoding="utf-8", errors="replace") as f:
        return f.read().splitlines()


def drive():
    """Waits until the volume is open for writing, and returns its drive."""
    global seen
    for _ in range(240):
        lines = log()
        for i in range(seen, len(lines)):
            found = re.search(rf"{volume}: opened at (\w:) for reading and writing$", lines[i])
            if found:
                seen = i + 1
                return found[1] + "\\"
        time.sleep(0.25)
    raise AssertionError("the drive did not appear")


def digest(path):
    with open(path, "rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def fill(top):
    """A full disk refuses more, keeps what it has, and works again after deleting."""
    piece = random.Random(1).randbytes(MB)
    for attempt in range(2):
        path, written = f"{top}full{attempt}.bin", 0
        try:
            with open(path, "wb", buffering=0) as f:
                while True:
                    written += f.write(piece)
        except OSError as e:
            assert e.errno == errno.ENOSPC, e
        print(f"Full after {written / MB:.0f} MB", flush=True)
        assert written > 500 * MB
        try:
            shutil.copy(sys.executable, f"{top}more.exe")
            raise AssertionError("copied a file to a full disk")
        except OSError as e:
            assert e.errno == errno.ENOSPC, e
        with open(path, "rb") as f:
            for _ in range(written // MB):
                assert f.read(MB) == piece, "a full disk changed its contents"
        for name in os.listdir(top):
            if name.startswith(("full", "more")):
                os.remove(top + name)
        time.sleep(5)
        with open(f"{top}after{attempt}.txt", "wb") as f:
            f.write(b"works again")


def writer(top, n, synced, stop):
    """Writes files until the disk is gone. Those in `synced` must survive."""
    rng = random.Random(f"{top}{n}{time.time()}")
    count = 0
    while not stop.is_set():
        count += 1
        name = f"writer{n}\\{rng.randrange(60)}.bin"
        data = rng.randbytes(rng.randrange(1, 1 << rng.randrange(8, 23)))
        # Until the next sync either version may be there.
        synced.pop(name, None)
        try:
            with open(top + name, "wb") as f:
                f.write(data)
                if rng.random() < 0.5:
                    f.flush()
                    os.fsync(f.fileno())
                    synced[name] = hashlib.sha256(data).hexdigest()
        except OSError:
            return count
    return count


def pull(top, rounds):
    kept = {n: {} for n in range(4)}
    for n in kept:
        os.mkdir(f"{top}writer{n}")
    time.sleep(6)
    for i in range(rounds):
        stop = threading.Event()
        with concurrent.futures.ThreadPoolExecutor(4) as pool:
            jobs = [pool.submit(writer, top, n, kept[n], stop) for n in kept]
            time.sleep(random.uniform(0.5, 7))
            unplug()
            start = time.time()
            while os.path.exists(top) and time.time() - start < 60:
                time.sleep(0.1)
            assert not os.path.exists(top), "the drive is still there"
            gone = time.time() - start
            stop.set()
            count = sum(job.result(60) for job in jobs)
        plug_in()
        top = drive()
        checked = 0
        for files in kept.values():
            for name, expected in files.items():
                assert digest(top + name) == expected, f"{name} is damaged"
                checked += 1
        print(f"Unplugged {i + 1}: {count} files written, drive gone after {gone:.1f} s, "
              f"{checked} synced files intact", flush=True)
    return top


def speed(top, name):
    """The same work on any drive, in MB/s and files per second."""
    folder = tempfile.mkdtemp(dir=top)
    piece = random.Random(2).randbytes(4 * MB)
    small = [random.Random(i).randbytes(6000) for i in range(3000)]
    results = {}

    def measure(what, amount, work):
        start = time.time()
        work()
        results[what] = amount / (time.time() - start)

    def write_big():
        with open(f"{folder}\\big", "wb", buffering=0) as f:
            for _ in range(75):
                f.write(piece)
            os.fsync(f.fileno())

    def read_big():
        with open(f"{folder}\\big", "rb", buffering=0) as f:
            while f.read(len(piece)):
                pass

    def write_small(part=slice(None)):
        for i in range(len(small))[part]:
            with open(f"{folder}\\s{i}", "wb", buffering=0) as f:
                f.write(small[i])

    def read_small():
        for i in range(len(small)):
            with open(f"{folder}\\s{i}", "rb", buffering=0) as f:
                assert f.read() == small[i]

    def together(work):
        with concurrent.futures.ThreadPoolExecutor(4) as pool:
            list(pool.map(work, [slice(i, None, 4) for i in range(4)]))

    measure("big write MB/s", 300, write_big)
    measure("big read MB/s", 300, read_big)
    measure("small write /s", len(small), write_small)
    measure("small read /s", len(small), read_small)
    measure("list /s", len(small), lambda: [e.stat() for e in os.scandir(folder)])
    measure("open each /s", len(small), lambda: [os.stat(e) for e in os.scandir(folder)])
    measure("delete /s", len(small), lambda: [os.remove(f"{folder}\\s{i}") for i in range(len(small))])
    measure("small write, 4 at once /s", len(small), lambda: together(write_small))
    shutil.rmtree(folder)
    print(f"{name}: " + ", ".join(f"{what} {value:.0f}" for what, value in results.items()), flush=True)


try:
    subprocess.run([apfs, "auto", "on"], check=True)
    plug_in()
    for _ in range(120):
        if any(f"{volume}: opened at" in line for line in log()):
            break
        time.sleep(0.25)
    subprocess.run([apfs, "auto", "write", volume], check=True)
    top = drive()
    print("-- speed", flush=True)
    speed(os.environ["SystemDrive"] + "\\", "NTFS")
    speed(top, "APFS")
    print("-- a full disk", flush=True)
    fill(top)
    print("-- unplugging while writing", flush=True)
    top = pull(top, 8)
    files = {}
    for folder, _, names in os.walk(top):
        for name in names:
            path = os.path.join(folder, name)
            files[os.path.relpath(path, top).replace("\\", "/")] = digest(path)
    with open(manifest, "w", encoding="utf-8", newline="\n") as f:
        f.writelines(f"{h}  {p}\n" for p, h in sorted(files.items()))
    subprocess.run([apfs, "auto", "off"], check=True)
    unplug()
    print(f"OK: {len(files)} files at the end")
finally:
    print("-- log")
    if os.path.exists(LOG):
        print("\n".join(log()[-80:]))
