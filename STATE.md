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
  - Golden fixture `tests/fixtures/images/0.1.0/basic.chonk` + test; GitHub Actions CI (macOS + Linux: fmt, clippy, test).
  - Findings: DECISIONS.md → Milestone 2.
- Quality gates pass: `cargo fmt --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace` (36 tests; the redb crash test takes ~75 s).
- Nothing is mounted or running.

## Next: milestone 3 — VFS + libfuse adapter
1. `chonkfs-vfs`: OS-neutral file-system trait + types (lookup/getattr/read/write/readdir/create/unlink/rename/link/xattr/fsync…), errors mapped to errno only at the adapter edge.
2. `chonkfs-core`: implements it on store + meta. Tables per DESIGN.md §4.2 (`inode`, `dirent`, `extmap`, …), schema version 2 or a fresh v1 schema before any release. File data as plain store extents for now (no codec yet), but keep the block-transform stage and the codec-id slot in the extent map. Commit on `fsync`, every ~5 s, and on unmount.
3. `chonkfs-mount-fuse`: libfuse adapter (reuse the shape of `spikes/r2-bakeoff/src/fuse_hl.c` + `fuse_c.rs`), `MountBackend` trait; all unsafe lives here. `chonkfs mount` / `eject`.
4. POSIX tests (pjdfstest/fsx subset, git clone + build inside the volume), then benchmark with `spikes/r2-bakeoff/bench.sh` against APFS (risk R2).

## Open items
- Thresholds (small-file cutoff, pack sizes, cold-data age, idle delay, cache size, **metadata block size 16 KiB**) are placeholders until benchmarked.
- Metadata space overhead and the flat page table (DECISIONS.md → Milestone 2): revisit once real metadata exists.
- `max_size` stored but not enforced; reserved space (DESIGN §7) not implemented.
- No FUSE benchmark numbers yet.
- NFS spike results likely reflect the naive spike server (UNVERIFIED). Irrelevant until the NFS add-on.
- First CI run on GitHub not yet observed (workflow added in the milestone-2 commit).

## Pitch (for later marketing)
- One-liner: "a folder that takes up half the space and still works like a folder." Mount one `.chonk` file; per-type compression, duplicates stored once, self-healing; tools never notice.
- vs zip/7z: you keep working inside it. vs NTFS compression: Mac support, much stronger per-type compression, dedup, small-file packing, checksums + repair, one portable file. Be honest: NTFS is built in and native-speed.
- Publish only measured numbers (bench.sh on public repos vs APFS, zip, NTFS); no encryption or "faster than native" claims.

## Before stopping
Update this file: what changed, what's next, anything left mounted or running.
