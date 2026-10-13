# STATE — resume here

_Last updated: 2026-10-13. Milestone 3 merged into `main` (CI green at dd6ecd6). Pre-M4 profiling done (`chonkfs mount --profile`, `bench/profile.sh`); **paused at the user's request after profiling**: no fixes and no M4 work started._

**Start a session from `~/Projects/chonkfs`** so CLAUDE.md and the project memory load. Nothing is mounted or running.

## Status
- **Design: done.** `DESIGN.md`, `DECISIONS.md`, `FORMAT.md` are current as of M3.
- **Mount layer:** macFUSE FSKit backend through libfuse3's **low-level** API (C shim in `chonkfs-mount-fuse`). NFS stays a later add-on (don't start it).
- **Milestone 2: done.** Container, headers, allocator, crash-safe commit, redb backend, `create`/`check`.
- **Milestone 3: done and merged** (code and security review passed, round 4). Workspace crates: `chonkfs-format`, `-store`, `-meta`, `-vfs` (OS-neutral `Filesystem`/`MountBackend`), `-core` (`Volume`: namespace, data path, scheduled commits, orphans, fsck), `-mount-fuse` (only `unsafe`), `-cli` (`create`, `check`, `mount`, `eject`).
  - Use: `chonkfs create x.chonk; chonkfs mount x.chonk [MOUNTPOINT]; chonkfs eject MOUNTPOINT; chonkfs check x.chonk`. `--sync`, `--readonly`, `--foreground`. User text on durability and stuck mounts: README.
  - Durability (D17): commit ~1 s after activity stops, ≤ 5 s while busy, at eject/SIGTERM; `fsync` is a no-op under FSKit (P9).
  - Tests: unit, proptest, SimDisk power-cut and process-abort crash tests, fsck, golden images (`basic.chonk`, `fs-basic.chonk`), plus gated mount suites (below).
  - No compression yet: file data is stored as plain extents (codec seam in core). The image is 1.43x the data.
- **Benchmark vs APFS** (36,069 files, 325 MB React/Vite tree, median of 3; full table and method: DECISIONS.md → "Milestone 3 — benchmark vs APFS", `bench/README.md`): copy-in 32.9x slower, `find` 47-51x, `du` 94.8x, read-all (`tar`) 31.6x, `rg` 11.7x, `git status` 11.5x, `rm -rf` 29.6x, `vite build` 3.9x, `tsc` 2.3x; `--sync` copy-in 568x (1 run). **R2 is measured but open.**
- Review fix round 1 (2026-10-13): registry liveness from the daemon's lock on its own entry (D22 revised), format limits that bound per-read work on crafted images (FORMAT.md → Extent mapping), out-of-range inode numbers/sizes rejected on decode, a quarantined image's contents inherit its quarantine (probed: Gatekeeper honours it). DECISIONS.md → "Milestone 3 — review fix round 1". Gates after the fixes: `cargo test --workspace` 336 / 0 / 40 with FUSE, 332 / 0 / 40 stub; fmt and clippy clean.
- Review fix round 2 (2026-10-13): bounded waits poll and abandon instead of `alarm(2)` (bench.sh, CLAUDE.md T3); the extra read budget is dropped, the three format limits alone bound a read (≈ 17 × the request); registry probes use shared locks; on a quarantined image, quarantine values stored in the image are ignored and values set through the mount live in memory for that mount only (Gatekeeper probe: blocked). DECISIONS.md → "Milestone 3 — review fix round 2". Gates: `cargo test --workspace` 340 / 0 / 40 with FUSE, 336 / 0 / 40 stub; fmt and clippy clean; gated mount suites (e2e 2, mount 12, posix 21, smoke 4) 5 consecutive clean runs.
- Review fix round 4 (2026-10-13): on a quarantined image the inherited quarantine is reported on every existing item even when the image's xattr rows are damaged (no EIO); quarantine values set through a quarantined mount are also stored in the image (ignored while it stays quarantined, honoured once trusted; removals stay in the mount); bench verification and the spike's `umount` are bounded. DECISIONS.md → "Milestone 3 — review fix round 4". Gates: `cargo test --workspace` 343 / 0 / 41 with FUSE, 339 / 0 / 41 stub; fmt and clippy clean; gated mount suites (e2e 2, mount 13, posix 21, smoke 4) 5 consecutive clean runs.
- Profiling change (2026-10-13): gates `cargo test --workspace` 345 / 0 / 41 with FUSE, 341 / 0 / 41 stub; fmt and clippy clean; gated mount suites (e2e 2, mount 13, posix 21, smoke 4) 5 consecutive clean runs.
- Quality gates (last run, 2026-10-13, before review): `cargo fmt --check` clean; clippy `-D warnings` clean (real FUSE and stub); `cargo test --workspace` 319 passed / 0 failed / 38 ignored with FUSE, 315 / 0 / 38 as the stub. Gated mount suites (posix 21, e2e 2, mount 10, smoke 4) 5 consecutive clean runs after the `O_SYMLINK` fix.

## Running things
- Gates: `cargo fmt --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`; on this Mac with `CHONKFS_REQUIRE_FUSE=1`, and once with `CHONKFS_FUSE_INCLUDE=/nonexistent` (the stub build CI uses).
- Gated mount suites (one at a time, never in parallel with other mount work): `CHONKFS_REQUIRE_FUSE=1 CHONKFS_MOUNT_TESTS=1 CHONKFS_FSX=<fsx 0.3.2> cargo test -p chonkfs-cli --test posix --test e2e --test mount -- --ignored --test-threads=1`, and `cargo test -p chonkfs-mount-fuse --test smoke -- --ignored --test-threads=1`. Mount-safety rules T1-T3: CLAUDE.md.

## Profile result (2026-10-13; DECISIONS.md → "Pre-M4 profile")
83–97 % of each benchmark step's wall time is outside chonkfs: the macFUSE FSKit round trip (≈ 135–260 µs per request) times many requests per file (copy-in 33.3: 12.8 `statfs`, 8.6 `setattr`; `tar` 17.5; `rm -rf` 12.4). Inside chonkfs, the main cost is one redb write transaction per mutation (≈ 94 µs; 36 s of copy-in's 44 s inside). Commits cost 1 s in total. Reports: `bench/results/2026-10-13-profile/`.

## Concurrency result (2026-10-13; DECISIONS.md → "Pre-M4 concurrency experiment")
With 16 client threads chonkfs gets 2.8–4.1× faster (copy 3.3×, stat 2.8×, read 4.1×, unlink 2.8×), still 6–21× slower than APFS. Limits: redb's single writer for mutations; macFUSE's FSKit module (3–4 cores) and `fskitd` (~1 core) for stat and read. One-at-a-time tools (`cp`, `tar`, `find`) can gain at most chonkfs's own share (≤ 1.2×). Multiple cores pay off in: a FUSE-bypassing bulk import/export, group-committed mutations, and parallel background compression in M4. Data: `bench/results/2026-10-13-parallel/`.

## Mount-layer re-check (2026-10-13; DECISIONS.md → "Mount-layer re-check")
macFUSE's FSKit backend is the bottleneck: Apple's own FSKit module (exFAT image) answers a repeated `stat` in 1.3 µs vs macFUSE's 138 µs and runs `find` 14×, `tar` 12× faster than macFUSE (still 3× APFS on `find`). NFS (spike server) wins only on cached metadata walks and loses on reads and deletes. An own FSKit extension needs the paid Apple Developer Program (Spike R1 retry: AMFI refuses an ad-hoc signature with the FSKit entitlement; Apple's capability table excludes the free tier). Whether a file-backed module gets exFAT's speed is UNVERIFIED.

## Mount backends (2026-10-13; DESIGN.md §3 → "Backends and the native FSKit swap")
User decision: stay on macFUSE; the code is ready for an own FSKit extension. `MountBackend` = `ServingBackend` (FUSE) | `SystemBackend` (`fskit`, a stub that says it needs the paid program); `chonkfs mount --backend` (hidden, default `fuse`); the quarantine overlay is `chonkfs_core::InheritedXattrs`, a `Filesystem` decorator, so adapters carry no policy. Gates after the change: `cargo test --workspace` 349 / 0 / 41 with FUSE, 345 / 0 / 41 stub; fmt and clippy clean; gated mount suites (e2e 2, mount 13, posix 21, smoke 4) 5 consecutive clean runs.

## Next (user decides; paused here)
1. Optional: cut requests and mutation cost before M4: find who sends the `statfs` flood and why `setattr` comes 8.6× per file (log the valid mask), skip write transactions for no-op `setattr`, check redb `Durability::None` per mutation (UNVERIFIED that it's safe with our backend), look at the double `open` in `tar`. The round trip itself can't be removed from our side.
2. Then milestone 4, the codec pipeline. Plan: DESIGN §10 item 4 (detection, packs, dedup, zstd/LZMA, squeeze, compaction); `chonkfs-codec` crate with a `Codec` registry; the block-transform stage between codec and store; add `chunk`/`pack`/`dict` tables with a feature bit.
3. M4 constraint from M3 (I-COHERENT): squeeze must not change visible attributes.
4. M4 constraint from the M3 review (F4/S1): the direct-mapping caps (64 KiB logical, 69,632 stored, starts ≥ 4 KiB apart) bound a read to ≈ 17 × its length. Chunk and pack mapping kinds (FastCDC ~1 MiB chunks, 64 KiB–4 MiB packs) exceed them: each new kind needs its own caps and a per-kind read bound in FORMAT.md, enforced by the decoder and the reader and checked by fsck, so `check` and the reader keep agreeing.

## Follow-ups from the M3 benchmark (numbers: DECISIONS.md)
All candidate fixes are **UNVERIFIED**; the profile (above) reorders them: request count first, then mutation cost.
- ~~Profile first~~ done; A11 confirmed (≈ 94 µs per write transaction).
- Traversals (`find`, `du`, `rg`, `git status`): ≈ 1 lookup per entry at ≈ 140 µs each, chonkfs ≈ 5 µs of it; readdirplus would only help if FSKit used it (UNVERIFIED).
- Mutations (copy-in, `rm -rf`): batch redb write transactions, a write-back buffer for small files (DESIGN §5 hot path), fewer requests per create (3 today).
- Reads (read-all, vite build, `rg`): per-file open/read/release cost; avoid the extent checksum + copy per small file where a cached copy exists; zero-copy read replies (copied once today).
- Space: image is 1.43x the data with no compression (16 MB metadata mirrored x2, held frees, page-table rewrites are suspects); no compaction after `rm -rf` (the file does not shrink).
- `--sync`: ~14 ms per request at 9.6 commits per file; a single sequential writer gives group commit nothing to merge.
- Commits stall writers for their duration (~10 ms, epoch write lock): non-blocking commits are a follow-up.
- Not isolated: write amplification from page-aligned rewrites into 64 KiB blocks (P8, P17); `eject` after a `--sync` copy-in took 4.9 s (default 0.08 s).

## Open items
- **Hardening follow-ups from the M3 security review (not done):** cap rows per request in the scans that collect every row a redb range yields (readdir snapshot, `listxattr`, mount-time orphan purge, truncate's `retain_in`, fsck) so a crafted redb page layout can't make one request collect far more rows than the image holds (e.g. fail closed above `dir.size` + slack, or a format maximum); and fuzz `Meta::open` plus those scans over crafted redb pages (`cargo-fuzz`). redb verifies page checksums only on repair paths, so this is unassessed.
- **Stuck processes from the P18 incident** (`df -H`, two `mount`, `umount -f`, started 2026-10-12 ~18:00Z) are still in state U and can't be killed; `mount` itself works. Nothing is mounted. Don't reboot (CLAUDE.md); they are harmless.
- **Upstream reports (the user's call):** macFUSE's FSKit backend sends xattr removal as SETXATTR size 0 (D18), never forwards `fsync` (D17), delivers RENAME_SWAP as a plain rename (D19), and needs `FUSE_DARWIN_CAP_REPLY_BUF` cleared for reads above 65,024 B.
- **Not tested:** other local users' access to a mount; close(2) vs RELEASE ordering; behaviour at logout/shutdown while mounted (SIGTERM path assumed); macFUSE versions other than 5.4.0 (re-run spike r3's probes after an update); a Linux compile of the new CLI code; the background mount's 30 s readiness-timeout path.
- Limits to keep in view (DECISIONS.md → "Documented limits"): xattr values > 64 KiB refused (extent-backed values are the follow-up), `ctime` after `setxattr` stale in the live view, mode bits advisory, `RENAME_SWAP` replaces, one FUSE mount per process.
- Not built: `chonkfs eject --recursive` / nested-image rules (the "inner fsync becomes an outer commit" rule is unachievable under FSKit, DECISIONS.md → Milestone 3), a `chonkfs sync` control channel (rejected for M3; possible follow-up).
- Thresholds (small-file cutoff, pack sizes, cold-data age, idle delay, cache size, **metadata block size 16 KiB**) are placeholders until benchmarked.
- Metadata space overhead and the flat page table (DECISIONS.md → Milestone 2): revisit with the space follow-up above.
- `max_size` stored but not enforced; reserved space (DESIGN §7) not implemented.
- NFS spike results likely reflect the naive spike server (UNVERIFIED). Irrelevant until the NFS add-on.

## Pitch (for later marketing)
- One-liner: "a folder that takes up half the space and still works like a folder." Mount one `.chonk` file; per-type compression, duplicates stored once, self-healing; tools never notice.
- vs zip/7z: you keep working inside it. vs NTFS compression: Mac support, much stronger per-type compression, dedup, small-file packing, checksums + repair, one portable file. Be honest: NTFS is built in and native-speed.
- Publish only measured numbers (bench.sh on public repos vs APFS, zip, NTFS); no encryption or "faster than native" claims. M3's measured speed against APFS is poor on metadata-heavy work: don't market speed.

## Before stopping
Update this file: what changed, what's next, anything left mounted or running.
