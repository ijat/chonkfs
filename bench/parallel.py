#!/usr/bin/env python3
"""One phase of the concurrency experiment (bench/parallel.sh): the tree's regular files, N threads.

Usage: parallel.py <phase> <threads> <src-tree> <dst-dir>
  copy  mkdir the tree's directories (one thread, untimed), then copy every regular file with
        shutil.copy2 (data, mode, times, flags, xattrs)
  stat  os.stat every file in dst
  read  read every file in dst to the end (1 MiB reads)
  rm    unlink every file in dst
stdout: "<phase>\t<threads>\t<seconds>\t<files>"

Python threads release the GIL inside each system call, so N threads keep up to N requests in
flight. Symlinks are skipped (cp -R covers them in bench.sh). The same code runs on APFS and on a
chonkfs mount, so only the ratio between N values and between the two matters.
"""

import os
import shutil
import sys
import time
from concurrent.futures import ThreadPoolExecutor


def tree(src):
    dirs, files = [], []
    for root, dnames, fnames in os.walk(src):
        rel = os.path.relpath(root, src)
        dirs.extend(os.path.normpath(os.path.join(rel, d)) for d in dnames)
        files.extend(
            os.path.normpath(os.path.join(rel, f))
            for f in fnames
            if not os.path.islink(os.path.join(root, f))
        )
    return dirs, files


def read_all(path):
    with open(path, "rb", buffering=0) as f:
        while f.read(1 << 20):
            pass


def main():
    phase, threads, src, dst = sys.argv[1], int(sys.argv[2]), sys.argv[3], sys.argv[4]
    dirs, files = tree(src)
    if phase == "copy":
        os.makedirs(dst, exist_ok=True)
        for d in dirs:
            os.makedirs(os.path.join(dst, d), exist_ok=True)
        work = lambda f: shutil.copy2(os.path.join(src, f), os.path.join(dst, f))
    elif phase == "stat":
        work = lambda f: os.stat(os.path.join(dst, f))
    elif phase == "read":
        work = lambda f: read_all(os.path.join(dst, f))
    elif phase == "rm":
        work = lambda f: os.unlink(os.path.join(dst, f))
    else:
        sys.exit(f"unknown phase {phase}")
    t0 = time.monotonic()
    with ThreadPoolExecutor(max_workers=threads) as pool:
        # list() re-raises the first failure.
        list(pool.map(work, files))
    print(f"{phase}\t{threads}\t{time.monotonic() - t0:.2f}\t{len(files)}", flush=True)


if __name__ == "__main__":
    main()
