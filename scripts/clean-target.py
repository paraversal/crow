#!/usr/bin/env python3
"""Delete build leftovers from Cargo's target folder without causing a recompile.

On macOS, debug builds keep their debug info in loose `*.rcgu.o` files. Every rebuild
writes a new set and leaves the previous one behind, so `target/debug` grows by hundreds
of MB per relink. This removes the object files that no current binary points at.
Dependencies, binaries and current objects stay, so the next build is unaffected.

It holds Cargo's build locks while it works and skips a profile that is being built.
Anything it cannot read makes it keep that profile's files. macOS only, and it relies on
Cargo's folder layout (`<profile>/build/<crate>/<hash>/out`).

Usage:
    scripts/clean-target.py                     remove unreferenced object files
    scripts/clean-target.py --dry-run           only report what would go
    scripts/clean-target.py --incremental 7     also remove incremental caches untouched
                                                for 7 days (those crates then rebuild
                                                from scratch once, if still in use)
    scripts/clean-target.py --target DIR        another target folder
"""

import argparse
import collections
import concurrent.futures
import fcntl
import os
import shutil
import stat
import subprocess
import sys
import time
from pathlib import Path

LOCKS = (".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock")
# Thin and universal Mach-O, in both byte orders.
MACHO_MAGIC = {
    bytes.fromhex(h) for h in ("feedface", "cefaedfe", "feedfacf", "cffaedfe", "cafebabe", "bebafeca")
}


def human(size):
    for unit in ("B", "KB", "MB"):
        if size < 1000:
            return f"{size:.0f} {unit}" if unit == "B" else f"{size:.1f} {unit}"
        size /= 1000
    return f"{size:.1f} GB"


def walk(root):
    """Every non-directory below `root` with its lstat. Symlinks are not followed."""
    for folder, _, names in os.walk(root):
        for name in names:
            path = os.path.join(folder, name)
            try:
                yield path, os.lstat(path)
            except FileNotFoundError:
                pass


def disk_usage(root):
    """Bytes on disk, counting hard-linked files once."""
    seen = {(s.st_dev, s.st_ino): s.st_blocks * 512 for _, s in walk(root)}
    return sum(seen.values())


def profiles(target):
    """Folders Cargo builds into: `debug`, `release`, `<triple>/release`, ..."""
    for folder, dirs, names in os.walk(target):
        if ".cargo-lock" in names:
            dirs.clear()
            yield Path(folder)
        elif len(Path(folder).relative_to(target).parts) >= 3:
            dirs.clear()


def lock(profile):
    """Take Cargo's locks, or return None if a build holds one."""
    held = []
    for name in LOCKS:
        path = profile / name
        if not path.exists():
            continue
        handle = open(path, "rb")
        try:
            fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            handle.close()
            for other in held:
                other.close()
            return None
        held.append(handle)
    return held


def is_binary(path, info):
    if not stat.S_ISREG(info.st_mode):
        return False
    if not (info.st_mode & 0o111 or path.endswith(".dylib")):
        return False
    with open(path, "rb") as handle:
        return handle.read(4) in MACHO_MAGIC


def referenced_objects(binary):
    """File names of the loose object files a binary's debug map (OSO entries) names."""
    result = subprocess.run(["nm", "-ap", binary], capture_output=True)
    if result.returncode != 0:
        message = result.stderr.decode(errors="replace").strip()
        raise RuntimeError(f"nm failed on {binary}: {message}")
    names = set()
    for line in result.stdout.split(b"\n"):
        _, marker, path = line.partition(b" OSO ")
        if marker and path.endswith(b".o"):
            names.add(os.fsdecode(os.path.basename(path)))
    return names


def stale_objects(profile):
    files = list(walk(profile))
    objects = [(p, s) for p, s in files if p.endswith(".rcgu.o") and stat.S_ISREG(s.st_mode)]
    # Incremental caches hold their own object files; only the build outputs are cleaned.
    build = str(profile / "build") + os.sep
    candidates = [(p, s) for p, s in objects if p.startswith(build)]
    if not candidates:
        return []
    binaries = {(s.st_dev, s.st_ino): p for p, s in files if is_binary(p, s)}
    with concurrent.futures.ThreadPoolExecutor(os.cpu_count()) as pool:
        # Matched by file name (it carries unique hashes), so a moved target folder is safe.
        live = set().union(*pool.map(referenced_objects, binaries.values()))
    return [(p, s) for p, s in candidates if os.path.basename(p) not in live]


def old_incremental(profile, days):
    cutoff = time.time() - days * 86400
    root = profile / "incremental"
    if not root.is_dir():
        return []
    old = []
    for entry in os.scandir(root):
        if not entry.is_dir(follow_symlinks=False):
            continue
        newest = entry.stat(follow_symlinks=False).st_mtime
        for folder, dirs, names in os.walk(entry.path):
            for name in dirs + names:
                newest = max(newest, os.lstat(os.path.join(folder, name)).st_mtime)
        if newest < cutoff:
            old.append(entry.path)
    return old


class Tally:
    """Counts what removing files really frees: a file's space goes with its last link."""

    def __init__(self):
        self.links = {}
        self.removed = collections.Counter()
        self.freed = 0

    def add(self, info):
        key = (info.st_dev, info.st_ino)
        # The count from the first sighting, taken before any of its links went.
        links = self.links.setdefault(key, info.st_nlink)
        self.removed[key] += 1
        if self.removed[key] == links:
            self.freed += info.st_blocks * 512
            return info.st_blocks * 512
        return 0


def clean(profile, args, tally):
    """Returns (object files, bytes they freed, incremental caches, bytes those freed)."""
    objects = stale_objects(profile)
    object_bytes = 0
    for path, info in objects:
        if not args.dry_run:
            os.unlink(path)
        object_bytes += tally.add(info)

    caches = [] if args.incremental is None else old_incremental(profile, args.incremental)
    cache_bytes = 0
    for cache in caches:
        for path, info in walk(cache):
            cache_bytes += tally.add(info)
        if not args.dry_run:
            shutil.rmtree(cache)
    return len(objects), object_bytes, len(caches), cache_bytes


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--target", type=Path, default=Path(__file__).resolve().parent.parent / "target")
    parser.add_argument("--dry-run", action="store_true", help="report only, delete nothing")
    parser.add_argument("--incremental", type=float, metavar="DAYS", help="also remove older incremental caches")
    args = parser.parse_args()
    if sys.platform != "darwin":
        parser.error("macOS only")
    if args.incremental is not None and args.incremental < 0:
        parser.error("--incremental needs a number of days, 0 or more")
    target = args.target.resolve()
    if not target.is_dir():
        print(f"{target} does not exist; nothing to clean")
        return 0

    before = disk_usage(target)
    tally = Tally()
    verb = "would remove" if args.dry_run else "removed"
    failed = False
    for profile in sorted(profiles(target)):
        name = profile.relative_to(target)
        held = lock(profile)
        if held is None:
            print(f"{name}: skipped, Cargo is building here")
            failed = True
            continue
        try:
            count, size, caches, cache_size = clean(profile, args, tally)
        except (OSError, RuntimeError) as error:
            print(f"{name}: stopped: {error}", file=sys.stderr)
            failed = True
            continue
        finally:
            for handle in held:
                handle.close()
        if count:
            print(f"{name}: {verb} {count:,} stale object files, {human(size)}")
        if caches:
            print(f"{name}: {verb} {caches:,} old incremental caches, {human(cache_size)}")
        if not count and not caches:
            print(f"{name}: nothing to remove")

    if args.dry_run:
        print(f"\nWould free {human(tally.freed)} of {human(before)} in {target}")
    else:
        after = disk_usage(target)
        print(f"\nFreed {human(before - after)}: {target} went from {human(before)} to {human(after)}")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
