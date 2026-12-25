"""Uses a drive opened by `apfs mount --write` like Windows programs do.

Usage: check-writing.py APFS_EXE DISK SOURCE_DIR MANIFEST BIG_MB [mount options]

Everything goes to X:\\windows. MANIFEST gets the SHA-256 and macOS path of every
file there, for checking on a Mac. DISK must be an image or a disk for testing.
"""

import concurrent.futures
import ctypes
import hashlib
import mmap
import os
import random
import shutil
import signal
import subprocess
import sys
import time
import traceback

apfs, disk, source, manifest, big_mb, *options = sys.argv[1:]
BIG = int(big_mb) << 20
TOP = "X:\\windows"
kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)


class Mount:
    def __init__(self, *options):
        group = subprocess.CREATE_NEW_PROCESS_GROUP
        self.process = subprocess.Popen([apfs, "mount", disk, "X:", *options], creationflags=group)
        for _ in range(60):
            if os.path.exists("X:\\"):
                return
            assert self.process.poll() is None, f"apfs mount ended with code {self.process.returncode}"
            time.sleep(0.5)
        raise AssertionError("the drive did not appear")

    def __enter__(self):
        return self

    def __exit__(self, *error):
        """Closes the drive as Ctrl+C does."""
        if error[0] is None:
            self.process.send_signal(signal.CTRL_BREAK_EVENT)
            code = self.process.wait(60)
            assert code == 0, f"closing the drive failed with code {code}"
        else:
            self.kill()
        self.gone()

    def kill(self):
        self.process.kill()
        self.process.wait()
        self.gone()

    def gone(self):
        for _ in range(40):
            if not os.path.exists("X:\\"):
                return
            time.sleep(0.5)


def write(path, data, mode="wb"):
    with open(path, mode) as f:
        f.write(data)


def read(path):
    with open(path, "rb") as f:
        return f.read()


def tree(root):
    """Contents of all files below a directory, and all directories."""
    out = {}
    for folder, dirs, files in os.walk(root):
        for name in dirs:
            out[os.path.relpath(os.path.join(folder, name), root)] = None
        for name in files:
            path = os.path.join(folder, name)
            out[os.path.relpath(path, root)] = hashlib.sha256(read(path)).hexdigest()
    return out


def fails(change):
    try:
        change()
    except OSError:
        return
    raise AssertionError("something impossible succeeded")


def copies():
    shutil.copytree(source, f"{TOP}\\copytree")
    assert tree(f"{TOP}\\copytree") == tree(source)
    result = subprocess.run(["robocopy", source, f"{TOP}\\robocopy", "/E", "/MT:8", "/NFL", "/NDL", "/NP"])
    assert result.returncode < 8, "robocopy failed"
    assert tree(f"{TOP}\\robocopy") == tree(source)
    one = os.path.join(source, "one.txt")
    write(one, b"one")
    os.utime(one, (1_500_000_000, 1_500_000_000))
    subprocess.run(["cmd", "/c", "copy", one, f"{TOP}\\cmd-copy.txt"], check=True, stdout=subprocess.DEVNULL)
    assert os.path.getmtime(f"{TOP}\\cmd-copy.txt") == 1_500_000_000, "the copy has another time"
    os.remove(one)


def explorer():
    """Copies and moves with the engine that Explorer itself uses."""
    os.mkdir(f"{TOP}\\explorer")
    script = f"""
        $ErrorActionPreference = 'Stop'
        $shell = New-Object -ComObject Shell.Application
        $shell.NameSpace('{TOP}\\explorer').CopyHere('{os.path.abspath(source)}', 0x614)
        $shell.NameSpace('{TOP}\\explorer').NewFolder('Yangi papka')
        $name = Split-Path '{os.path.abspath(source)}' -Leaf
        $shell.NameSpace('{TOP}\\explorer\\Yangi papka').MoveHere("{TOP}\\explorer\\$name", 0x614)
    """
    subprocess.run(["powershell", "-NoProfile", "-Command", script], check=True, timeout=120)
    moved = f"{TOP}\\explorer\\Yangi papka\\{os.path.basename(os.path.abspath(source))}"
    assert tree(moved) == tree(source)
    assert os.listdir(f"{TOP}\\explorer") == ["Yangi papka"]


def names_and_times():
    d = f"{TOP}\\names"
    os.mkdir(d)
    for name in ["o‘zbekcha ʻ matn.txt", "Кириллица.txt", "日本語.txt", "é.txt", "😀.txt", "x" * 200, ".hidden"]:
        write(f"{d}\\{name}", name.encode())
        assert name in os.listdir(d) and read(f"{d}\\{name}") == name.encode()
    write(f"{d}\\Case.txt", b"case")
    assert read(f"{d}\\CASE.TXT") == b"case"
    os.rename(f"{d}\\Case.txt", f"{d}\\cASE.txt")
    assert "cASE.txt" in os.listdir(d)
    fails(lambda: open(f"{d}\\case.TXT", "x"))
    os.utime(f"{d}\\cASE.txt", (1_600_000_000, 1_600_000_123))
    assert os.path.getmtime(f"{d}\\cASE.txt") == 1_600_000_123
    subprocess.run(["attrib", "+r", "+h", f"{d}\\cASE.txt"])
    # Writing sets the time by itself.
    before = time.time()
    write(f"{d}\\cASE.txt", b"again")
    assert abs(os.path.getmtime(f"{d}\\cASE.txt") - before) < 60
    os.utime(f"{d}\\cASE.txt", (1_600_000_000, 1_600_000_000))
    # Changed in place, the new time must be on the disk; see after reopening.
    write(f"{d}\\cASE.txt", b"place", "r+b")


def changes():
    d = f"{TOP}\\changes"
    os.makedirs(f"{d}\\a\\b\\c")
    f = f"{d}\\file"
    write(f, b"a" * 10_000)
    write(f, b"tail", "ab")
    with open(f, "r+b") as h:
        h.seek(5_000)
        h.write(b"middle")
        h.seek(100_000)
        h.write(b"end")
    expected = bytearray(b"a" * 10_000 + b"tail" + bytes(100_003 - 10_004))
    expected[5_000:5_006], expected[100_000:] = b"middle", b"end"
    assert read(f) == expected
    with open(f, "r+b") as h:
        h.truncate(9_999)
        h.truncate(20_000)
    expected = expected[:9_999] + bytes(10_001)
    assert read(f) == expected
    with open(f, "r+b") as h, mmap.mmap(h.fileno(), 0) as m:
        m[12_345:12_350] = b"mmap!"
        m.flush()
    expected[12_345:12_350] = b"mmap!"
    assert read(f) == expected and os.path.getsize(f) == 20_000
    write(f, b"short")
    assert read(f) == b"short"

    # How programs save a document.
    write(f"{d}\\new", b"new version")
    fails(lambda: os.rename(f"{d}\\new", f))
    os.replace(f"{d}\\new", f)
    assert read(f) == b"new version"
    write(f"{d}\\newer", b"newer version")
    if not kernel32.ReplaceFileW(f, f"{d}\\newer", f"{d}\\backup", 0, None, None):
        raise ctypes.WinError(ctypes.get_last_error())
    assert read(f) == b"newer version" and read(f"{d}\\backup") == b"new version"

    write(f"{d}\\a\\b\\c\\deep", b"deep")
    os.rename(f"{d}\\a\\b", f"{d}\\moved")
    assert read(f"{d}\\moved\\c\\deep") == b"deep" and os.listdir(f"{d}\\a") == []
    fails(lambda: os.rmdir(f"{d}\\moved"))
    fails(lambda: os.rename(f"{d}\\moved", f"{d}\\moved\\c\\inside"))
    fails(lambda: open(f"{d}\\missing\\x", "w"))
    shutil.copytree(f"{TOP}\\copytree", f"{d}\\delete-me")
    shutil.rmtree(f"{d}\\delete-me")
    assert not os.path.exists(f"{d}\\delete-me")


def random_user(n):
    """Random changes by several programs at once, each in its own directory."""
    rng = random.Random(n)
    d = f"{TOP}\\user{n}"
    os.mkdir(d)
    files = {}
    end = time.time() + 15
    count = 0
    while time.time() < end:
        count += 1
        name = rng.choice(list(files)) if files and rng.random() < 0.7 else f"f{count}"
        path, action = f"{d}\\{name}", rng.randrange(6)
        if name not in files or action == 0:
            files[name] = rng.randbytes(rng.randrange(1 << rng.randrange(1, 19)))
            write(path, files[name])
        elif action == 1 or len(files) > 40:
            os.remove(path)
            del files[name]
        elif action == 2:
            other = rng.choice([*files, f"r{count}"])
            os.replace(path, f"{d}\\{other}")
            files[other] = files.pop(name)
        elif action == 3:
            at, data = rng.randrange(len(files[name]) + 5000), rng.randbytes(rng.randrange(9000))
            with open(path, "r+b", buffering=0) as h:
                h.seek(at)
                h.write(data)
            if data:
                old = files[name].ljust(at, b"\0")
                files[name] = old[:at] + data + old[at + len(data) :]
        elif action == 4:
            size = rng.randrange(len(files[name]) * 2 + 1)
            os.truncate(path, size)
            files[name] = files[name][:size].ljust(size, b"\0")
        else:
            assert read(path) == files[name], path
    assert sorted(os.listdir(d)) == sorted(files)
    for name, data in files.items():
        assert read(f"{d}\\{name}") == data, name
    return count


def big():
    piece = random.Random(5).randbytes(8 << 20)
    free = shutil.disk_usage(TOP).free
    start = time.time()
    with open(f"{TOP}\\big.bin", "wb", buffering=0) as f:
        for _ in range(BIG // len(piece)):
            f.write(piece)
        os.fsync(f.fileno())
    print(f"Writing: {BIG / 1e6 / (time.time() - start):.0f} MB/s")
    time.sleep(1.5)
    used = free - shutil.disk_usage(TOP).free
    assert abs(used - BIG) < BIG / 10 + (4 << 20), f"{used} bytes used"
    start = time.time()
    with open(f"{TOP}\\big.bin", "rb", buffering=0) as f:
        while data := f.read(len(piece)):
            assert data == piece
    print(f"Reading: {BIG / 1e6 / (time.time() - start):.0f} MB/s")
    os.remove(f"{TOP}\\big.bin")
    start = time.time()
    os.mkdir(f"{TOP}\\small")
    for i in range(1000):
        write(f"{TOP}\\small\\{i}", b"%d" % i * 500)
    print(f"Small files: {1000 / (time.time() - start):.0f} per second")


with Mount("--write", *options):
    os.mkdir(TOP)
    failed = False
    for step in [copies, explorer, names_and_times, changes]:
        print(f"-- {step.__name__}", flush=True)
        try:
            step()
        except Exception:
            # Go on, to learn about all problems from one run.
            traceback.print_exc()
            failed = True
    with concurrent.futures.ThreadPoolExecutor(6) as pool:
        print(f"{sum(pool.map(random_user, range(6)))} random operations", flush=True)
    big()
    expected = tree(TOP)
    assert not failed, "some steps failed"

# Ending the program without closing the drive loses only the last seconds.
with Mount():
    assert tree(TOP) == expected, "different after closing and opening again"
    assert time.time() - os.path.getmtime(f"{TOP}\\names\\cASE.txt") < 600, "old modification time"
    assert os.path.getmtime(f"{TOP}\\cmd-copy.txt") == 1_500_000_000, "the copy has another time"
    fails(lambda: write(f"{TOP}\\no", b""))
mount = Mount("--write", *options)
write(f"{TOP}\\survives.txt", b"written some time before the crash")
shutil.rmtree(f"{TOP}\\robocopy")
time.sleep(12)
write(f"{TOP}\\last.txt", b"may be lost")
mount.kill()

with Mount():
    found = tree(TOP)
    if os.path.exists(f"{TOP}\\last.txt"):
        found.pop("last.txt")
    expected = {p: h for p, h in expected.items() if p.split("\\")[0] != "robocopy"}
    expected["survives.txt"] = hashlib.sha256(b"written some time before the crash").hexdigest()
    assert found == expected, "different after ending the program"
    with open(manifest, "w", encoding="utf-8", newline="\n") as f:
        f.writelines(f"{h}  windows/{p.replace(chr(92), '/')}\n" for p, h in sorted(found.items()) if h)
print(f"OK: {len(expected)} files and directories")
