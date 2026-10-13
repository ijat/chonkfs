# chonkfs — decisions so far

Compressed, file-backed, mountable volume (VeraCrypt-like UX, heavy smart compression; encryption later).

## Architecture
- Rust core (format, compression, packing, dedup) behind a shared file-system interface.
- Native adapter per OS: macOS FSKit, Linux FUSE, Windows WinFsp.
- **Mac first**: build core + FSKit adapter only; Linux/Windows later.
- Unverified: whether macOS 27 FSKit can mount a file directly.

## Compression
- Two speeds: fast codec (zstd-1/LZ4) on write; background "squeeze" recompresses data that has stopped changing.
- Squeeze runs **when idle, plus on demand** (`chonkfs squeeze`).
- Strength is a **preset at create time** (`--level balanced|max`, default balanced).
- Type detection by magic bytes + compressibility sample; extension only a grouping hint; never store larger than the original.
- Small files packed into per-type packs (~1–4 MB, to be benchmarked); dedup (whole-file for small, content-defined chunks for large).
- Exact-byte repacking (JPEG, zip-based, PNG) **deferred**, but the format must allow adding codecs later without breaking old images.

## Image format
- **Single `.chonk` file** (not a bundle); shrinking via compaction during squeeze.
- **Grows as needed**, optional cap (`--max-size`).
- Append-only (copy-on-write) layout; two header copies point to the latest complete version → crash-safe without repair.
- BLAKE3 checksum on every block; metadata in an append-only B-tree (no fixed file-count limit).
- Header carries format version + feature flags (old readers refuse unknown required features).
- Encryption later: encrypt each block after compressing; password-protected key slots in header (LUKS-style).
- **Snapshots deferred**, format must allow them.

## Corruption safety — **paranoid by default**
- Crash: append-only writes; data → `F_FULLFSYNC` → header (plain fsync isn't enough on macOS); two header copies with sequence number + checksum.
- Bit rot: metadata always stored twice; **5% Reed-Solomon recovery data per pack by default** (`--recovery N%` adjusts, 0 disables); `chonkfs scrub` verifies + repairs.
- Bugs: squeeze/compaction = write new, verify, commit, then free old; keep last 8 versions (`--rollback`); fuzzing + simulated power-cut tests; written format spec.
- Misuse: exclusive lock + "mounted" flag; reserved space so deletes work on a full disk; warn when a sync client touches a mounted image.

## User experience
- CLI: `chonkfs create | mount | eject | info | squeeze | scrub` (flags: `--level`, `--max-size`, `--recovery`, `--case-sensitive`, `--readonly`, `--rollback`).
- chonkfs.app registers `.chonk`; double-click mounts and opens Finder. Eject via Finder or CLI; eject only flushes (no heavy work).
- Finder free space = **real host free space** (honest; never fails a copy early).
- **Case-insensitive by default**; `--case-sensitive` opt-in.
- **Small menu bar app**: mounted images, ratio, squeeze progress, eject.

## Dev-machine performance
- Bottleneck is per-call FSKit overhead, not codecs → lean on kernel caching (safe: exclusive lock).
- **Compression by activity**: hot (often rewritten) = LZ4/raw, never squeezed; warm = zstd-1; cold = full squeeze.
- **`.chonkrules`** (gitignore-style) / xattr per folder: `fast` or `passthrough` (stored on host disk, outside the image).
- Short write buffer: files created and deleted within seconds never reach the image.
- Small packs (64–256 KB) grouped by folder + per-type dictionaries for hot/warm data; big type-grouped packs only for cold.
- **Host decompressed cache: yes, capped** (default 10 GB, `~/Library/Caches/chonkfs`, LRU, each entry checked against its chunk hash). Must be disabled or encrypted once encryption lands.

## Platform, signing, license
- **Minimum macOS 27** (FSKit handler API).
- **Signing:** try a free Xcode Personal Team first (spike R1 checks whether it can sign the FSKit extension); paid Developer ID + notarization only if needed or when sharing. The Rust CLI needs only the automatic ad-hoc signature.
- **License: MIT OR Apache-2.0.**

## Spike R1 findings (2026-10-12)
- Spike builds (Rust staticlib → Swift FSKit extension, macOS 27 handler API) and registers with `pluginkit` even when ad-hoc signed.
- **Ad-hoc signed: could not be enabled.** The System Settings toggle wouldn't stay on; `mount -t chonk` (spike short name) → "Module … is disabled!". Cause UNVERIFIED: the "did not find team ID" lines in the `fskitd` log also appear for Developer-ID-signed macFUSE, whose toggle failed the same way on this Mac.
- **Free Personal Team: not allowed.** Xcode: "Personal development teams … do not support the FSKit Module capability."
- ⇒ A native FSKit adapter requires a **paid Apple Developer Program** membership, even for personal use.
- **macFUSE 5.4 FSKit backend works with no kernel extension and no reboot**: mounted with `-o backend=fskit` (mount shows `fskit`). Its kernel-extension backend reports "not available".
- System Settings quirk (macOS 27.0.1): enabling an FSKit extension **from the "By App" list doesn't stick; the "By Category" → File System Extensions list works**. (Not re-tested for ChonkFS, which is still blocked by Personal Team signing.)
- **NFS loopback** (Rust `nfsserve`) mounts as a normal user with nothing installed.
- **Retry (2026-10-13): ad-hoc signing is ruled out for good, independent of System Settings.** R1's build carried no entitlements at all (Xcode had dropped them), which alone explains "Module … is disabled". Rebuilt unsigned and ad-hoc signed by hand with `com.apple.developer.fskit.fsmodule` + app sandbox (`codesign -s - --entitlements`); registered with `pluginkit -a`, enabled via By Category → File System Extensions (stuck). `mount -F -t chonk test/demo.chonk <dir>` → "Probing resource: … com.apple.extensionKit.errorDomain error 2". Log: amfid "Adhoc signed app with restricted entitlements detected", kernel "AMFI: bailing out because of restricted entitlements", xpcproxy killed. Without the entitlement FSKit refuses the module; with it, AMFI refuses an ad-hoc signature (needs an Apple certificate + provisioning profile; the Personal Team is refused the capability). Only way around is disabling AMFI (SIP off + reboot), which is out. **A native FSKit adapter needs the paid Apple Developer Program.** Checked against Apple's "Supported capabilities (macOS)" table (developer.apple.com/help/account/reference/supported-capabilities-macos, read 2026-10-13 from the page HTML): FSKit Module is available to ADP and Developer ID, not to the free "Apple Developer" tier (App groups, the control row, is available to all three). Whether a new ADP member gets it without a request: UNVERIFIED. Xcode also refuses to sign the target without a profile ("requires a provisioning profile").
- Bake-off results: see spikes/r2-bakeoff/results-*.tsv.

## Mount layer — decided (2026-10-12)
- **Primary: FUSE via macFUSE's FSKit backend** (libfuse API; no kext, no reboot, no paid Apple account). The `fuser` crate is out on macOS; use libfuse's own API.
- **NFS loopback = future optional compatibility add-on** for users who won't install macFUSE. **Not being worked on now.**
- Native FSKit (own extension) is shelved: needs a paid Apple Developer account.
- Bake-off stopped early by choice. Only the NFS run completed (copy-in 158 s vs 6–8 s APFS; read-all 113 s vs 3.4 s; rm -rf 167 s vs 2.2 s). Likely mostly the naive nfsserve/memfs spike (UNVERIFIED). No FUSE numbers were recorded; benchmark FUSE properly once the real core exists.

## Deduplication (2026-10-12)
- **Store duplicates once, never block or merge them visibly.** Each copy stays an independent file; editing one writes new chunks for that copy only (append-only storage + refcounts).
- **Small whole files are checked while writing** (cheap). **Large-file chunk dedup (FastCDC) runs during squeeze**, keeping copies and builds fast.
- **The hash index lives in the on-disk B-tree**, not in RAM (avoids ZFS's dedup-table memory problem). BLAKE3-256; no byte-compare by default.
- **Deduplication never works across images** (matters once encryption lands).
- **`chonkfs info --dupes`** reports duplicate trees and the space they save.

## Versioning & upgrades (2026-10-12)
- **Feature flags, ext4-style, instead of one version number.** The header carries three bitsets:
  - `compat`: an older chonkfs ignores these and can still read and write.
  - `ro_compat`: an older chonkfs can mount the image read-only only.
  - `incompat`: an older chonkfs must refuse, with a clear message ("needs chonkfs ≥ X.Y").
  The header also records the image's creator version and last-writer version (diagnostics only, never used for decisions).
- **Self-describing structures:** every on-disk record has a type tag + length (+ checksum), so unknown records and fields can be skipped; the header has reserved space.
- **Never drop a decoder:** codec ids are stable forever, and every chonkfs can read every older codec and structure.
- **No silent upgrades:** a newer chonkfs mounts an older image read-write *without* changing its feature bits, so the image stays usable by the older chonkfs. New features that set `incompat` bits only arrive through an explicit `chonkfs upgrade [--dry-run]`, which lists what gets enabled and which older versions will lose access.
- **Upgrades are lazy and crash-safe:** an upgrade is one ordinary commit (flip the bits); existing data is rewritten into newer formats gradually by squeeze, never in one big pass. Until incompat data is written, `chonkfs downgrade` can clear the bits again; the pre-upgrade root stays in the rollback ring.
- **Dependency formats:** zstd/xz streams are stable standards. The metadata store (redb) has its own file format, so pin the redb version per chonkfs format feature and ship migration code if redb's format ever changes. (redb has changed its file format in the past: UNVERIFIED, check before relying on it.)
- **Tests:** a golden corpus of images from every released version (`tests/fixtures/images/<version>/`), read and verified in CI forever; forward-compat tests with unknown compat/ro_compat bits and unknown record types; fuzzing of all parsers.
- **Spec:** `FORMAT.md` documents every structure, feature bit and codec id; any format change updates it in the same commit.

## Multi-file / RAID-style images (2026-10-12)
- **Not for speed:** on one SSD it adds parity work and extra writes; across disks it mainly helps sequential throughput, which isn't the dev-workload bottleneck (per-call FUSE overhead and metadata are).
- **Future add-on** for surviving a dead disk (parity across 3+/4+ drives), FAT32's 4 GB limit, and per-piece sync/resumable transfer.
- **Format is ready now:** every extent address is `(piece_id, offset)` (piece_id always 0 in v1); the header has an image-set UUID, piece index and piece count (always 1). The add-on gets an `incompat` feature bit when it lands.

## Encryption — future, not v1 (2026-10-12)
- Goes in the block-transform stage after compression; each feature gets its own `incompat` bit. Full considerations: DESIGN.md → "Future: encryption".
- Key slots wrapping one master key (passphrase/Argon2id, key file, Keychain/Touch ID, recovery key, YubiKey); consider the `age` format for slots.
- `chonkfs encrypt` / `decrypt` convert in place lazily, with the documented caveat that old plaintext may survive (freed space, SSD, backups).
- Per-folder **vaults** with their own keys: yes. Read-only keys via signed commits: maybe. **VeraCrypt-style hidden volumes / deniability: no** (conflicts with growth, compaction, dedup).

## Name & brand (2026-10-12)
- **Renamed chonk → chonkfs:** product, CLI command (`chonkfs …`), crates (`chonkfs-*`), Homebrew (`brew install chonkfs`), app (`chonkfs.app`), repo folder `~/Projects/chonkfs`. **Images keep the `.chonk` extension**; per-folder rules stay `.chonkrules`.
- Checked 2026-10-12: `chonkfs` and every planned `chonkfs-*` crate name are free on crates.io; no `chonkfs` formula or cask in Homebrew. (`chonk` and `chonk-cli` crates are taken.) GitHub, domains and trademarks not checked.
- **Mascot: a big chonky cat.** Pair the playful brand with serious engineering messaging.
- Positioning notes (marketing, NTFS comparison): see the session summary in STATE.md → "Pitch".

## Sync-friendly mode — priority raised (2026-10-12)
Motivation: a user's Syncthing sync of a huge many-file folder takes weeks. A single image removes per-file overhead and shrinks bytes, but one giant file has problems:
- Syncthing re-hashes a whole changed file to find changed blocks, so one 300 GB image means a 300 GB rescan per change. (Block-level transfer itself is fine: only changed blocks, up to ~16 MiB each, are sent. Block-size details from memory: UNVERIFIED.)
- Squeeze/compaction move data, which looks like huge changes to a block-sync tool.
- Syncing while mounted can ship a half-written state.

Decision:
- **Split images ("pieces") move up: right after the compression milestone**, no longer a someday add-on. The image is a directory or set of ~1 GB piece files (`(piece_id, offset)` addressing is already reserved). Its `incompat` feature bit stays as planned.
- **Writes go to a few active pieces**; sealed pieces stay byte-identical for long periods.
- **Squeeze/compaction work one piece at a time**, are throttled, and can be scheduled ("only idle", "only overnight", "off").
- **Sync-safe handoff:** a piece is sealed (fully written + `F_FULLFSYNC`) before it changes on disk in a way a sync tool would ship; the header/manifest piece is written last, so a receiver always holds a consistent last commit.
- Single-file images remain the default for portability; piece mode is a create-time option (`--pieces 1G`).

## Split-image sizing & nested images (2026-10-12)
**Piece count is dynamic.**
- The user chooses only the piece size: `--pieces` = default 1 GB, `--pieces 512M` = custom.
- Pieces are added as data grows; compaction deletes emptied pieces. `--max-size` still caps the total.
- The piece size can change later via a gradual squeeze rewrite.
- On-disk layout is a folder `work.chonk/` holding `manifest` + `NNNNNN.piece`; it may appear as one bundle in Finder. Single-file stays the default.

**Nested `.chonk` inside `.chonk` is supported** (it's just a file):
- The outer image stores the inner image's (incompressible) data as-is.
- Inner `fsync` becomes a real outer commit with `F_FULLFSYNC`.
- One daemon process per mount (avoids FUSE-on-FUSE thread starvation); the outer volume implements file locks so the inner image's lock works.
- Eject order is enforced: the outer volume can't be ejected while an inner one is mounted; `chonkfs eject --recursive` does both in order.
- **Self-copy guard:** a volume refuses writes that begin with its own image's header and UUID (copying an image into itself would grow forever).
- No depth limit, only a warning. Performance cost (two FUSE hops) is documented.

## No-compression images (2026-10-12)
- **`--level none`** is supported: store codec only, no type detection, no recompression by squeeze. Levels are `none | balanced | max`; the default stays `balanced`.
- Everything else still applies: single file or pieces, crash safety, checksums + recovery data, rollback, dedup (`--dedup on|off`, default on), later snapshots and encryption. Small-file packing stays available (cuts per-file overhead even uncompressed).
- The level can be changed after creation: `chonkfs set level <level>`; squeeze converts existing data gradually.
- Use cases: already-compressed media, zero CPU cost, pure VeraCrypt-style container, encryption without compression (avoids compression-based size leaks).

## Default piece size (2026-10-12)
- **Fixed 512 MB default** for split images (supersedes the 1 GB mentioned earlier); override with `--pieces <size>`; pieces live in the `work.chonk/` folder. No auto-sizing.
- Reasoning: ~600 files for 300 GB (~4,000 for 2 TB), trivial for file systems and sync tools; worst-case re-upload on whole-file-upload clouds is half of 1 GB. Which clouds upload whole files (iCloud Drive, Google Drive, OneDrive suspected) is UNVERIFIED.

## Split-image layout: folder + `.chonk` key file (2026-10-12)
Supersedes the `work.chonk/` bundle-folder layout (a bundle only on macOS; elsewhere a strangely named folder that opens instead of mounting).
- The split image is an **ordinary folder (any name)** containing:
  - **`<name>.chonk`**: small key file = manifest with A/B header slots; double-click to mount on any OS.
  - **`pieces/NNNNNN.piece`**: 512 MB parts.
- The folder is moved and synced as one unit. The key file and each piece header carry the image UUID, so a stray or mismatched piece is detected, never misread.

## Split-image naming: the loaf (2026-10-12)
Supersedes the generic `pieces/` folder (it clashes when several images share a folder).
- `A.chonk` = key file; **`A.chonk-loaf/`** = its parts folder; parts are **slices**: `1.slice`, `2.slice`, …. Several images can share one folder.
- Renaming: `chonkfs rename A.chonk B.chonk` renames the key file and its loaf together. If the loaf doesn't match the key file's name (manual rename), chonkfs finds the sibling `*.chonk-loaf/` whose slices carry the same image UUID and offers to relink it; it never guesses across UUIDs.
- Code and docs say "slice" for a split part from now on; `piece_id` in extent addresses = slice index.
- Terminology applied across DESIGN/STATE/README: `slice_id`, `--slices <size>`, "slices" (earlier entries in this log keep "piece").
- Slice files are named **without zero padding**: `1.slice`, `2.slice`, … `600.slice`. chonkfs never relies on directory listing order (the key file holds the slice list); Finder and Explorer sort them naturally, while plain `ls` sorts them lexically, which is cosmetic only.

## Slice names: UUIDv7 (2026-10-12)
Supersedes the numbered names (`1.slice`, …).
- Slice files are named by **UUIDv7** (RFC 9562), e.g. `0192f3a1-7c2e-7b3d-9a1e-4f5c6d7e8f90.slice`: unique even across image copies and merged folders, never reused, time-ordered so they sort by age everywhere (including plain `ls`).
- No hidden slice id or climbing counter needed. The slice header repeats its own UUIDv7 + the image UUID; mount checks them against the key file's slice list, so stray, foreign or sync-conflict slices are reported, never read.
- Extents don't embed the 16-byte id: they keep a compact `slice_id` (u32) that indexes the key file's slice table (index → UUIDv7). Indexes are never reused.
- Chonkfs never depends on file order or clock correctness; the random part keeps names unique if the clock jumps. The name reveals each slice's creation time (file dates show that anyway).

## Ransomware resilience — future, with snapshots (2026-10-12)
Snapshots alone are not a defense: they live inside the image, which ransomware running as the user can encrypt or delete on the host disk, or purge via the CLI. Layers:
1. **Snapshots with a retention lock:** can't be deleted before N days, even by chonkfs; early deletion needs the user's password or Touch ID (via chonkfs.app).
2. **Ransomware detection:** chonkfs already measures compressibility per write. Mass rewrites that turn compressible files into random-looking data, plus mass renames, trigger an instant snapshot, a switch to read-only and an alert. Needs a sensitivity setting and per-folder exclusions (video export, encrypted archives cause false positives).
3. **Immutable sealed slices:** in split mode a change to a sealed slice can only mean tampering; set the user-immutable flag on sealed slices and report any modification. (Only stops naive tools: malware running as the user can clear the flag.)
4. **Off-device versioned/immutable copies:** documented guidance (Syncthing versioning, cloud version history, S3/R2 object lock). Sealed slices never change, so they suit immutable storage. The only layer that survives root-level compromise.
Messaging: "detects ransomware and freezes itself" is a complement to backups, never a replacement.

## Milestone 2 — core store: decisions and findings (2026-10-12)
Built: `chonkfs-format`, `chonkfs-store`, `chonkfs-meta`, `chonkfs-cli` (`create`, `check`). Byte-level spec: FORMAT.md.
- **Allocator state is its own mirrored record, referenced from each root**, not a table in the metadata tree (supersedes DESIGN's "free space tracked in the metadata tree"). Keeps the allocator independent of redb, whose own pages need allocating. Its extents are placed before it is serialised (carving a gap never lengthens the free list); appending it instead made the image grow 8 KiB per commit, caught by a steady-state test.
- **Extents carry no inline header.** The pointer holds the BLAKE3 checksum (ZFS-style); kind and codec live in whatever points to the extent. Structural records (allocator state, page table) start with an 8-byte kind/length envelope.
- **Rollback safety by deferred frees:** a range freed in commit S is reused only once every root in the on-disk ring has seq ≥ S. All 8 kept roots stay readable; the crash test opens every one.
- **Header-only commits** mark the image open/clean (and do writable rollback) without spending a ring entry; `ring[0].seq ≤ sequence`.
- **Tail copy** sits at `data_end` and is checked only when A and B are both invalid.
- **redb (risk R3 — fits):** logical file → 16 KiB blocks (placeholder size), dirty blocks buffered in RAM, flushed copy-on-write with a flat page table at each store commit; redb's `sync_data` is a no-op. `Meta::commit` holds redb's write slot during the flush so it captures a transaction boundary.
  - **`set_quick_repair(true)` on every write transaction is required.** Without it, every reopen after an unclean stop runs redb's full repair (verified: disabling it makes the crash test fail with "redb needed repair").
  - redb has no read-only constructor for custom backends (`open_read_only` takes a path, checked in 4.3.0 source). Read-only opens buffer any redb writes in RAM and never flush them.
  - redb pinned to `=4.3.0` because its file format is part of ours.
- **Power-cut tests** (`SimDisk`: unsynced writes may be lost in any subset, prefix or torn at 512 bytes): store 1,282 images over 141 crash points; redb on top 6,761 images over 211 crash points. Every image opened at the last or in-flight commit with exact contents. The harness itself was validated by removing the pre-header barrier, which it caught immediately.
- **`F_FULLFSYNC`:** called explicitly via `rustix::fs::fcntl_fullfsync`. (std's `File::sync_all` also uses it on Apple, checked in the Rust 1.92 std source, but crash safety shouldn't hinge on that.)
- **Space overhead (to tune):** an empty image is 260 KiB; the 300-row golden fixture is 900 KiB (19 KiB gzipped). Causes: 16 KiB blocks × 2 mirrors, frees held for 8 roots. The flat page table is rewritten at every commit (96 bytes per 16 KiB block, ~0.6% of the metadata size); it needs to become a tree once metadata gets large. Measure in milestone 3.
- `max_size` is recorded but not enforced yet.
- Images are byte-for-byte deterministic for a fixed UUID (tested), so golden fixtures are reproducible.

## Milestone 3 — POSIX findings (2026-10-13)
Gate (plan D10): own suite + `fsx` + a self-build inside the volume; pjdfstest is not required (needs root, unsupported on macOS). All gated suites run on this Mac with `CHONKFS_MOUNT_TESTS=1` (`cargo test -p chonkfs-cli --test posix --test e2e --test mount -- --ignored --test-threads=1`, plus `-p chonkfs-mount-fuse --test smoke`). Environment: macOS 27.0.1, macFUSE 5.4.0, libfuse 3.18.2, FSKit backend.
- **Suite:** `crates/chonkfs-cli/tests/posix.rs` (19 tests: open flags and positioned I/O, two-fd `O_APPEND`, truncate down/up with no stale bytes, I/O through an unlinked fd, directory errors, 50-level nesting and directory `nlink`, the whole rename matrix, `renamex_np`, hard links, symlinks incl. 1023/1024-byte targets, chmod/chown/utimes/futimes and ctime/mtime rules, xattrs, names, a case-sensitive image, a 10,000-entry directory incl. deleting while listing, 100 MiB checksum, fsync/`F_FULLFSYNC`, statfs, locks, mmap, 8 workers + a renamer against a model). Every test ejects and requires `chonkfs check` to be clean (exact space accounting), so a leak or overlap fails the test that caused it. Tests that need `mmap`, `renamex_np`, `getattrlist` or `truncate(2)` run a short Python 3 snippet (the workspace forbids `unsafe`).
- **Bug found and fixed: directory tail lost when the program deletes while listing.** Listing 10,000 entries while unlinking each one returned 9,995 of them. FSKit takes about 204 of the 256 entries a READDIR batch offers and re-requests from the last one it took; core dropped the handle's snapshot as soon as every remaining entry had gone to the sink, so the follow-up call took the fresh-listing path, where the (by then much smaller) directory made its resume offset look past the end. The snapshot now lives until the call that resumes at its end (`chonkfs-core/src/dir.rs`); regression test `lifecycle.rs::entries_the_consumer_did_not_take_are_still_listed_after_deletions` (fails without the fix, checked). Amends D23: "dropped once the end is delivered" became "dropped by the end-of-listing call". Without deletions the old code worked only because the tail batch happened to be consumed in full.
- **Limitation: `ctime` after `setxattr` is stale in FSKit's live view.** Core bumps ctime (checked after a remount: advanced), but `stat` right after `setxattr` returned the old value: FSKit re-fetches attributes only after its own mutations (F-R3; SETXATTR isn't one). Test records the live value and asserts the volume's own value after a remount. Follow-up: none possible from the file system side without a kernel-notification API under FSKit.
- **`RENAME_SWAP` replaces (D19 confirmed on 5.4.0):** `renamex_np(RENAME_SWAP)` returned 0 and left `a` missing, `b` with `a`'s data. `RENAME_EXCL` onto an existing name fails with EEXIST; onto a missing name works. `getattrlist(ATTR_VOL_CAPABILITIES)` on the mount: `VOL_CAP_INT_RENAME_SWAP` and `VOL_CAP_INT_EXCHANGEDATA` are valid and **not set** (interface caps `0x00004b80`, valid `0x001fffff`; `RENAME_EXCL` also not set), so apps that check the capability won't ask for a swap. Upstream report left to the user.
- **xattrs (D18, A12 settled):** removal and removing a missing name return 0; `setxattr(..., "", flags 0)` on a missing name creates nothing; `XATTR_CREATE` with an empty value stores an empty attribute (listed, removable); `XATTR_CREATE` on an existing name → EEXIST, `XATTR_REPLACE` on a missing one → ENOATTR; 64 KiB values round-trip; a 65,537-byte value fails with E2BIG (errno 7) as designed (follow-up: extent-backed values, see plan Risks); `com.apple.FinderInfo` (32 bytes) works on files and directories; `XATTR_NOFOLLOW` works on symlinks and doesn't leak to the target.
- **Names:** case-insensitive lookup, NFC/NFD equivalence (creating the other spelling → EEXIST; rename NFC→NFD keeps the new bytes), 255-byte and 252-byte emoji names work, 256 bytes → ENAMETOOLONG, invalid UTF-8 → EILSEQ (like APFS), and the FSKit negative cache doesn't hide a name created in another case (P7). A case-sensitive image keeps `Foo`/`foo` apart and is still normalization-insensitive.
- **Locks (D9, P12 re-checked):** `flock` and `fcntl` locks are enforced by the kernel and never reach the file system: the second `flock` on another descriptor → EWOULDBLOCK, `lockf` from another process → EAGAIN (35).
- **Other results:** `fsync`, `F_FULLFSYNC` and directory `fsync` return 0 (no-ops, D17). mmap write + `msync` and mmap reads work. `O_APPEND` from two fds keeps every write. Hard-link `nlink` of the surviving name is correct after unlinking another name. statfs available space equals the host volume's (difference 0 bytes). Measured, not gates: 10,000 file creates 19.5 s (≈ 1.95 ms each, 3 FUSE requests per create, F-R6); 100 MiB written in ≈ 0.38 s and read in ≈ 0.12 s.
- **fsx:** `fsx` 0.3.2 (crates.io, `cargo install fsx --version =0.3.2 --locked --root <scratch>`, outside the repo). Config: `flen = 1048576`, `opsize.max = 131072`, weights `close_open 2, fsync 1, fdatasync 1, truncate 3`, defaults otherwise (read 10, write 10, mapread 10, mapwrite 10); `invalidate` left off because fsx 0.3.2 calls `msync(addr, 0, MS_INVALIDATE)`, which macOS rejects with EINVAL **on APFS too** (control run), and fallocate/punch-hole/sendfile/copy_file_range stay off (not implemented by the volume). Seeds 101, 202, 303, 404 × 10,000 operations each (9–18 s per seed) on one mounted volume, mmap ops on (per seed ≈ 2,100 mapread, ≈ 2,150 mapwrite, ≈ 630 truncate, from `-v` output; the test asserts > 1,000 / > 1,000 / > 100; seed 101 gives exactly the same counts on APFS, 2162 / 2191 / 650): all "completed A-OK!", then eject + `check` clean, remount, eject + `check` clean. Instrument checks: the same config and seed 101 passes on APFS, and a run with a concurrent writer corrupting the file exits 1 with the failing operation. Replay a failure with `fsx -S <seed> -N 10000 -f fsx.toml <file>`.
- **Self-build:** `git clone --no-hardlinks` of this checkout into the volume → `git fsck --full` clean → `cargo build --offline --workspace` (24 s) and `cargo test --offline -p chonkfs-format` (9.7 s), both with `CARGO_TARGET_DIR` inside the volume (2,480 files, 554 MB) → the binary built there runs → eject (`check` OK) → remount → `git status --porcelain` empty, `git fsck --full` clean → delete the target directory (5 s) → eject (`check` OK).
- **Crash after fsync:** not tested by `kill -9` (P18, T1). Replaced by plan step 7's SimDisk and process-abort tests and step 9's durability-window and eject round trips.

## Milestone 3 — benchmark vs APFS (2026-10-13)
Tool: `bench/bench.sh` (successor of `spikes/r2-bakeoff/bench.sh`; same steps and TSV shape), reproduction in `bench/README.md`, raw rows in `bench/results/2026-10-13-m3-*.tsv`. Tree (D13): `satnaing/shadcn-admin` @ `e16c87f` (pnpm 11.6.0 install): 36,069 files, 3,918 directories, 1,485 symlinks, 325,135,270 bytes. Release build of this branch (`360663b`), macOS 27.0.1, macFUSE 5.4.0 FSKit backend, default mount (commit 1 s after activity stops, at most 5 s while busy). Median of 3 runs per kind, same session, fresh image per run. `chonkfs-sync` = `mount --sync` (commit before every change returns), copy-in only, **1 run** (≈ 81 min each; the orchestrator capped it at one).

| step | APFS (s) | chonkfs (s) | ratio |
|---|---:|---:|---:|
| copy-in (`cp -R`) | 8.55 | 281.00 | 32.9× |
| find (1st) | 0.29 | 13.76 | 47.4× |
| find (2nd) | 0.27 | 13.69 | 50.7× |
| stat-all (`du -sk`) | 0.20 | 18.96 | 94.8× |
| read-all (`tar -cf /dev/null`) | 4.43 | 139.95 | 31.6× |
| `rg -uu -c useState` | 0.71 | 8.33 | 11.7× |
| `git status` | 0.04 | 0.46 | 11.5× (APFS value has 2 digits only) |
| `tsc -p tsconfig.app.json --noEmit` | 3.54 | 8.31 | 2.3× |
| `vite build` | 1.72 | 6.75 | 3.9× |
| rm -rf | 2.43 | 71.81 | 29.6× |
| copy-in, `chonkfs-sync` (1 run) | 8.55 | 4,859.69 | 568× APFS, 17.3× default chonkfs |

Per-run spread (min–max): chonkfs copy-in 274.9–284.7, read-all 139.1–158.5 (run 1 slower), the rest within ±7 %; APFS within ±10 % (`rg` run 1 0.92 vs 0.68–0.71). Mount 0.3 s, eject 0.08 s, `chonkfs check` of the post-`rm -rf` image 0.04 s (default kind; sync kind: eject 4.9 s, `check` of the populated image 0.44 s).

**Sanity (all 7 runs: 3 APFS, 3 chonkfs, 1 sync).** After copy-in (before `rm -rf`) the volume's file/dir/symlink counts and total bytes equal the source (36,069 / 3,918 / 1,485 / 325,135,270); the md5 of every file equals the source (`.git/index` and `dist/` excluded: `git status` rewrites the index, `dist/` is build output); every symlink target equals the source; `chonkfs check` OK after every run (the default kind checks the image after `rm -rf`, i.e. exact space accounting with nothing left; the sync run was checked while holding the tree: 325,135,270 bytes in 39,234 extents, 16 MB / 748 blocks of metadata, 40,734 metadata extent copies verified). No chonkfs step was faster than APFS, so nothing needed explaining. **`cp -R` exits 1 on chonkfs in every run** (recorded exit code 1): see the bug below; the data and symlinks are complete.

**Commits and space.** Default mode: 55–57 commits during copy-in (one per 5 s interval while busy, 281 s / 5 s ≈ 56) and 76–78 per run; at the step-2 cost of ≈ 10.3 ms that is ≈ 0.6 s of the 281 s, so commits are not what makes the default copy-in slow (they stall writers only briefly; unmeasured separately). Sync mode: **347,271 commits during copy-in** (9.6 per file, 8.4 per file-system object), 4,860 s / 347,271 = 14.0 ms per commit-backed request, a little above the bare 10.3 ms commit (metadata flush on top). Image after copy-in: 463–464 MB apparent (458,848–458,924 KiB allocated) for 325 MB of data (1.43×; M3 has no compression, stored bytes = logical bytes, so this is all overhead: 16 MB of metadata mirrored ×2 and held frees for the 8 kept roots plus page-table rewrites are the suspects, **UNVERIFIED**, not attributed). Sync image 461 MB, i.e. the same overhead without the per-interval commits. After `rm -rf` the file does not shrink (528–540 MB; there is no compaction yet). Write amplification from page-aligned rewrites into 64 KiB blocks (P8, P17) was not isolated: no per-request byte counters exist; file data landed as 39,234 extents for 36,069 files.

**Per-entry costs vs the P19 floor.** Step 0 measured ≈ 145 µs per `stat` on FSKit against 1.4 µs on APFS (≈ 100×; one ACCESS round trip per stat that chonkfs cannot remove). Over the 41,472 file-system objects: `find` 332 µs per entry, `du` 457 µs, `rm -rf` 1.7 ms per object, copy-in 7.8 ms per file, `tar` read-all 3.9 ms per file. `find` and `du` are thus 2.3× and 3.2× the floor; the floor alone explains ≈ 6 s of `find`'s 13.7 s. Mutations and whole-file reads are far above any round-trip floor, so something besides the FSKit round trip dominates them; **A11** (a redb write transaction per FUSE mutation costs well under a millisecond) is not confirmed by these numbers and was not isolated. `git status` touches only the 272 tracked files (the rest is gitignored), which is why it is cheap in absolute terms.

**Bug found: `open(O_SYMLINK)` on a symlink returns ENOTSUP.** `cp -R` copies extended attributes with it, so for each of the 1,485 symlinks it prints "could not copy extended attributes … Operation not supported" and exits 1. Cause: core's `check_openable` accepts only files and directories. Reproduced with Python `os.open(p, os.O_RDONLY | 0x200000)` → errno 45 on a throwaway mount. The step-10 suite missed it because its xattr tests use path-based `setxattr(XATTR_NOFOLLOW)`. Not fixed in step 11. Candidate fix (**UNVERIFIED**): allow opening symlinks for metadata-only descriptors (`fstat`, `f*xattr`), keep read/write file-only; add a posix test (`cp -R` of a directory containing a symlink exits 0) and check what FSKit sends next.

**Caveats.** Warm cache: nothing purged (`purge` needs root), the source tree was read (md5 baseline) before the first run, APFS numbers are warm too. Spotlight not disabled and not inspected (**UNVERIFIED** whether it indexes the scratch directory or the mount). 3 runs, one machine, one session; sync kind is a single run. Scratch under `/private/tmp`. chonkfs kinds use the default `mount` flags (no tuning).

**Fixed: `open(O_SYMLINK)` on a symlink (2026-10-13).** Core's `open` (and `create` onto an existing name) now accepts symlinks; the handle is metadata-only. Evidence for the semantics is APFS itself (Python probe, macOS 27.0.1): `open(link, O_SYMLINK)` succeeds for `O_RDONLY`, `O_WRONLY`, `O_RDWR` and with `O_TRUNC` (nothing is truncated; the target and size stay); `read` and `write` through it fail with EPERM (EBADF for the wrong access mode), `ftruncate` with EINVAL (**the kernel answers read/write/ftruncate itself, not the volume**: the volume's EINVAL for read/write never surfaces); `fstat`, `fsetxattr`/`fgetxattr`/`flistxattr`/`fremovexattr`, `fchmod`, `fchown`, `futimes` and `fsync` work; after `unlink` the descriptor still works (`nlink` 0). The volume now matches APFS on every one of these, checked by running one script on both (`open_o_symlink_gives_a_metadata_only_descriptor_like_apfs`). Class coverage (every op a handle on a symlink can reach): open, create-onto-existing, getattr/fgetattr, setattr incl. `fchmod`/`fchown`/`futimes`, setattr with a size (stays InvalidArgument = EINVAL), xattr get/set/list/remove (by inode, never needed the handle), read/write (InvalidArgument in core, EPERM from the kernel), fsync, release and purge of an unlinked symlink with an open handle. `mkfifo`/`mknod` on a mounted volume fail with ENOTSUP in the kernel (FSKit), so no other non-regular kind can be opened through the mount; core still answers `Unsupported` for them. Tests: core `crates/chonkfs-core/tests/namespace.rs` (5 new), posix `open_o_symlink_gives_a_metadata_only_descriptor_like_apfs` and `cp_r_of_a_tree_with_symlinks_copies_targets_and_xattrs` (`cp -R` and `cp -Rp` exit 0 with no stderr, targets and xattrs on links and files preserved). The benchmark above ran on a build without the fix, hence its `cp -R` exit code 1.

## Milestone 3 — decisions and findings (2026-10-13)
Built: `chonkfs-vfs` (OS-neutral `Filesystem` + `MountBackend`), `chonkfs-core` (`Volume` on store + meta, fsck), `chonkfs-mount-fuse` (libfuse3 low-level C shim + safe Rust wrapper; all `unsafe` lives here), `chonkfs mount`/`eject`, `chonkfs check` for the file system. Format v1 completed in place (FORMAT.md). Measured results: "Milestone 3 — POSIX findings" and "Milestone 3 — benchmark vs APFS" above. Plan: `m3-vfs-fuse` (orchestration task), Revision 1 after the step-0 probe. Status: implemented, review pending.

### Decisions D1–D16 (outcomes)
- **D1 Format:** the fs tables joined v1 in place: `SCHEMA_VERSION` stays 1, no feature bit (nothing is released), `basic.chonk` byte-identical, new golden `fs-basic.chonk` (user-approved at the plan gate). Core refuses images without fs tables ("recreate it"). `InodeRecord` is 96 bytes (the plan said 88; its own field list sums to 96).
- **D2 FUSE API:** libfuse3 **low-level** through a C shim; P1 passed under `backend=fskit`.
- **D3 Data:** extent map, fixed 64 KiB write blocks, truncate shortens `logical_len`; the reader accepts any sorted non-overlapping mappings, so M4 chunks/packs fit. **D4:** no RAM write buffer (each write = new extents + one redb transaction); **D16:** no `chonkfs-codec` crate yet, codec/transform ids sit in the mapping and one seam module in core handles raw only.
- **D5 Concurrency:** std `RwLock` epoch (mutations read, commits write) + 64 inode stripe locks + redb's single writer; lock order epoch → stripe → refs/handles → redb → pages → store. Reads take no lock; a read on a snapshot older than the 8-root ring retries once on a fresh one.
- **D6 Names:** 1..=255 bytes of UTF-8, key = NFD (case-sensitive) or NFD + casefold (case-insensitive), original bytes kept; invalid UTF-8 → EILSEQ; `unicode-normalization =0.1.24` and `unicase =2.9.0` define name-key algorithm 1 (changing them later needs a feature bit and key migration).
- **D7 Unlinked-but-open files:** lookup/open counts in memory, `fs.orphan` row in the unlinking transaction, purge inside a commit's exclusive section, at writable open and at close.
- **D8 Permissions (user: skip in-core checks):** none in core. Rev 1: FSKit enforces no mode bits even for the owner, ignores `ACCESS` denials, mount is `noowners,nosuid,nodev`; the creator's uid is stored and FSKit's follow-up SETATTR decides the final owner. Mode bits are advisory. **D15:** real uid/gid stored.
- **D9 Locks:** no lock ops in the file system. **P12:** `flock`/`fcntl` locks are enforced by the kernel and never reach the FS (re-checked in the POSIX suite).
- **D10 POSIX gate (user):** own suite + `fsx` + self-build; pjdfstest optional and not run.
- **D11 Lifecycle:** background mount = re-exec'd child (`setsid`), never a fork; rev 1: on the 30 s readiness timeout the parent sends SIGTERM (never SIGKILL). **D12 CI:** `chonkfs-mount-fuse` builds a stub when libfuse3 is absent (`CHONKFS_FUSE_INCLUDE`/`_LIB`), `CHONKFS_REQUIRE_FUSE=1` makes absence an error; mount tests are `#[ignore]` + `CHONKFS_MOUNT_TESTS=1`. **D13 (user):** benchmark tree = pinned public repo with pnpm install. **D14 rev 1:** any existing directory is a mount point (P2); default `/Volumes/<stem>`.

### Step 0 probe results (spike r3, `spikes/r3-fuse-lowlevel/README.md`, P1–P19, macFUSE 5.4.0 / libfuse 3.18.2)
- **P1 pass.** The libfuse3 low-level API works under `backend=fskit`. **Must clear `FUSE_DARWIN_CAP_REPLY_BUF`** in `init`, else READ replies above 65,024 B fail with EIO. (Step 8: libfuse's `fuse_darwin_get_feature_flag` reports the kernel's capability, not the request, so the shim verifies `conn->want_darwin` instead.)
- **P9 (A10 false): `fsync`, `F_FULLFSYNC`, `F_BARRIERFSYNC`, directory `fsync` and `sync(1)` never reach the file system** (0 FSYNC/FSYNCDIR/FLUSH in 38 logs); `write(2)` returns after the WRITE reply. See D17.
- Removexattr arrives as SETXATTR size 0 (value set, flags 0); REMOVEXATTR never sent. RENAME_SWAP arrives as a plain rename. FSKit sends flags 0x4 (the no-replace bit) even on plain renames to a missing name.
- **P2** temp directories work as mount points; macFUSE creates and removes `/Volumes/<name>`. **P3** callbacks are concurrent, also on one inode (up to 16 threads used). **P4** uid/gid are the caller's on namespace ops and 0/0 on READ/WRITE; pid is always 0; modes arrive umask-applied. **P6** READ/WRITE/READDIR always carry a live handle. **P7** `CASE_INSENSITIVE` accepted; the FS does the case folding; FSKit keeps a negative cache. **P8** WRITE and READ up to 1 MiB; writes re-send whole cached page ranges. **P10/P11** `umount` → DESTROY; busy `umount` → EBUSY; `umount -f` → DESTROY with no RELEASE for open handles. **P13** mmap read/write/`msync` work. **P15** `fsname` is invisible, `volname` works. **P16** FSKit ignores attribute/entry timeouts and re-fetches attributes only after its own mutations. **P17** `O_APPEND` is invisible to the FS (FSKit sends absolute, page-aligned offsets). **P19** `stat` ≈ 145 µs on FSKit against 1.4 µs on APFS, one `ACCESS` round trip per `stat` even when unimplemented. `st_ino` is the FUSE inode + 2 (root 2).
- Raw-log facts (F-R2…R10): directory handles live for the whole mount, so listing snapshots are per enumeration, not per open (D23); a new small file costs 3 mutating requests (CREATE, SETATTR, WRITE); CREATE always arrives with `O_EXCL|O_CREAT|O_RDWR`.

### Plan revision 1 (after step 0) — D17–D24
- **D17 Durability (user: option a).** Commits are scheduled: about 1 s (`settle`) after the last change, at most 5 s (`interval`) after the first uncommitted change, and at eject/SIGTERM/unmount; a clean volume never commits (I-IDLE). Opt-in `chonkfs mount --sync` commits before every mutating call returns. I-PREFIX: a crash leaves the volume at one commit, in order. User text: DESIGN §5 → Durability, README, `chonkfs mount --help`. The re-raise trigger (a commit ≤ ~145 µs) was not hit: a full `Store::commit` costs ≈ 10.3 ms.

  | run | `write_extent` 4 KiB + `Store::commit` (median; p90; max) | pwrite 4 KiB + `F_FULLFSYNC` | control: pwrite 4 KiB + `fsync` |
  |---|---|---|---|
  | 1 | 10,298 µs; 11,256; 31,187 | 5,222 µs; 5,952; 9,579 | 80.4 µs; 94.2; 186.7 |
  | 2 | 10,324 µs; 11,285; 30,108 | 5,127 µs; 5,734; 21,023 | 82.2 µs; 118.5; 571.0 |
  | 3 | 10,412 µs; 11,024; 15,365 | 5,179 µs; 5,733; 8,796 | 98.6 µs; 133.5; 535.2 |

  Instrument: `crates/chonkfs-store/tests/commit_cost.rs` (`CHONKFS_MEASURE=1 cargo test -p chonkfs-store --test commit_cost -- --ignored --nocapture`), 200 rounds per kind, wall clock, temp image on the APFS Data volume, macOS 27.0.1, Apple Silicon. Sanity: plain `fsync` is ~60× faster than `F_FULLFSYNC`, so the barrier is real; the test asserts that. A bare store commit; a `Meta::commit` writes dirty 16 KiB blocks and the page table on top (same two barriers), so it is at least this.
- **Finding (P9): the nested-image fsync rule is unachievable under FSKit.** "Nested `.chonk` inside `.chonk`: inner `fsync` becomes a real outer commit with `F_FULLFSYNC`" (Split-image sizing & nested images, above; not rewritten) cannot hold on macOS: the outer volume never sees the inner image's `fsync`. An inner image's durability is the outer volume's schedule (D17) or the outer's `--sync`; the inner daemon's own commits reach the outer file as ordinary writes. Inner images should therefore be ejected before the outer one (the planned eject order does that), and the inner image's crash safety rests on its own commit protocol plus the outer volume's prefix property (I-PREFIX): after a crash the inner file is at some earlier consistent state of the outer volume. **P12 (locks):** the inner image's `flock` works without any file-system support, because the kernel handles locks locally; the "outer volume implements file locks" line is not needed on macOS.
- **D18 xattr removal:** the adapter maps `SETXATTR` size 0 with flags 0 to `removexattr` (replying 0 if missing) and size 0 with `XATTR_CREATE`/`XATTR_REPLACE` to a set of an empty value; core stays POSIX. Consequences, all verified in the POSIX suite: plain `setxattr(name, "", 0, 0)` creates nothing (and removes an existing attribute); removing a missing attribute succeeds. Follow-up: report upstream (user's call).
- **D19 rename flags:** `RENAME_SWAP` is undetectable, so the volume does a plain rename (replacing the destination); `renamex_np(RENAME_SWAP)`/`exchangedata` act as a plain rename under macFUSE 5.4. The volume's capabilities don't advertise swap or exchangedata (checked), so apps that test the capability won't ask. Because FSKit also sends 0x4 on plain renames, a plain `rename` racing a create of its target can fail with EEXIST (accepted: a visible error beats clobbering).
- **D20 lifecycle: unmount first, exit second.** No `fuse_set_signal_handlers`: the shim installs SIGINT/SIGTERM/SIGHUP handlers that write one byte to a self-pipe, a watcher thread runs `/sbin/umount <mnt>` and, if that fails, `umount -f`; the loop serves until DESTROY, then `fuse_session_unmount`, `Volume::close`, exit. Callback panics → `catch_unwind` → EIO. Uncatchable death (SIGKILL, abort, segfault) still wedges the mount.
- **D21 test safety (binding for any mount session):** T1 never SIGKILL/SIGSTOP a process that serves a mount; stop with `chonkfs eject`, `/sbin/umount` or SIGTERM/SIGINT. T2 never run `diskutil` on a mount point or a path inside it. T3 every command that may touch a mount whose daemon could be dead runs with a bounded wait (≤ 10 s, polling, never a blocking wait) and a timeout means "wedged: stop and report". T4 crash tests never crash a mounted daemon (SimDisk for power loss; a child process that never mounts for process death). T5 test mount points are unique temp directories. T6 drop guards eject, and force only when the daemon is verifiably alive.
- **D22 dead daemons:** alive = the image's lock is held **and** the registry pid exists (revised in review fix round 1: the lock is the daemon's lock on its own registry entry, see below); `eject` of a dead daemon unmounts nothing, prints that the daemon is gone and the image is consistent as of its last commit, removes the entry and exits 2; `mount` refuses a mount point with a stale entry. The CLI never runs `mount(8)`, `df` or `diskutil` and never `stat`s a registered mount point.
- **D23 listings:** a snapshot per enumeration (`readdir` at offset 0 takes a fresh one; it lives until the call that resumes at its end), not per `opendir`. A bug in the first version (snapshot dropped too early) lost the directory tail when the program deletes while listing; fixed and tested (POSIX findings).
- **D24 FSKit adapter:** `REPLY_BUF` cleared and verified (fail closed); `O_APPEND` flag ignored (FSKit strips it); `access` answered 0 without core I/O; max 16 threads, never `-s`; mount options `backend=fskit`, `volname=`, `ro`; attribute/entry timeouts are kept in `MountOptions` but FSKit ignores them; applications see `st_ino` = FUSE inode + 2 (tests compare `st_ino` only between paths; `chonkfs check` prints core inode numbers).

### Documented limits (macOS, macFUSE 5.4.0)
`fsync`/`F_FULLFSYNC` are no-ops (D17); `RENAME_SWAP`/`exchangedata` replace (D19); mode bits advisory (D8); empty-value `setxattr` with flags 0 removes (D18); xattr values above 64 KiB → E2BIG (resource forks may fail to copy; follow-up: extent-backed values); `ctime` after `setxattr` can be stale in the live view (I-COHERENT; POSIX findings); `O_APPEND` is visible to the file system only as absolute offsets (P17); other local users' access to a mount, close(2) vs RELEASE ordering, behaviour at logout/shutdown while mounted, and behaviour on a macFUSE other than 5.4.0 are **not tested**. A commit stalls writers for its duration (epoch write lock; ≈ 10 ms). One FUSE mount per process.

### P18 incident and the "stuck mount" note
During the step-0 probe (2026-10-12 ~18:01Z) a `kill -9` of the probe daemon, while mounted at a scratchpad directory, **wedged the mount**: bare `mount` and `df` hung in uninterruptible state (U), `umount -f <path>` hung (UN, "pthread_cond_timeout failed"), and `diskutil unmount force <path>` resolved to the containing system Data volume and tried to unmount that (it failed; the system was unaffected). Nothing was reachable by the implementer: killing macFUSE's FSKit module or rebooting was outside its authority. With the user's approval (2026-10-13T00:07Z), **SIGTERM to the FSKit module process `io.macfuse.app.fsmodule.macfuse`** removed the mount from the mount table and `mount`/`df` completed again; observed once, not a procedure. The four processes started during the incident (`df -H`, two `mount`, `umount -f`) are still in state U at 2026-10-13 (checked with `ps`) and can't be killed; `mount` itself works again. Consequences, all in the design: D20 (always unmount before exit), D21 T1–T3, D22 (the CLI never queries the mount table or stats a dead mount), and the user-facing "If a mount gets stuck" note in the README and DESIGN §8: stop volumes with `chonkfs eject`/SIGTERM, never `kill -9`; the image is still consistent as of its last commit (`chonkfs check`); clearing macOS's side has needed the user.

### Deviations worth knowing
Step 7's process-crash child dies by SIGKILL on itself (same uncatchable death as `abort()` without a macOS crash report; it never mounts). `chonkfs-core` crash test covers every crash point (174 points, 5,075 images, ≈ 6 s). Per-step mutation checks are listed in the orchestration notes (not repo files). Not verified: a Linux compile of the new CLI code (no Linux target installed; only `std::os::unix` and rustix APIs are used); the background parent's 30 s timeout path.

## Milestone 3 — review fix round 1 (2026-10-13)
- **D22 revised (review F1): liveness comes from the daemon's lock on its own registry entry, not the image's lock.** The daemon `flock`s its entry file before the entry gets its listed name and holds it while serving; alive = the pid exists **and** that lock is held. It still dies with the process (pid reuse stays harmless), and it never needs the image: an image that was moved, renamed or deleted while mounted, or that can't be opened, no longer leaves an entry that `eject` aborts on and `mount` refuses forever. `eject`'s "closed cleanly" is now the daemon's own verdict: it removes its entry only after closing the image succeeded, then releases the lock; an entry released but not removed means the close failed (or the daemon died) and `eject` exits 2. Moving the image while mounted still ejects by mount point with exit 0. Unreadable or malformed entry files are skipped (they can't match a mount point); an entry whose lock can't be probed counts as gone, which never sends `umount` to a possibly dead mount.
- **Format v1 completed in place (security review S1, user decision D1: no feature bit; the 0.1.0 golden fixtures are unchanged and pass).** A direct mapping covers 1 to 65,536 bytes (`MAX_MAPPING_LEN`) from an extent of at most 69,632 bytes (`MAX_MAPPED_EXTENT_LEN`, 4 KiB of room for a transform's overhead); a file's mappings start at least 4096 bytes apart (`MIN_MAPPING_SPACING`); a metadata page extent is at most one block. Invariant: work and memory per VFS read are bounded by the requested length, whatever an image claims. The reader refuses (EIO) a read that meets more mappings than the spacing allows or needs more than `2 × length + 4 × 69,632` stored bytes, before loading more; the store checks an extent pointer against the image's end before allocating. Measured with the reviewer's case A (4096 one-byte mappings over one 64 KiB extent): a 4 KiB read now reads 0 extent bytes and fails, where it loaded 256 MiB before (instrument: `SimDisk::read_bytes`, checked against one 64 KiB extent = 65,536). Other allocations sized from on-disk values were checked and are bounded by the bytes actually stored (xattr values, symlink targets, dirent names ≤ 255, allocator and page-table counts via `count()`); readdir snapshots, truncation and purges cost in proportion to a directory's or file's rows, as for any file system.
- **S3:** inode numbers above `MAX_INO` (2^63) in a directory entry or `parent`, and sizes above `i64::MAX`, are invalid on decode (constants moved to `chonkfs-format`); fsck reports them, the VFS answers EIO, so they never reach the kernel.
- **S2 probe (macOS 27.0.1, macFUSE 5.4.0, FSKit backend): FSKit passes a `com.apple.quarantine` reported by the FUSE file system to Gatekeeper.** Method: ad-hoc-signed test app bundles (each its own cdhash) opened with `open -g -n`, the app writes a marker file when it runs; `syspolicyd` log lines quoted. APFS, no quarantine: ran, `GK evaluateScanResult: 2`. APFS, quarantined: blocked, `evaluateScanResult: 0`, "Prompt shown", "Gatekeeper denial breadcrumb". chonkfs mount, no quarantine: ran (`2`). chonkfs mount, quarantine stored on the item: blocked (`0`, prompt, denial), the same as APFS. chonkfs mount, quarantine **inherited** from the image file and never stored in the image: `xattr -l` shows it, blocked (`0`, prompt, denial). A quarantined plain CLI binary run from a shell runs on APFS too (not a usable signal). So: when the image file carries `com.apple.quarantine`, `chonkfs mount` reports that value on every item that has no quarantine of its own (`MountOptions::inherited_xattrs`, `getxattr`/`listxattr` only; nothing is written into the image; an item's own value wins). Reading the image's attribute fails closed (no mount) unless it is simply absent. Gatekeeper wrote `com.apple.provenance` onto the probed items through the mount (stored in the image), as it does elsewhere.
- **F2:** `bench/bench.sh` bounds `mount(8)` (10 s) and stops on a timeout without eject or retry (exit 3); the r2 spike's one `mount(8)` is bounded too.

## Milestone 3 — review fix round 2 (2026-10-13)
- **F4: the read budget is dropped; the format's three limits are the whole contract** (supersedes the `2 × length + 4 × 69,632` rule in round 1's "Format v1 completed in place"). That budget refused reads of images that every stated limit and `chonkfs check` accept (mappings 4096 apart, each over its own 64 KiB extent). The mapping-count limit plus the per-mapping cap bound a read of `L` bytes to `1 + ⌈(L − 1) / 4096⌉` extent loads of ≤ 69,632 bytes, ≈ 17 × `L` (≈ 17.9 MB for 1 MiB), one extent in memory at a time; the S1 invariant (work and memory per read bounded by a function of the requested length) holds. Proven by counting `SimDisk::read_bytes` in `crates/chonkfs-core/tests/crafted.rs` (the reviewer's layout passes `check`, reads correctly, 16 MiB ≤ bytes read ≤ the bound). Golden fixtures unchanged. M4: packed and chunked mapping kinds need their own caps (and a per-kind bound), since a 1–4 MiB pack exceeds the direct-mapping caps.
- **F5:** registry liveness probes take a *shared* lock (`try_lock_shared`) in `liveness` and `wait_released_at`; only the daemon's lock on its own entry is exclusive. Two CLIs probing a gone entry at once no longer make it look alive.
- **S4: on a quarantined image, the image's own `com.apple.quarantine` values are ignored.** Invariant: the only quarantine an item can report is the image's (inherited) value or one set through this mount during this mount. `getxattr`/`listxattr` report the inherited value whatever the image stores; `setxattr`/`removexattr` of that name go to an in-memory per-mount table (`chonkfs-mount-fuse/src/overlay.rs`), never to the image, so Gatekeeper's own updates work for the mount; `XATTR_CREATE`/`XATTR_REPLACE` are judged against the effective value (REPLACE on an inherited-only item succeeds); removal drops this mount's value and reverts to the inherited one, never below it. Non-quarantined images are unchanged. Probe (same S2 method, macOS 27.0.1): quarantined image whose app stores the attacker's `00c1;…;Safari;` (user-approved flags) on bundle and executable → `xattr -l` through the mount shows the inherited `0081;…`, `GK evaluateScanResult: 0`, "Prompt shown", not run. The control (`00c1` stored, image not quarantined: does Gatekeeper honour an approved value?) was not run, to avoid more prompts; so whether the round-2 gap was exploitable stays **UNVERIFIED**, but it is closed either way. Gatekeeper's App Translocation (a nullfs mount of the blocked app) plus the pending prompt kept the volume busy until the suspended probe process ended; `eject --force` on the live daemon then ejected cleanly.
- **F2 (round 2): bounded waits poll and abandon; `alarm(2)` doesn't bound anything stuck.** A process in uninterruptible sleep on a dead mount ignores every signal, and a blocking `wait`, `timeout`-style wrapper, pipe or `$(…)` hangs with it. `bounded` in `bench/bench.sh` (and the r2 spike) runs the command as a background child with output to a file, polls `kill -0`, and on timeout sends one SIGTERM, reports the pid and returns 142 without waiting; a timeout on a chonkfs mount stops the script as wedged (exit 3, no eject, no retry). Checked with a stub that ignores SIGALRM and SIGTERM: limit 10 s → returned 142 after 9.6 s (the old `alarm` wrapper was still blocked at 2× its limit). CLAUDE.md T3 describes the pattern. The Rust test helpers already poll `try_wait`/`recv_timeout` and abandon on timeout.

## Milestone 3 — review fix round 4 (2026-10-13)
- **S5: on a quarantined image the inherited quarantine can't become an error.** Invariant (extends S4): for every existing item, getxattr(`com.apple.quarantine`) returns the effective value (this mount's, else the image's) and listxattr names it, whatever the image stores for that item. getxattr of an inherited name no longer reads the image's row at all; it checks only that the inode exists (ENOENT/EIO only for a missing or unreadable inode). If the volume can't list an item's attributes (a damaged key) but the inode exists, listxattr answers with the inherited names alone (logged) instead of EIO. Before this, a crafted row (an undecodable `com.apple.quarantine` value, or a key that is only the 8-byte inode prefix) turned the inherited value into EIO, which Gatekeeper or copyfile might read as "not quarantined". Images that aren't quarantined still report their own damage.
- **S6: quarantine values set through a quarantined mount are also stored in the image.** The per-mount table stays what the mount reports; the image gets the same value (`Upsert`; `XATTR_CREATE`/`XATTR_REPLACE` are still judged against the effective value). Stored values are ignored while the image is quarantined (S4 holds) and honoured once the user removes the image's quarantine, so a download saved into the volume keeps its own quarantine then, as on APFS (round 2 kept them in memory only, so they were lost). Removals through the mount only drop the mount's value and leave the image alone (no way to shed a stored quarantine from inside a quarantined mount). A read-only mount refuses both (EROFS).
- **F6:** `bench/bench.sh` runs its tree verification (find/stat/md5 over the mount) through `bounded` with `STEP_TIMEOUT`; a timeout on a chonkfs kind stops the script (`wedged`, exit 3). The r2 spike's `umount` calls are bounded (10 s) too. Every mount-touching command in `bench/bench.sh` is now bounded.

## Pre-M4 profile: where M3's time goes (2026-10-13)
Question (user): why is M3 so slow with no compression at all? **Answer: 83–97 % of each step's wall time is spent outside chonkfs's code**, in the per-request cost of macFUSE's FSKit backend (≈ 135–260 µs per request) multiplied by many requests per file. chonkfs's own handlers take 2.5–17 % of the time; the biggest single cost in them is one redb write transaction per mutation (≈ 90 µs).

Instrument: `trace` spans in the adapter (one `fuse` span per request, `op` = callback), core (`core.write_txn`, `core.epoch_wait`, `core.commit`, `core.inode_lock_wait`, `core.purge_orphans`), meta (`meta.flush`, `meta.block_load`, `redb.*`) and store (`store.read_extent`, `store.write_extent`, `store.commit`, `store.full_fsync`), aggregated by `chonkfs mount --profile FILE` (a `tracing_subscriber` layer in the CLI: count, total, mean, log2-bucket p50/p99, max per span; written at unmount). `bench/profile.sh <tree> <out>` runs each step in its own mount. Reports: `bench/results/2026-10-13-profile/`. Same tree as the M3 benchmark (36,069 files, 1,485 symlinks; re-cloned at `e16c87f`), release build, one run. Step times under profiling are close to the M3 medians (copy-in 262 s vs 281 s, find 16.3 vs 13.8, du 26.6 vs 19.0, tar 168 vs 140, rm -rf 86 vs 72; each profiled step starts from a fresh mount), so the spans don't distort the picture.

| step | wall s | FUSE requests | per file | inside chonkfs | wall per request |
|---|---|---|---|---|---|
| copy-in (`cp -R`) | 262.4 | 1,201,092 | 33.3 | 43.9 s (16.7 %) | 218 µs |
| `find` | 16.3 | 116,844 | 3.2 | 0.57 s (3.5 %) | 140 µs |
| `du -sk` | 26.6 | 148,292 | 4.1 | 0.86 s (3.2 %) | 179 µs |
| read-all (`tar`) | 167.7 | 630,553 | 17.5 | 4.24 s (2.5 %) | 266 µs |
| `rm -rf` | 85.6 | 446,433 | 12.4 | 9.02 s (10.5 %) | 192 µs |

"Inside" is the sum of the `fuse` spans (callback entry to return, in Rust); it leaves out libfuse, the C shim, `ACCESS` (answered in the shim, D24, never counted) and the client's own work. The clients are single-threaded, so the remainder is round-trip time in FSKit/macFUSE/kernel plus the tool itself. `find`'s 140 µs per request matches P19's ≈ 145 µs FSKit floor for a null `stat`, measured with no chonkfs code at all.

Findings:
- **Request count is the lever, not request cost.** Copy-in sends 33 requests per file: **12.8 `statfs`** (462,400; 6.5 µs each inside; at copy-in's ≈ 180 µs per round trip that is ≈ 80 s, an estimate, for no work), **8.6 `setattr`** (308,661; each its own redb write transaction, 91 µs mean, 28.2 s inside), 2.3 `getattr`, 2.0 `release`, plus one each of `create`, `open`, `write`, `lookup`, `listxattr`, `getxattr`, `forget`. `tar` sends 17.5 per file, among them 2.3 `statfs`, 2.0 `open`/`release`, 2.3 `lookup`, 2.3 `listxattr`, 1.6 `getxattr`. Who issues the `statfs` and why `setattr` arrives 8.6 times per file (cp's chmod/chown/utimes/chflags, or FSKit splitting one attribute set into several requests) is **UNVERIFIED**; the next step is logging `setattr`'s valid mask and timing `statfs` callers.
- **Inside chonkfs:** a redb write transaction costs 94 µs mean (`redb.commit` 88 µs of it; 386,290 in copy-in, 11.5 backend page writes each). That is A11 measured: well under 1 ms, but at 9.6 transactions per copied file it is 36 s of the 44 s inside. Reads are cheap: `fuse read` 26 µs mean, `store.read_extent` 16 µs, `lookup`/`getattr` 4–10 µs.
- **Commits are not the problem:** 53 commits during copy-in, 18.5 ms mean (`store.full_fsync` 8.4 ms × 2), 1.0 s in total. `core.epoch_wait` totals 1.05 s, but individual writers waited up to 34 ms behind a commit (p99 1 µs).
- Consequences for the follow-ups (STATE.md): readdirplus or attribute-timeout tuning can't help much (FSKit ignores timeouts, P16; `find` already makes ≈ 1 lookup per entry). The candidates are fewer requests (answer what FSKit asks without a round trip where macFUSE allows it: `statfs` frequency, `setattr` coalescing on our side as one transaction, the double `open`) and a cheaper mutation (`setattr` that changes nothing without a write transaction; redb `Durability::None` per mutation with the store commit as the only durable point, if redb's semantics allow it: UNVERIFIED). The ≈ 135–260 µs per round trip itself is macFUSE/FSKit's, and chonkfs can't remove it.

## Pre-M4 concurrency experiment: can more cores help? (2026-10-13)
Question (user): could chonkfs use multiple cores to go faster? **Answer: for one-at-a-time tools (`cp`, `tar`, `find`, `git`) barely; when the client keeps several requests in flight, yes (2.8–4.1× at 16 threads), and then the limits are redb's single writer for mutations and macFUSE/FSKit's own CPU for everything else.**

Instrument: `bench/parallel.sh` runs `bench/parallel.py` (Python threads, GIL released in each system call) over the tree's 36,069 regular files: copy (`shutil.copy2`), stat, read, unlink, with 1–16 threads, on APFS and on chonkfs, each chonkfs phase in its own `chonkfs mount --profile`. Release build, one run per point. Raw data: `bench/results/2026-10-13-parallel/` (`times.tsv`, a profile per phase and thread count, `cpu.txt`).

| phase | 1 thread | 2 | 4 | 8 | 16 | speed-up at 16 | vs APFS at 16 |
|---|---|---|---|---|---|---|---|
| copy | 226.7 s | 216.0 | 176.3 | 98.0 | 68.0 | 3.3× | 12× slower |
| stat | 16.9 s | 11.5 | 8.3 | 6.4 | 6.0 | 2.8× | 12× |
| read | 46.9 s | 30.2 | 19.0 | 13.1 | 11.6 | 4.1× | 6× |
| unlink | 88.8 s | 61.6 | 36.7 | 32.8 | 31.8 | 2.8× | 21× |

- **The macFUSE/FSKit pipeline is the ceiling for stat and read**, and it is CPU-heavy. Sampled with `top` during 16-thread phases (`cpu.txt`): macFUSE's FSKit module process (`io.macfuse.app.fsmodule.macfuse`) used 290–400 % CPU and `fskitd` 90–120 %, against chonkfs's 105–160 %. chonkfs's handlers are busy only 2–4 s of a 6–12 s phase, so its own threads mostly wait. Which component saturates first (the module's threads, `fskitd`, the kernel) is **UNVERIFIED**.
- **Mutations hit redb's single writer.** At 16 copy threads the threads spent 61.5 s in total waiting in `redb.begin_write`, and the writer slot was held ≈ 50 s of the 68 s wall (`core.write_txn` minus the wait), so copy is close to writer-bound; each transaction also got slower under load (`redb.commit` mean 78 → 143 µs). 2 and 4 threads gained almost nothing (1.0×, 1.3×) for reasons not isolated (UNVERIFIED).
- **Unlink stops scaling at 4 threads although chonkfs isn't busy** (≈ 4.8 s of handler time in a 32 s phase, no writer contention: `redb.begin_write` 1.4 µs mean). The limit is outside chonkfs; serialization of namespace changes per directory in FSKit/the kernel is a guess (UNVERIFIED).
- **Single-threaded tools gain at most what chonkfs's own share is** (Amdahl, from the pre-M4 profile): copy-in ≤ 1.2×, `tar` ≤ 1.03×, `find` ≤ 1.04× if chonkfs's handlers took zero time. Their requests arrive one at a time and each waits ≈ 140–260 µs in FSKit; extra cores can only take chonkfs's part off the critical path (reply first, apply later), which is that small share.

Where multiple cores do pay (candidates, all UNVERIFIED until measured):
1. **Bypass FUSE for bulk work:** a `chonkfs` subcommand that imports or exports a folder straight through `chonkfs-core` (no FSKit round trips, N worker threads, batched transactions). Copy-in is 28–41× APFS through FUSE and only the per-request cost stands between them.
2. **Batch mutations into shared redb transactions** (group commit across FUSE threads: one leader commits the queued operations of all waiting threads in one transaction). This attacks the single-writer limit at 16 threads and the 94 µs per mutation at 1 thread. It needs care with I-ATOMIC (an operation's error must not abort the others').
3. **M4: keep compression off the request path and spread it over cores.** A request already costs 140–260 µs in FSKit, and chonkfs's handlers 5–130 µs; inline compression of every 64 KiB write would add that much again per request. The M4 plan's background squeeze (DESIGN §5) should run in a worker pool (one pack per core, zstd's own multithreading for large packs), with a cheap path or plain extents on the write itself.
4. Fewer requests per file (pre-M4 profile: 12.8 `statfs`, 8.6 `setattr` per copied file) helps one-at-a-time and parallel clients alike.

## Mount-layer re-check: FUSE vs NFS vs native FSKit (2026-10-13)
Question (user): would NFS, or an own FSKit extension (needs the paid program, see Spike R1 retry), be faster than macFUSE's FSKit backend? One run each, same tree as the M3 benchmark, warm host cache.

| step (s) | APFS (M3 median) | chonkfs / macFUSE (M3 median) | memfs / macFUSE (r2) | memfs / NFS (r2) | exFAT image, Apple's FSKit module |
|---|---|---|---|---|---|
| copy-in | 8.55 | 281.0 | 221.2 | 224.7 | 53.6 |
| find-1 | 0.29 | 13.76 | 12.18 | 4.10 | 0.87 |
| find-2 | 0.27 | 13.69 | 11.61 | 0.33 | 0.66 |
| du (stat-all) | 0.20 | 18.96 | 17.44 | 0.23 | 0.87 |
| read-all (tar) | 4.43 | 139.95 | 138.95 | 236.14 | 11.17 |
| rg | 0.71 | 8.33 | 8.84 | 30.60 | – |
| git status | 0.04 | 0.46 | 0.54 | 0.22 | – |
| rm -rf | 2.43 | 71.81 | 61.43 (rc 1) | 199.98 | 13.75 |
| one-file `stat` loop, µs/call | 1.5 | 138.1 | – | – | 1.3 |

Instruments: `spikes/r2-bakeoff/bench.sh` (steps now bounded) with the spike's in-memory file system behind libfuse2's high-level API on macFUSE's FSKit backend and behind `nfsserve` 0.11 (`mount_nfs … vers=3,tcp,actimeo=120`), raw rows in `spikes/r2-bakeoff/results-{fuse,nfs}-2026-10-13.tsv`; `bench/results/2026-10-13-fskit-floor/` (script + rows): a 2 GB `hdiutil` exFAT image, `mount` shows `(exfat, …, fskit, …)`, the `stat` loop is 20,000 `os.stat` of one file after one warm-up call. APFS's 1.5 µs matches P19's 1.4 µs.

- **macFUSE's FSKit backend is the bottleneck, not FSKit.** chonkfs and the in-memory spike are about equally slow through macFUSE (copy-in 281 vs 221 s, find 13.8 vs 12.2 s), so chonkfs's own code isn't what makes M3 slow (confirms the pre-M4 profile). Apple's own FSKit module answers a repeated `stat` in 1.3 µs (as fast as APFS: the kernel serves it without a round trip) where macFUSE takes 138 µs, and runs the tree steps 3–30× faster than macFUSE (find 0.87 vs 12.2 s; tar 11.2 vs 139 s; copy-in 53.6 vs 221 s).
- **Caveats on the FSKit number (all UNVERIFIED):** exFAT is a block-device module; FSKit may give block-device modules paths (kernel-side caching or I/O) that a module over a path URL resource (a `.chonk` file, like spike R1) does not get, so this is an upper bound for an own extension, not a prediction. exFAT has no ownership, a different on-disk structure and fewer attributes, and chonkfs's own work (≈ 3–17 % of today's time) comes on top.
- **NFS is not uniformly better:** the client's attribute cache makes repeated metadata walks nearly free (find-2 0.33 s, du 0.23 s, git status 0.22 s), but data reads and deletes got slower than macFUSE (tar 236 vs 139 s, rg 30.6 vs 8.8 s, rm -rf 200 vs 61 s), and copy-in ties (225 vs 221 s). How much of that is the naive spike server (nfsserve's readdir scans for its cookie; no read-ahead tuning) is unknown. NFSv3 also has no xattrs (AppleDouble `._` files, so no quarantine handling as built in M3), and Windows ships an NFS client only on Pro/Enterprise.

## Mount backends prepared for a native FSKit swap (2026-10-13)
User decision: keep macFUSE for now; make swapping in an own FSKit extension cheap later. Design: DESIGN.md §3 → "Backends and the native FSKit swap".
- `chonkfs-vfs`: `MountBackend` is now an enum over `ServingBackend` (this process serves; FUSE; `serve`, `check_available`, `request_unmount`) and `SystemBackend` (the OS runs the file system; `mount(image, opts)`). `MountOptions` lost `inherited_xattrs`.
- The quarantine overlay moved from `chonkfs-mount-fuse/src/overlay.rs` to `chonkfs_core::InheritedXattrs`, a `Filesystem` decorator the CLI wraps around the volume; the FUSE adapter no longer has any xattr policy (its D18 mapping of `SETXATTR` size 0 to a removal stays at the edge). Behaviour unchanged: the S4/S5/S6 unit tests moved with it (one added for names that pass through), and the gated mount suites' quarantine tests still pass.
- CLI: backend registry (`backend.rs`), hidden `--backend` (default `fuse`, passed to the background child); `fskit` is a `SystemBackend` stub that refuses with the reason (paid program). `unmount_self` goes through `ServingBackend::request_unmount`, so the CLI's mount path names no FUSE item.
