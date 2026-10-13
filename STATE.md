# STATE — resume here

_Last updated: 2026-10-12. Milestone 2 (core store) done._

**Start a session from `~/Projects/chonkfs`** so CLAUDE.md and the project memory load.

## Status
- **Design: done.** `DESIGN.md`, `DECISIONS.md`, and now **`FORMAT.md`** (on-disk spec) are current.
- **Mount layer: decided.** macFUSE FSKit backend through the libfuse C API. NFS is a later add-on (don't start it).
- **Milestone 2: done.** Cargo workspace with:
  - `chonkfs-format`: header (A/B + tail, feature bits, root ring of 8, tagged records), extent/mirror pointers, allocator-state and page-table records. No I/O.
  - `chonkfs-store`: `Backing` trait (`F_FULLFSYNC`), allocator (gaps first, deferred frees for rollback), crash-safe commit, mirrored reads; `testing::SimDisk` power-cut simulator.
  - `chonkfs-meta`: redb 4.3.0 inside the image via `StorageBackend` (risk R3 closed), `verify()`.
  - `chonkfs-cli`: `chonkfs create`, `chonkfs check [--rollback N]` (exit 0 ok / 1 problems / 2 can't check).
  - Golden fixture `tests/fixtures/images/0.1.0/basic.chonk` + test; GitHub Actions CI (macOS + Linux: fmt, clippy, test), green on the first run.
  - Findings: DECISIONS.md → Milestone 2.
- Quality gates pass: `cargo fmt --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace` (36 tests; the redb crash test takes ~75 s).
- Nothing is mounted or running.

## Next: milestone 3 — VFS + libfuse adapter
1. `chonkfs-vfs`: OS-neutral file-system trait + types (lookup/getattr/read/write/readdir/create/unlink/rename/link/xattr/fsync…), errors mapped to errno only at the adapter edge.
2. `chonkfs-core`: implements it on store + meta. Tables per DESIGN.md §4.2 (`inode`, `dirent`, `extmap`, …), schema version 2 or a fresh v1 schema before any release. File data as plain store extents for now (no codec yet), but keep the block-transform stage and the codec-id slot in the extent map. Commit on `fsync`, every ~5 s, and on unmount.
3. `chonkfs-mount-fuse`: libfuse adapter (reuse the shape of `spikes/r2-bakeoff/src/fuse_hl.c` + `fuse_c.rs`), `MountBackend` trait; all unsafe lives here. `chonkfs mount` / `eject`.
4. POSIX tests (pjdfstest/fsx subset, git clone + build inside the volume), then benchmark with `spikes/r2-bakeoff/bench.sh` against APFS (risk R2).

## Follow-ups from the M3 benchmark (full numbers: DECISIONS.md → "Milestone 3 — benchmark vs APFS")
Steps more than 3x slower than APFS (everything except typecheck at 2.3x): copy-in 32.9x, find 47-51x, `du` 94.8x, read-all 31.6x, `rg` 11.7x, `git status` 11.5x, vite build 3.9x, rm -rf 29.6x; `--sync` copy-in 568x (347,271 commits). Candidate fixes, all **UNVERIFIED**:
- **Profile first:** per-request latency counters (tracing) in core and the adapter. A11 (a redb transaction per mutation is well under 1 ms) is not confirmed: copy-in costs 7.8 ms per file and `tar` 3.9 ms per file, far above the ~145 us FSKit floor (P19); where the time goes is unknown.
- Traversals (`find`, `du`, `rg`, `git status`): readdirplus (entries with attributes) to avoid a lookup + getattr round trip per entry; the floor alone explains only ~6 s of `find`'s 13.7 s.
- Mutations (copy-in, `rm -rf`): batch redb write transactions (`Durability::None`-style batching), a write-back buffer for small files, fewer requests per create (3 per create today).
- Reads (read-all, vite build, `rg`): per-file open/read/release cost: avoid the extent checksum + copy per small file where a cached copy exists; zero-copy read replies (copied once today).
- Space: image is 1.43x the data with no compression (16 MB metadata mirrored x2, held frees, page-table rewrites are suspects); no compaction after `rm -rf` (file does not shrink).
- Sync mode: ~14 ms per request at 9.6 commits per file; a single sequential writer gives group commit nothing to merge, so `--sync` stays expensive unless commits get cheaper (UNVERIFIED).
- **Bug (step-10 gap): `open(O_SYMLINK)` on a symlink returns ENOTSUP** (core `check_openable`), so `cp -R` onto a volume exits 1 for every symlink; fix + posix test (`cp -R` of a dir with a symlink exits 0).
- Not isolated: write amplification from page-aligned rewrites into 64 KiB blocks (P8, P17); `eject` after `--sync` copy-in took 4.9 s (default 0.08 s).

## Open items
- Thresholds (small-file cutoff, pack sizes, cold-data age, idle delay, cache size, **metadata block size 16 KiB**) are placeholders until benchmarked.
- Metadata space overhead and the flat page table (DECISIONS.md → Milestone 2): revisit once real metadata exists.
- `max_size` stored but not enforced; reserved space (DESIGN §7) not implemented.
- FUSE benchmark numbers: DECISIONS.md → "Milestone 3 — benchmark vs APFS" (R2 assessment above).
- NFS spike results likely reflect the naive spike server (UNVERIFIED). Irrelevant until the NFS add-on.

## Pitch (for later marketing)
- One-liner: "a folder that takes up half the space and still works like a folder." Mount one `.chonk` file; per-type compression, duplicates stored once, self-healing; tools never notice.
- vs zip/7z: you keep working inside it. vs NTFS compression: Mac support, much stronger per-type compression, dedup, small-file packing, checksums + repair, one portable file. Be honest: NTFS is built in and native-speed.
- Publish only measured numbers (bench.sh on public repos vs APFS, zip, NTFS); no encryption or "faster than native" claims.

## Before stopping
Update this file: what changed, what's next, anything left mounted or running.
