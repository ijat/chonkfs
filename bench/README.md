# Milestone 3 benchmark: chonkfs vs APFS

`bench.sh` runs the same dev-tree workload on a plain APFS directory and on a freshly created chonkfs volume (macFUSE FSKit backend), and prints one TSV row per step. It is the successor of `spikes/r2-bakeoff/bench.sh`. Results and the analysis live in `results/` and in DECISIONS.md → "Milestone 3 — benchmark vs APFS".

## Reproduce

Tree (plan D13): <https://github.com/satnaing/shadcn-admin> at commit `e16c87f213a5ba5e45964e9b67c792105ec74d26` (v2.2.1; React 19, Vite 8, TypeScript 6).

```sh
git clone https://github.com/satnaing/shadcn-admin tree
git -C tree checkout e16c87f213a5ba5e45964e9b67c792105ec74d26
(cd tree && pnpm install --frozen-lockfile)   # pnpm 11.6.0, node v26.10.0
# pnpm 11 writes an untracked pnpm-workspace.yaml (allowBuilds) during install; it is part of the tree.
cargo build --release -p chonkfs-cli

# kinds: apfs | chonkfs | chonkfs-sync (copy-in only); third argument = runs (default 3)
BENCH_META=bench/results/<date>-m3-apfs.meta.tsv  bench/bench.sh tree apfs 3           > bench/results/<date>-m3-apfs.tsv
BENCH_META=bench/results/<date>-m3-chonkfs.meta.tsv bench/bench.sh tree chonkfs 3      > bench/results/<date>-m3-chonkfs.tsv
BENCH_META=bench/results/<date>-m3-chonkfs-sync.meta.tsv COPY_TIMEOUT=10800 \
                                                    bench/bench.sh tree chonkfs-sync 1 > bench/results/<date>-m3-chonkfs-sync.tsv
```

The tree has 36,069 files, 3,918 directories, 1,485 symlinks (pnpm's `node_modules`) and 325,135,270 bytes. Other tools: `rg` 15.0.0, `git`, `tsc` and `vite` from the tree's own `node_modules`. The scratch directory is created under `$BENCH_SCRATCH` (default `$TMPDIR`) and removed on exit; the script only ever stops the daemon with `chonkfs eject` and bounds every mount-touching command with `bounded` (a polled background child that is abandoned, after one SIGTERM, on timeout; `alarm(2)` can't end a process stuck in uninterruptible sleep on a dead mount). A timeout on a chonkfs mount stops the script with exit 3 and the stuck pid, without eject or retry.

`chonkfs-sync` was run once only: one copy-in took 81 min (347,271 commits, 9.6 per file), so three runs (4+ h) were not worth it. Do not stop `bench.sh` while it runs: Ctrl-C stops the script within 0.1 s but not the running step's command (background children ignore SIGINT), so the exit trap's eject fails as busy; if you must, kill the `cp` first and check `mount` afterwards.

Medians (three runs per kind):

```sh
sort -t$'\t' -k3,3 -k4,4n <results.tsv> | awk -F'\t' '{ if ($3!=s) { if (s!="") print s, v[int((n+1)/2)]; s=$3; n=0 } v[++n]=$4 } END { print s, v[int((n+1)/2)] }'
```

## Steps

TSV columns: `kind, run, step, seconds, exit code`. Steps, in order: `copy-in` (`cp -R`), `find-1`, `find-2`, `stat-all` (`du -sk`), `read-all` (`tar -cf /dev/null`), `rg` (`rg -uu -c useState`), `git-status`, `typecheck` (`tsc -p tsconfig.app.json --noEmit`; the repo's root tsconfig has `"files": []`, so the spike's bare `tsc --noEmit` would check nothing), `vite-build`, `rm-rf`. For chonkfs kinds: `mount`, `eject`, `check` (`chonkfs check` on the image after eject). `chonkfs-sync` mounts with `--sync` (a commit before every change returns) and runs `copy-in` only; its image is checked while still holding the tree.

`*.meta.tsv` columns: `kind, run, key, value`: source/volume tree counts, whether every file's md5 and every symlink target equals the source, image size after copy-in and at the end, the number of commits (header sequence counter) during copy-in and in total, and the `check` verdict.

## Sanity checks (every run)

After copy-in and the steps, before `rm-rf`: file, directory, symlink counts and total bytes equal the source; the md5 of every file equals the source (`.git/index` and vite's `dist/` excluded: `git status` refreshes the index, `dist/` is build output); every symlink's target equals the source's. `chonkfs check` must report OK after eject.

## Known issue recorded by this run

`cp -R` onto a chonkfs mount exits 1: for every symlink it prints "could not copy extended attributes ... Operation not supported", because `open(O_SYMLINK)` on a symlink returns ENOTSUP (core refuses to open anything but files and directories). Contents and symlink targets are nevertheless complete (checks above). The benchmark keeps plain `cp -R` and records the exit code 1; fixed afterwards (DECISIONS.md → "Fixed: `open(O_SYMLINK)` on a symlink"); the recorded results come from a build without the fix.

## Caveats

- Warm cache: nothing is purged (`purge` needs root) and the source tree was read before the first run, so reads of the source come from the host page cache. APFS numbers are also warm.
- Spotlight was not disabled and not inspected: whether it indexes the APFS scratch directory or the FSKit mount during a run is unknown (UNVERIFIED), so it is a possible source of noise on either side.
- Three runs per kind (one for `chonkfs-sync`) in one session, one machine, no other load deliberately started. The medians are reported; the spread is in the TSVs.
- Throughput comparisons are against a warm local SSD; M3 has no compression (milestone 4), so image size is about the data size plus metadata.

## Profiling (`profile.sh`)

`bench/profile.sh <tree> <out-dir>` copies the tree into a fresh image and runs copy-in, `find`, `du -sk`, `tar`, `git status` and `rm -rf`, each in its own `chonkfs mount --profile <out-dir>/<step>.txt`. Each report lists every trace span (`fuse <op>` per request, `core.*`, `redb.*`, `meta.*`, `store.*`) with count, total, mean, p50/p99 (log2 buckets) and max, plus the mount's wall time and the time spent inside FUSE callbacks. Profiling adds overhead and each step starts from a fresh mount, so these are not benchmark numbers. Results and analysis: `results/2026-10-13-profile/`, DECISIONS.md → "Pre-M4 profile".

## Concurrency (`parallel.sh`)

`bench/parallel.sh <tree> <out-dir> [threads...]` runs `parallel.py`'s phases (copy with `shutil.copy2`, stat, read, unlink over the tree's regular files; symlinks skipped) with 1, 2, 4, 8 and 16 threads on APFS and on chonkfs, each chonkfs phase in its own profiled mount. Output: `times.tsv` (kind, phase, threads, seconds, files) and one profile per phase and thread count. Results and analysis: `results/2026-10-13-parallel/`, DECISIONS.md → "Pre-M4 concurrency experiment".

