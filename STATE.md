# STATE — resume here

_Last updated: 2026-10-12. Paused by the user after design + spikes R1/R2._

**Start a session from `~/Projects/chonkfs`** so CLAUDE.md and the project memory load.

## Status
- **Design: done.** `DESIGN.md` and `DECISIONS.md` are current.
- **Mount layer: decided.** macFUSE FSKit backend through the libfuse C API. NFS is a later add-on (don't start it).
- **Spikes R1 and R2: closed** (see `spikes/CLAUDE.md`).
- **Product code: none yet.**
- Nothing is mounted or running.

## Next: milestone 2 — core store (Rust, no compression yet)
Per DESIGN.md §4 and §7:
1. Set up a Cargo workspace (git repo already initialised on `main`) following the layout in CLAUDE.md → Engineering standards (start with `chonkfs-format`, `chonkfs-store`, `chonkfs-cli`).
2. Single-file container: A/B headers at the start plus a tail header copy (magic, version, compat/incompat/ro_compat feature flags, UUID, image-set UUID + piece index/count (1 piece in v1), sequence number, root pointer, ring of the last 8 roots, settings, BLAKE3 checksum).
3. Extents addressed by `(piece_id, offset)` (piece_id = 0; reserved for multi-file images) with a BLAKE3 checksum each; allocator (fill gaps, then append); free-space tracking.
4. Commit order: data → `F_FULLFSYNC` → header → `F_FULLFSYNC`. Open = newest valid header.
5. Metadata: redb B-tree through its `StorageBackend` trait, mirrored to two extents (risk R3; crash-test it).
6. Crash-test harness: simulate a power cut at every write, then check the image reopens at the last commit.
7. CLI: `chonkfs create` / `chonkfs check`.
8. Versioning from day one (DECISIONS.md → Versioning & upgrades): feature bitsets + tagged records in `chonkfs-format`, start `FORMAT.md`, and commit the first golden fixture image with a test that reads it (no CI yet; add GitHub Actions on the `origin` remote, github.com/ijat/chonkfs).

Design hooks milestone 2 must leave in place (all decided; see DECISIONS.md):
- `piece_id` in extent addresses + image-set fields in the header (split images, priority raised: right after compression; see DECISIONS.md → Sync-friendly mode).
- A block-transform stage between codec and store (encryption).
- Stable codec ids + a codec registry (later codecs: JPEG/zip repack).
- Rollback ring of roots (rollback now, snapshots later).
- Refcounted chunks with an on-disk hash index (dedup).
- Feature bitsets + tagged records (versioning; never auto-upgrade).

Then milestone 3: an OS-neutral `vfs` interface + the libfuse adapter (reuse the shape of `spikes/r2-bakeoff/src/fuse_hl.c` + `fuse_c.rs`), POSIX tests, then benchmark with `bench.sh` (risk R2).

## Open items
- Thresholds (small-file cutoff, pack sizes, cold-data age, idle delay, cache size) are placeholders until benchmarked.
- No FUSE benchmark numbers yet; measure once the real core is mounted.
- NFS spike results (copy-in 158 s vs 6–8 s APFS) likely reflect the naive spike server (UNVERIFIED). Irrelevant until the NFS add-on.

## Pitch (for later marketing)
- One-liner: "a folder that takes up half the space and still works like a folder." Mount one `.chonk` file; per-type compression, duplicates stored once, self-healing; tools never notice.
- vs zip/7z: you keep working inside it. vs NTFS compression: Mac support, much stronger per-type compression, dedup, small-file packing, checksums + repair, one portable file. Be honest: NTFS is built in and native-speed.
- Publish only measured numbers (bench.sh on public repos vs APFS, zip, NTFS); no encryption or "faster than native" claims.

## Before stopping
Update this file: what changed, what's next, anything left mounted or running.
