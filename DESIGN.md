# chonkfs — design (draft 1, 2026-10-12)

A single-file, mountable, heavily compressed volume. VeraCrypt-style UX, smart per-type compression, crash- and rot-safe. Encryption later. Mac first. Decisions log: [DECISIONS.md](DECISIONS.md).

Items tagged **UNVERIFIED** come from memory or a single forum report and must be confirmed by a spike before relying on them.

---

## 1. Goals / non-goals

**Goals (v1, macOS)**
- `chonkfs create` → one `.chonk` file; double-click or `chonkfs mount` → a Finder volume; manual eject.
- Heavy compression chosen by content type; packing small files; dedup.
- Millions of small files (dev trees, `node_modules`, git) without falling over.
- Crash-safe without repair; detect *and repair* bit rot by default.
- Image shrinks after deletes.

**Not in v1 (format must allow them)**: encryption (§12), snapshots, exact-byte repacking of JPEG/zip/PNG, parity across slices, NFS loopback add-on, Linux/Windows adapters.

## 1a. Why chonkfs — what it uniquely solves

Each slice exists somewhere already. What doesn't exist on macOS without a kernel extension is the **combination**. That claim comes from reasoning, not a market survey (UNVERIFIED).

| | zip / 7z / tar.zst | APFS compression | DwarFS / SquashFS | VeraCrypt / ZFS in a file | **chonkfs** |
|---|---|---|---|---|---|
| Work inside it live (git, IDE, builds) | ❌ extract first | ✅ | ❌ read-only | ✅ | ✅ |
| Changing 1 file costs | rewrite the archive (7z solid: whole block) | that file | rebuild the image | that block | that chunk |
| Compression | one codec, set when archiving | weak (LZFSE), per file, doesn't apply automatically | strong, small files packed together | none / one codec | per type, small files packed, deduplicated, recompressed later |
| New files compressed automatically | n/a | ❌ | n/a | ZFS ✅ | ✅ |
| Survives a crash mid-write | ❌ zip's file index at the end gets lost | ✅ | n/a | ✅ | ✅ A/B headers |
| Repairs bit rot | ❌ (RAR has recovery records) | ❌ | ❌ | ZFS: only with redundant disks | 5% recovery data is written (0.4.0); repair arrives with `scrub` (M5 M3) |
| File shrinks after deletes | ❌ | ✅ | n/a | ❌ | ✅ compaction |
| Needs a kernel extension on Mac | ❌ | ❌ | macFUSE | ✅ | ❌ (macFUSE FSKit backend) |

**Where zip still wins:** anyone can open it with nothing installed. chonkfs needs chonkfs, so offer `chonkfs export --zip|--tar.zst` for handing files to other people.

## 1b. Transferring an image over the network
- **Integrity:** every extent and header is BLAKE3-checksummed, so `chonkfs check` on the receiving side proves the copy is bit-exact. `chonkfs info --hash` prints one image hash to compare on both ends.
- **Damage in transit:** the recovery data (0.4.0) is what lets `scrub` (M5 M3, not built yet) repair scattered corruption, up to 5% per pack; today `check` detects it. A truncated transfer is detected through the tail header and recorded length. Everything up to the last intact root stays readable.
- **Never copy a mounted image with plain tools:** squeeze and compaction can move data mid-copy. Provide `chonkfs send` / `chonkfs export` to stream a consistent copy of a committed version; `cp` and `rsync` on a mounted image warn or refuse (via the mounted flag and lock).
- **Incremental sync:** append-only writes suit `rsync --inplace`, but compaction moves data and makes the deltas worse. Later: `chonkfs sync` that ships only new packs and roots.
- **Portable by construction:** fixed little-endian layout, no host IDs, case and Unicode-normalization policy recorded in the header. Image size is limited only by the target file system (FAT32 caps a file at 4 GB; exFAT and APFS are fine). Split volumes could come later.

## 2. Architecture

```
chonkfs-core (Rust, no OS code)
  ├─ store     : single-file container, extents, headers, allocator, compaction
  ├─ meta      : CoW B-tree (redb via custom StorageBackend) — inodes, dirents, extent maps
  ├─ codec     : type detection, codec pipeline, packs, dictionaries, dedup
  ├─ ecc       : Reed-Solomon recovery data, scrub
  └─ vfs       : OS-neutral file-system interface (lookup/getattr/read/write/readdir/rename/…)
chonkfs-mount-fuse  ──►  libfuse adapter (C shim) → macFUSE FSKit backend   macOS
(crate layout: CLAUDE.md → Engineering standards)
                        (later: NFS loopback add-on, own FSKit extension if a paid account appears)
                        chonkfs.app (host app, menu bar, double-click, CLI wrapper)
later: chonkfs-fuse (Linux), chonkfs-winfsp (Windows) on the same vfs trait
```

## 3. Mount layer

**Decided:** primary = FUSE through **macFUSE's FSKit backend** (libfuse API, no kernel extension, no reboot). Later, an optional **NFS loopback** add-on for users who won't install macFUSE. Our own FSKit extension is shelved because it needs a paid Apple Developer account (see DECISIONS.md); the code is prepared for swapping it in (Backends and the native FSKit swap, below). The FSKit findings below remain as background.

### FSKit findings

- FSKit exists since macOS 15.4; **macOS 26 added `FSPathURLResource`**, which lets a module mount a plain path. That is our case: the source is the `.chonk` file, so no `hdiutil attach` is needed. Flow: `mount -t chonk ~/x.chonk /Volumes/x` (spike R1 used short name `chonk`), where that is the `FSShortName` in the extension's Info.plist. In `loadResource`, cast to `FSPathURLResource` and call `startAccessingSecurityScopedResource()`.
- **macOS 27 adds a handler-style API** (`FSVolume.Handler`, `ReadWriteHandler`, `XattrHandler`, `DataCacheHandler`, `SeekRegionHandler` for SEEK_HOLE/DATA). The older `*Operations` protocols are deprecated. Only `KernelOffloadedIOHandler` and `SeekRegionHandler` have a confirmed 27.0 availability tag; the rest is UNVERIFIED.
- Kernel-offloaded I/O needs a block device. Because chonkfs data is compressed, **every read and write goes through our extension process**. That is the main performance risk.
- Packaging: an app extension inside a host app, with the `com.apple.developer.fskit.fsmodule` entitlement. The user has to **enable it once** in System Settings → General → Login Items & Extensions → File System Extensions. No kext.
- Forum reports (UNVERIFIED as Apple guidance):
  - DiskArbitration-based mounting only works with block devices.
  - `mount` from a **sandboxed** app looks unworkable, so the host app likely ships as a non-sandboxed Developer ID app that runs `mount`.
  - Path resources need the Info.plist key `FSRequiresSecurityScopedPathURLResources`.
- Distribution outside the Mac App Store probably needs a paid Developer ID and notarization (UNVERIFIED).
- Known complaints:
  - Higher CPU than macFUSE; ExtendFS calls FSKit slower than a kext.
  - Missing readdirplus, fallocate and copy_file_range.
  - No information about which process made a request.
  - Intermittent mount failures on macOS 26.
- Fallback if FSKit performance isn't good enough: libfuse3 through **macFUSE's FSKit backend** (`-o backend=fskit`, macOS 26+) or **FUSE-T**. The `vfs` trait makes swapping cheap.
- Code to learn from: Apple's PassthroughFS sample; ExtendFS (read-only ext4 in Swift, GPLv3, so read it but don't copy).

**Minimum OS: macOS 27** (decided): use the handler API directly.

### Backends and the native FSKit swap (2026-10-13)

Measured since (DECISIONS.md → "Mount-layer re-check"): macFUSE's layer, not FSKit, is what makes M3 slow (Apple's own FSKit module answers a repeated `stat` in 1.3 µs against macFUSE's 138 µs). A native extension is therefore the planned upgrade once there is a paid account; until then macFUSE stays. The code is shaped so the swap touches only a new adapter and the backend list:

- **Two kinds of backend** (`chonkfs-vfs`): a `ServingBackend` serves the volume from the `chonkfs mount` process (FUSE today; NFS loopback, WinFsp later); a `SystemBackend` asks the OS to mount and the OS runs the file-system code itself (an own FSKit extension, which opens the image in its own process). `MountBackend` is the enum over both; `chonkfs mount --backend <name>` (hidden, default `fuse`) picks one from the CLI's registry (`crates/chonkfs-cli/src/backend.rs`). `fskit` is listed and reports that it needs the paid program.
- **Mount-wide policy lives above the adapters.** The inherited quarantine (security reviews S2, S4–S6) is `chonkfs_core::InheritedXattrs`, a `Filesystem` decorator. A serving backend gets the volume already wrapped; a native extension must wrap the volume it opens the same way, taking the quarantine value from the mount request. Adapters only translate requests and errors.
- **What a native FSKit adapter needs** (not built): a `chonkfs-mount-fskit` crate built as a static library with a C ABI over `Volume` (open the image, the `Filesystem` calls, commit and close at unmount; all `unsafe` there, as in `chonkfs-mount-fuse`); the Swift extension in `apps/macos` mapping FSKit items to inode numbers and its handler calls onto that ABI; and the `SystemBackend` mount call (`mount -F -t chonk <image> <dir>`). Differences to plan for: no daemon of ours holds the mount, so the registry and `eject`'s "closed cleanly" signal (D22) need an extension-side equivalent; `fsync` and durability follow D17 unless FSKit forwards them (UNVERIFIED); whether a module over a path URL resource gets the speed measured for exFAT's block-device module is UNVERIFIED.

## 4. On-disk format

### 4.1 Container layout (single file, grows on demand)
```
[Header A 4K][Header B 4K][ extents … appended / reused … ][Tail header copy 4K]
```
- **Headers:** magic, format version, `compat` / `incompat` / `ro_compat` feature bitsets (ext4-style), image UUID, sequence number, pointer to the root of the metadata tree, a ring of the last 8 roots, allocator state root, settings (level, recovery %, case sensitivity, cap), and a BLAKE3 checksum of the header. A and B alternate; on open, take the highest valid sequence number. The tail copy is a last resort if the start of the file gets overwritten.
- **Versioning:** compat / ro_compat / incompat feature bitsets; self-describing tagged records; decoders never removed; no silent upgrades (`chonkfs upgrade [--dry-run]`, lazy rewrite by squeeze, `downgrade` until incompat data exists); golden-image corpus in CI. Details: DECISIONS.md → Versioning & upgrades; spec in `FORMAT.md`.
- **Extent:** pointers are `{slice_id, offset, len, checksum}` (slice_id is always 0 in v1; split images index the slice table, §4.4). Every extent is BLAKE3-checksummed; codec and kind live in the metadata that points to the extent. **Implemented (M2):** free space is tracked in a mirrored allocator-state record referenced from each root (not in the metadata tree, so the allocator doesn't depend on redb); the allocator fills free gaps before appending, and freed space is reused only after every root in the rollback ring has let go of it. Byte-level spec: FORMAT.md.
- **Shrinking:** compaction moves live extents from the tail into gaps, commits, then calls `ftruncate`. It never moves anything that isn't committed yet. **As built (M4):** background squeeze never drops rollback history, so the file shrinks only as later commits let the old roots go; `chonkfs squeeze --compact` (offline) drops all but the newest root, relocates data extents and metadata blocks downwards in up to 16 passes of up to 3 commits each, and truncates at once (§5). **Follow-ups (2026-10-14):** it first runs redb's own compaction (`Meta::compact`: `Database::compact()`, then closes and reopens redb: redb's close commit records the allocator state, which its compaction commits don't, so it is the quick-repair boundary, and it trims the file, which an ordinary boundary can't: compaction leaves no free page, so that commit doubled redb's file and pinned the new end), so the passes see the metadata compacted. Their own transactions regrow redb's file (holes, mostly), so the close compacts redb once more, after the last write; the closed image keeps redb at its compacted length plus a few pages, and `squeeze --compact` reports that closed length; `chonkfs check` prints the stored metadata bytes (both copies of every block and of the page table) next to redb's logical length. A rollback root whose `data_end` lies past the file end after a trim still opens (FORMAT.md → Opening, step 3).

### 4.2 Metadata
- The **redb** B-tree is embedded through its public `StorageBackend` trait (`len/read/write/set_len/sync_data`). The backend maps redb's logical address space onto metadata extents inside the image and **mirrors every write to two extents**, which gives the two metadata copies. `sync_data` = `F_FULLFSYNC`. **Implemented (M2), risk R3 closed:** redb's writes are buffered as 16 KiB logical blocks and flushed copy-on-write with a page table at each store commit, so redb's own `sync_data` is a no-op. A power-cut test over every write found no corruption and no redb repair on reopen (DECISIONS.md → Milestone 2 findings).
- **Write transactions are one-phase redb commits; every store commit captures a quick-repair boundary (follow-ups, 2026-10-14).** Each metadata write transaction is `Durability::Immediate` with quick repair and two-phase commit off: redb skips the allocator-state record and the second header flush, which were most of a small transaction's cost, but still frees the pages it replaces for the next transaction. Before every flush, `Meta::commit` makes one empty Immediate + quick-repair commit (the boundary), which records the allocator state, then holds redb's writer slot while it flushes; it repeats the boundary until the slot it takes has seen no transaction since, because a one-phase commit landing in that gap would leave a flushed header without allocator state, and the image would need redb repair. So every flush is a complete quick-repair commit and crash semantics are unchanged. Not `Durability::None`: redb can't reuse pages a non-durable commit frees from its last durable root until the next durable commit, so windows of them (a squeeze rewrites whole packs' extent rows) raised redb's high-water mark for good: +40 % stored metadata after squeeze + compact on 3,300 files, even with every 64th transaction durable. One-phase commits measured ≤ the old metadata size (93 vs 95 blocks after squeeze + compact) at 0.42× the old per-transaction cost (29 vs 70 µs, single-row update, commit share included; release, SimDisk) (DECISIONS.md → Follow-ups — metadata transactions).
- **Metadata blocks are stored compressed (0.3.0, incompat feature `compressed-meta`, FORMAT.md → Feature `compressed-meta`).** At each flush a changed block is compressed with zstd level 3 and kept compressed only if that saves a 4 KiB extent block; the page table (record kind 3) names each block's codec and transform, so encryption can add a transform later without touching codecs. Mirroring is unchanged. Decoding goes through one helper (`chonkfs-meta/src/coding.rs`) that checks an entry's limits before reading it and decodes to exactly 16 KiB, so a crafted table can't make one page read load or decode more than 20 KiB / 16 KiB; `check` and the loader share it. Level 3, not higher: zstd-19 measured 2 ms per block, which a 1,000-block flush would spend inside the commit's exclusive section (D7). Cost measured in the commit (release, SimDisk, `chonkfs-meta/tests/flush_cost.rs`): about 41 µs per block for compress + round-trip decode alone, 8–10 µs net per written block (the smaller copies hash and write faster); bound 60 µs. **Relocation with copies of different sizes:** the store, not the planner, guarantees that metadata only moves down: `Meta::commit_relocating(above)` copies a block's stored bytes (no re-encoding) with `Store::write_mirrored_below`, which places both copies below `above` or neither, so a block that doesn't fit stays where it is; `threshold()` in compaction only picks `above`, by simulating first fit with each copy's size (D9). `squeeze --compact` also recompresses raw blocks that would shrink, so one compact converts an upgraded image. Images without the bit keep kind-2 tables and raw blocks (I-NOUPGRADE). Space: 2.0–2.2× on node_modules metadata (planner probe 2.18×; the measurement test's synthetic rows 2.01×); bench numbers come with the Phase B checkpoint.
- Tables (exact keys and records in FORMAT.md → File system). **Exist now (M3):** `fs.super`, `fs.inode`, `fs.dirent`, `fs.extmap`, `fs.xattr`, `fs.symlink`, `fs.orphan`, and the allocator's `free` record (stored in the root ring, not in redb; DECISIONS.md → Milestone 2). **Exist now (M4, incompat feature `packed`, FORMAT.md → Feature `packed`):** `chunk`, `pack`, the `next_pack` row and the kind-2 `extmap` mapping; `dict` is deferred to a later feature bit (D5: solid 256 KiB packs already reach most of the ratio dictionaries would add).
  - `inode`: id → kind, mode, owner, link count, size, times, flags (extended attributes live in `xattr`).
  - `dirent`: (parent, name-key) → inode. The name key is NFD-normalized, and case-folded as well on case-insensitive images; the original name is stored alongside.
  - `extmap`: (inode, file offset) → mapping (codec, transform, logical length, extent). Writes map 64 KiB blocks straight to raw extents (kind 1); squeeze adds kind-2 mappings that name a chunk. Mappings are capped (64 KiB logical, 68 KiB stored per direct mapping, starts ≥ 4 KiB apart) so a crafted image can't make one read load and hash gigabytes (at most ≈ 17 × the requested length, from these caps alone); new kinds bring their own caps (FORMAT.md → Extent mapping).
  - `xattr`, `symlink`, `orphan` (unlinked files still open): as named.
  - `chunk`: BLAKE3 of the chunk → (pack, skip, len, refcount).
  - `pack`: id → (extent, codec, transform, raw length, live bytes); one extent holds one compressed frame of at most 1 MiB. The recovery-data ref isn't part of this record: it has a table of its own.
  - `recovery` (0.4.0, `ro_compat` feature `recovery`, FORMAT.md → Feature `recovery`): pack id → (k data shards, m parity shards, the pack's checksum, the parity extent, an 8-byte hash per 4096-byte block of pack and parity). A row is *current* for a pack when its k and checksum match the pack's (`RecoveryRecord::binds`, the one definition); a pack without a current row is unprotected, not inconsistent. `ro_compat`, not `incompat`: an older build reads everything else, but would free and move packs without their rows, so it may open the image read-only only (observed with 0.3.0, FORMAT.md → What older builds do).
  - `dict`: trained zstd dictionaries. **Not built** (D5); it will come with its own incompat bit.
  - `free`: free-space index.
- Inode and directory sizes have no fixed limits; there's no inode table to run out of.

### 4.3 Data: packs and chunks (as built in M4)
Data flows kind-2 mapping → chunk → pack → extent: a mapping names a chunk by its BLAKE3, the chunk row says where in which pack those bytes are and how many mappings name it, the pack row points at one extent holding one compressed frame of at most 1 MiB (FORMAT.md → Feature `packed`). Moving or repacking data rewrites only chunk or pack rows.
- **Small files** (at most 64 KiB, `SMALL_MAX`) go into **solid packs**: one open pack per detected class (text, machine code per architecture, binary), filled in inode order (about creation order, so a `cp -R` tree stays together) and compressed as one unit once it holds 256 KiB raw or 1,024 files. A decompressed-pack LRU cache (32 MiB, RAM, keyed by the pack extent's checksum, codec, transform and raw length) absorbs repeated reads; the 10 GB host-disk cache of §5a is not built.
- **Larger files** are cut on a fixed **1 MiB grid** (D3), one chunk per pack, deduplicated by BLAKE3. Byte-granular FastCDC is deferred: it needs a general writer that re-bases chunk references at arbitrary offsets. Grid chunks still deduplicate identical files and blocks, appends and in-place page edits (databases, VM images); an insertion that shifts bytes defeats them. The format keeps CDC possible (kind-2 mappings may start anywhere at least 256 KiB apart).
- **Deduplication** happens in squeeze, not while writing (D4): background squeeze or `chonkfs squeeze` hashes cold data and references an existing chunk only after decoding it and checking that its bytes hash to the key (a crafted chunk row can't make a file read someone else's bytes). Refcounts free a chunk, and its pack once no chunk is live, when the last mapping goes. Never across images. `chonkfs info --dupes` is not built; `chonkfs check` prints the bytes saved by sharing.
- A 1 MiB unit of zeros becomes a hole (no mapping).
- A write into packed data turns the touched mapping's whole range (at most 1 MiB) back into raw 64 KiB blocks; squeeze packs it again once it is cold. A truncate through a kind-2 mapping keeps the chunk reference and shortens `logical_len`, so the chunk (and its pack) stays alive.
- **Parity extents (0.4.0).** A pack's stored bytes, zero-padded to 4096-byte blocks, are the k data shards of a Reed-Solomon code over GF(2^16); the m parity shards sit in one extent of their own, m = max(1, ⌈k × `recovery_percent` / 100⌉), at most k. Squeeze and repack write the pack, its parity and its row in one epoch section and one transaction; freeing the pack frees its parity and row; `squeeze --compact` moves parity like any extent; a squeeze backfills packs without a current row (an upgraded or 0.3.0-squeezed image). A pack survives up to m damaged blocks anywhere in pack plus parity, **in principle**: the round trip is proven on the golden image (every pack rebuilt from m damaged blocks, one more block gives an error, never wrong bytes), but nothing in the product calls `reconstruct` yet (M5 M3). Measured cost, 2026-11-04, on the 36,067-file bench tree squeezed and compacted: parity 5,304,320 B (+6.9 % of the 77.1 MB image at 0 %), rows 433,408 B (3.2 % of the stored metadata, both copies), image 83,148,800 B against 77,139,968 B (+7.8 %); all 941 packs protected (DECISIONS.md → "M5 M2").
- **Reads of crafted images stay bounded by the request:** per-kind caps and starts at least 4 KiB (kind 2: 256 KiB) apart bound a 1 MiB read to about 23 MB loaded and 5 MiB decoded, and `chonkfs check` agrees with the reader (FORMAT.md → Limits that bound a read).

### 4.4 Split-image layout (`--slices`, default 512 MB): the chonk and its loaf
```
projects/                 any folder; several images can live side by side
├── A.chonk               key file: A/B header slots (version, flags, image UUID, slice size,
│                         slice table (index → UUIDv7), metadata root, checksum); double-click to mount
├── A.chonk-loaf/         A's parts folder (a loaf of slices), named by UUIDv7
│   ├── 0192f3a1-7c2e-7b3d-9a1e-4f5c6d7e8f90.slice   sealed: untouched except by squeeze/compaction
│   ├── …                                            each = slice header (own UUIDv7, image UUID) + extents
│   └── 0192f7c4-…-….slice                           active slice: new extents are appended here
├── B.chonk
└── B.chonk-loaf/
```
- Extents store a compact `slice_id` (u32 index into the key file's slice table, never reused), not the 16-byte UUID.
- `chonkfs rename` moves the key file and its loaf together; a mismatched loaf is relinked only when its slices carry the key file's image UUID.
- Extent address = `(slice_id, offset)`. Single-file mode is the same format with one slice and the headers inside the file.
- **Commit:** append to the active slice → `F_FULLFSYNC` → write the other header slot in the key file → `F_FULLFSYNC`. Per commit a sync tool sees one slice + the key file change.
- **Seal:** when the active slice reaches the slice size, it is flushed and closed; a new active slice starts.
- **Delete / compaction:** freed space in sealed slices becomes dead; squeeze moves the live data of mostly-dead slices into the active slice, commits, then deletes the old slice file.

## 5. Write path and squeeze

1. **Hot path:** writes land in a per-file buffer, then get flushed as chunks compressed with zstd level 1 (or stored raw if a sample barely compresses). *(M3, as built: no buffer and no compression yet. Every write call becomes new extents plus one metadata transaction; the buffer comes with the codec work, DECISIONS.md → D4.)* Commits are scheduled, not triggered by `fsync` (see Durability below). A commit is data → `F_FULLFSYNC` → header → `F_FULLFSYNC`.
2. **Squeeze** runs when idle (no requests but `statfs` for N seconds) or via `chonkfs squeeze` (**as built in M4**):
   - Pick cold data: files whose `ctime` is older than T (5 min in the background, 0 for `chonkfs squeeze`), plus packs with at most half their bytes live (repack; a pack that would grow by moving is left alone). On AC power only is not implemented.
   - Pack small files by class, cut large files on the 1 MiB grid, deduplicate, turn zero units into holes, compress at the image's level. Per-type dictionaries are not built (D5).
   - **One coordinator plans in inode order and applies in submission order; N workers compress and verify.** Each pack is encoded, decoded and compared before it is applied, then applied in one short section: epoch read lock, the files' stripe locks in ascending order, one transaction that re-checks every row it replaces and skips the unit if the user changed it meanwhile (the user's change always wins), then writes the pack and its parity and swaps the rows. Compression runs outside every lock. The output doesn't depend on the thread count.
   - **A pack never takes more blocks than its unit gives back** (the growth rule, 0.4.0; parity aside). A unit is read whole, so its pack holds its holes as zeros and its kind-2 rows as decoded bytes; it gives back its kind-1 rows and, for a chunk it takes to no references, that chunk's share of its pack. Only blocks in use when the pass began count, so a pack written earlier in the pass pays for nothing, and the units of a pass write at most what the image held then. Decided inside the transaction, on the worker's bytes, before anything is written. A unit left alone stays as it is: it costs one read and one compression per open, and no write or commit. The cost on honest images: bytes appended after a cell whose chunk another file shares stay raw until that file lets go of it, and a sparse cell that can't shrink stays raw, without parity. DECISIONS.md → "M5 M2".
   - **Squeeze never touches an inode row**, so no visible attribute, size or time changes (I-COHERENT), and the old extents are freed only after the transaction that replaced them commits (I-DEFER).
   - **Rollback interplay (D6):** a pass is one commit at its end and only if something changed; a pass that finds nothing makes no commit. The background service takes one ring slot per productive pass and never drops history, so the space squeeze freed is reusable only after 8 more commits and the file shrinks as those happen. A pass is also interrupted (nothing committed; the next commit or pass captures its applies) by any request but `statfs`.
   - Compact and truncate the tail: `chonkfs squeeze --compact` (offline). It drops every rollback root but the newest, relocates data and metadata downwards in up to 16 passes of up to 3 commits each, and truncates the file. About 1 MB of slack remains from redb's rewrite when the volume closes, and after `rm -rf` + compact the deleted tree's metadata stays (redb keeps its freed pages inside its own file). **Follow-ups (2026-10-14):** redb's own compaction now runs first, before the passes; after deleting a 3,000-file tree one compact reaches a fresh image's size (SimDisk, `crates/chonkfs-core/tests/compact.rs`), and a second compact moves the file by ≤ 64 KiB (I-COMPACT-FIX).
   - **Background service** (`chonkfs mount`; off with `--no-squeeze`; the library default is off): a pass starts after 30 s without a request other than `statfs` (FSKit polls only `statfs` on an idle mount, measured: a pass committed 30.2 s after mounting; every other request of the 60 s test came at mount time), on files cold for 5 minutes, handles at most 64 MiB of input, and stops at the next unit boundary once a request arrives. A pass that finds nothing waits `max(idle, cold age)` before the next. A pass that fails with anything but "interrupted" or "busy" is logged once and the service ends for that mount; it never retries in a loop. Open risk: a no-op pass still scans every inode and extent-map row (O(inodes + rows)) once per 5 minutes on an idle mount; measured only on 40,000-file trees.
3. Hard links and rename are metadata-only. `mmap` gets no special handling: reads go through the page cache and writes come back to us as ordinary writes. **Verified (M3):** `mmap` read, write and `msync` work under FSKit, and `fsx` ran 4 × 10,000 operations with mmap reads and writes on, matching its model (DECISIONS.md → Milestone 3 — POSIX findings).

### Durability (as built in M3)

macOS's FSKit backend never passes `fsync`, `F_FULLFSYNC`, `F_BARRIERFSYNC` or `sync(1)` to a FUSE file system (spike r3, P9), so chonkfs can't commit "when the app asks". It commits on a schedule instead (DECISIONS.md → D17):

- **Default:** a commit begins about 1 s (`settle`) after the last change, at least every 5 s (`interval`) while changes keep coming, and at eject, SIGTERM and unmount. A clean volume never commits.
- **`chonkfs mount --sync`:** every change is committed before its call returns (group commit, so concurrent writers share one). Durable when the syscall returns; a commit is two `F_FULLFSYNC`s (about 10 ms measured), so this is slow (DECISIONS.md → Milestone 3 — benchmark).
- **After a crash or power loss** the volume equals its state at one commit: everything before it, nothing after, in order (a commit holds whole operations; an interrupted write larger than 1 MiB can be partly present). Saving through write-temp-then-rename gives the old or the new file, never a torn one, even without `fsync`. Up to 8 older roots stay readable (`chonkfs check --rollback`).
- **What an app's `fsync` does:** it succeeds and nothing more. The data already reached chonkfs when `write(2)` returned; durability follows the schedule above.

> **User text** (README; `chonkfs mount --help` carries a shortened form): chonkfs commits about 1 s after activity stops, at least every 5 s while busy, and on eject. A crash or power loss rolls the volume back to its last commit: consistent and in order, but later changes are lost. `fsync`/`F_FULLFSYNC` succeed without forcing a commit, because macOS's FSKit backend doesn't pass them to FUSE file systems. Use `chonkfs eject` (or mount with `--sync`, slower) when data must be on disk now.

Adapters whose OS delivers `fsync` (a Linux FUSE adapter, NFS, WinFsp) get the barrier through `Filesystem::fsync`, which the core implements as a real commit.

## 5a. Dev-machine performance
- **Bottleneck = per-call overhead** (`stat`/`open`/lookup crossing into our process), not decompression. The main lever was meant to be **kernel caching** with long attribute, name and data lifetimes. **Measured (M3):** under macFUSE's FSKit backend that lever doesn't exist: FSKit ignores the attribute and entry timeouts, re-fetches attributes only after its own mutations, and sends one `ACCESS` round trip per `stat` whether or not the file system implements it (about 145 µs per `stat` against 1.4 µs on APFS, spike r3 P16/P19). `DataCacheHandler` belongs to the shelved own-FSKit route. What chonkfs can still do is avoid adding round trips (fewer requests per create, readdirplus-style batching, cheaper metadata transactions): see STATE.md follow-ups.
- **Compression by activity:** per-inode rewrite counter and last-write time.
  - Hot = LZ4 or raw, never squeezed.
  - Warm = zstd-1.
  - Cold (unchanged for longer than T) = squeezed at the preset level.
- **Short write buffer:** files created and deleted within a few seconds never reach the image.
- **Two pack layouts:** hot and warm data go in small packs (64–256 KiB) grouped by folder and compressed with per-type dictionaries, for read locality. Squeeze rewrites cold data into large packs grouped by type and similarity, for ratio.
- **`.chonkrules`** (gitignore syntax, or an xattr `chonkfs.policy`): `fast` = always hot codec; `passthrough` = contents live in a host-disk directory next to the image's state and are not compressed. Default rules mark `target/`, `build/`, `DerivedData/` and `*.o` as `fast`.
- **Host decompressed cache:** default 10 GB LRU in `~/Library/Caches/chonkfs/<image-uuid>/`, keyed and checked by chunk BLAKE3; the RAM LRU sits in front of it. **Must be disabled or encrypted when encryption ships.**
- **Parallelism:** multi-threaded request handling; compression runs on background threads; writes return once buffered. `fsync` is a barrier in the core (`F_FULLFSYNC` commit) for adapters that deliver it; under macFUSE's FSKit backend it never arrives, see Durability in §5.

## 6. Compression pipeline

**Detection order:** magic bytes (`infer`, with `file-format` as fallback) → a compressibility sample (zstd-1 on 64 KiB; less than about 3% saved means already compressed) → extension as a grouping hint. Hard rule: **never store larger than the input**.

| Class | balanced | max |
|---|---|---|
| text, source, JSON, logs, SVG | zstd-19 | the smaller of zstd-19 and xz-9 |
| executables, libraries (Mach-O, ELF, PE) | zstd-19 | the smaller of zstd-19 and xz-9 with the ARM64 filter (ARM64 executables) |
| already compressed (mp4, mp3, zip, gz, 7z, heic, webp, jpg*, png*) | stored as-is | stored as-is |
| databases, VM disks, unknown binary | 1 MiB grid chunks, deduplicated, zstd-19 | 1 MiB grid chunks, deduplicated, the smaller of zstd-19 and xz-9 |

**As built (M4):** `none` stores raw; `balanced` uses the best-scored codec for the class; `max` tries every candidate and keeps the smallest. A result not smaller than its input is stored raw (codec 0). Every compressed frame is decoded and compared before it is applied. Pack codecs on disk: 0 raw, 1 zstd, 2 xz (a single stream; the dictionary is capped at 1 MiB so a decoder needs about 1.1 MiB, measured, against a 4 MiB limit). Not built: per-type dictionaries (D5), zstd-22 with long-distance matching, the x86 filter, the hot/warm tiers below. Detection: magic bytes (`infer`), a compressibility probe on the first 64 KiB (less than 3% saved means already compressed), a text check; the extension is not used. The block-transform stage (`Transform` trait and registry, identity today) sits between codec and store for encryption later.

\* The JPEG and zip/PNG repack codecs come later: JPEG XL lossless-JPEG transcoding (Lepton is archived), and preflate-style exact rebuild of deflate data. Each gets a new codec id behind an `incompat` feature bit.

Crates (verified in a scratch build, 2026-10-14; details and licences: DECISIONS.md → Milestone 4):
- `zstd` 0.14.2 (bundles libzstd 1.5.7, BSD-3-Clause).
- `liblzma` 0.4.8 with the `static` feature (bundles xz 5.8.4; exposes the ARM64 filter; MIT OR Apache-2.0). Without `static` its build script links a pkg-config liblzma when it finds one (Homebrew's, here).
- `infer` 0.22.0 (`alloc` only, no `std` feature, no dependencies), `blake3` (in use since M2). `file-format`, `fastcdc` and `lzma-rust2` are not used. `reed-solomon-simd` 3.1.0 (pinned exactly, MIT AND BSD-3-Clause) is the recovery scheme's erasure code since 0.4.0 (below, §7; FORMAT.md → Feature `recovery`).

## 7. Corruption safety (paranoid by default)
- **Crash:** append-only writes plus ordered `F_FULLFSYNC` commits and an A/B header pair → opening always finds the last complete version.
- **Bit rot:** BLAKE3 on every extent; metadata stored twice; **5% Reed-Solomon recovery data per pack by default** (`--recovery N%`, 0 disables). **Built (0.4.0, M5 M2): the data is written** by `squeeze` and `--compact` and verified by `chonkfs check` (every row decodes, binds to its pack, its hashes match its blocks and its parity is what the pack makes). **Not built: repair.** `chonkfs scrub`, which will verify everything and repair from the mirror copy or the recovery data, is M5 M3; until then nothing reads the parity to fix a pack, and a damaged pack is reported by `check` as before.
- **Bugs:** verify before freeing anything; keep 8 old roots (`chonkfs mount --rollback N`); fuzzing of the format; a test harness that cuts power at every write; a written format spec.
- **Misuse:** `flock` plus a "mounted" flag; reserved space (about 1% or 64 MiB) so deletes and commits work on a full disk; warn if the image sits inside a folder synced by iCloud, Dropbox or Google Drive.
- **Untrusted images (M3 review; hardened in M5 M1, DECISIONS.md → "M5 M1"):** decoders refuse values outside the format's limits (inode numbers, sizes, mapping lengths and spacing), so per-read work stays bounded by the request; a quarantined image's contents inherit its `com.apple.quarantine`, which FSKit passes to Gatekeeper (DECISIONS.md → Milestone 3 — review fix round 1). What is bounded, and how:
  - **Every scan of rows an image supplies is checked.** One adapter (`chonkfs-core`'s `checked.rs`) sits in front of all 17 redb iterations in 14 functions: each key must lie inside the requested range and be strictly above the previous one, and a row is refused (`Corrupt`, so `EIO` at the mount) before the caller uses it; the scan ends at the first violation. Where the format fixes a count the scan also has a cap: a directory yields at most its `size` entries (`readdir`); mappings start inside `[0, size)` at least 4096 apart (kind 2: 262,144), which caps truncate, the orphan purge and squeeze's per-file scan, and a mapping at or past `size` is corruption; extent-map rows of a missing or non-file inode, and xattr rows of a missing inode, are corruption. Truncate and the purge remove rows through a checked drain (`extract_from_if`), so a refused scan aborts its transaction. `chonkfs check` reports the same violations as problems. A consequence: an image with such damage among its orphans fails the purge, so it no longer opens writable (read-only still opens, and `check` lists the problem).
  - **Fuzzed.** Eight libFuzzer targets on the pinned stable 1.92.0 (header, records, rows, pack, recovery, meta_block, volume, image; `fuzz/README.md`) cover every parser of untrusted input, including whole redb files sealed into a valid image (with the `recovery` bit when asked) and opened, walked, truncated, squeezed and checked. 30 minutes each on 5 workers for the first seven (2026-10-29); six found nothing, `volume` found only faults inside redb. `recovery` (0.4.0) feeds Reed-Solomon reconstruction blocks, parity and hashes from the input and aborts if it returns bytes that are not the pack or loses a pack with at most m damaged blocks; `rows` also covers the recovery row. Campaign results for 0.4.0: DECISIONS.md → "M5 M2".
  - **redb itself is not bounded by chonkfs.** redb 4.3.0 trusts the bytes of its own file: on crafted pages it panics (59 distinct sites found), and a second panic in one of its `Drop`s while unwinding aborts the process, which would kill a serving mount (the stuck-mount case, §8). No hang and no unbounded allocation was found, but that is a campaign result, not a bound: nothing in chonkfs limits redb's descent, so a redb-level hang on a page the campaign never produced is not ruled out.
  - **Child-process preflight.** Because the redb faults cannot be fixed or contained in-process, `mount`, `squeeze` and `import` first run `chonkfs __preflight IMAGE` (hidden; the same binary) in a short-lived child, and `chonkfs check` runs it as its first of two children. The child opens the image read-only, runs redb's integrity check (Merkle page checksums), a bounded walk of the file system and a bounded scan (at most 512 rows, decoded, errors counted) of `fs.recovery`, a table the delete path reads inside write transactions and the walk never enters; for commands that write it also rehearses a writable open (orphan purge), one write, a commit and a close over an in-memory copy-on-write overlay (`OverlayBacking`), which never touches the file. A panic, an abort (SIGABRT) or a deadline overrun (60 s; `CHONKFS_PREFLIGHT_TIMEOUT`, 1-3600 s) there refuses the image ("image damaged or crafted"), and the parent abandons a stuck child without a blocking wait (CLAUDE.md T3). A failed (not crashed) integrity check refuses the commands that write and lets `mount --readonly` go ahead with a warning, so data can still be copied out. `check` runs its real body in a second child with no deadline, so a crash in fsck's own table scans is reported as a problem and exit 1, never as a Rust panic. Cost, measured 2026-10-29 on a machine under other load: 0.09 s on a 938 MiB unsqueezed image of 46,891 files (19.3 MB of metadata) and 0.11 s on the same image squeezed to 115 MiB, 27-34 MiB RSS; the rehearsal adds about 2 MiB and no measurable time.
  - **What the preflight does not cover.** It is empirical, not a proof. redb's page checksums are unkeyed, so a crafted file can carry recomputed checksums and pass the integrity check; the walk and the rehearsal touch a bounded part of the tree, so a page that only a later operation reads or writes can still reach a redb panic in service. A panic in service ends as `EIO` or a failed volume, as before; the one case the preflight exists for, an abort in a write path, is covered only when the rehearsal reaches the same pages. The quarantine warning therefore stands. All 62 parked redb repros are refused by the real binary (replayed on 2026-10-29: 41 at redb's panic and 21 at the integrity check in a debug build; 31 and 31 in a release build); the 0.4.0 `volume` campaign parked three more redb sites (65 files, all refused in debug and release builds, DECISIONS.md → "M5 M2"). The upstream report is a local draft; nothing was posted.
- Open/close: `chonkfs check --deep` exists; a normal mount only checks the header and the root checksum.

## 8. UX
- CLI: `chonkfs create | mount | eject | info | squeeze | scrub | check | set`. **Built (M3, M4, M5 M2):** `create`, `check`, `mount`, `eject`, `squeeze`, `upgrade`, `status`, `import`; not built: `scrub`, `info`, `set`. Output: results on stdout, steps and progress on stderr; live bars on a terminal (`squeeze`, `--compact`, `check`; core publishes into a polled `chonkfs_core::Progress`, never calling out), a line every 5 s otherwise; global `-q` (errors only) and `-v`/`-vv`/`-vvv`. `chonkfs status [TARGET]` reads `<id>.status`, which each serving daemon rewrites every 2 s next to its registry entry (`Volume::background_squeeze`, `Volume::image_position`); no control channel, and it never touches a mount point. `chonkfs mount IMAGE [MOUNTPOINT]` (default `/Volumes/<image name>`; any existing directory works) runs in the background and prints `mounted …` once the mount is live; `--foreground` serves in the calling process (Ctrl-C or SIGTERM unmounts), `--readonly`, `--sync` (see Durability, §5), `--log-file`. `chonkfs eject TARGET` (mount point or image) unmounts and waits until the image is closed; exit 1 = files still open, `--force` unmounts anyway; exit 2 = could not eject. Mounts are tracked in `~/Library/Application Support/chonkfs/mounts/`, daemon logs in `~/Library/Logs/chonkfs/`. `chonkfs squeeze IMAGE [--threads N] [--compact]` compresses, packs and deduplicates an unmounted image now; `--compact` also shrinks the file at once and keeps only the newest rollback root (it says so). `chonkfs upgrade IMAGE [--dry-run]` sets the feature bits an image lacks (`packed` on an image made by 0.1.0, `compressed-meta` on one made by 0.1.0 or 0.2.0, `recovery` on one made before 0.4.0; the only way an existing image gains a feature) and names, per bit, the oldest chonkfs that can still open it afterwards (0.2.0, 0.3.0; for `recovery` any older build opens it read-only only); an image whose `recovery_percent` is 0 is left without `recovery`, and it says why; there is no downgrade. `chonkfs create` sets `recovery` too unless `--recovery 0`; the next `squeeze` adds rows and parity to packs that lack them and prints a `protecting` phase and a recovery line. `chonkfs mount` squeezes in the background unless `--no-squeeze` (§5). `chonkfs check` also prints the features, the packed totals, the bytes saved by sharing, the stored metadata bytes, (with `compressed-meta`) how many metadata blocks are compressed and the ratio, and (with `recovery`) how many packs are protected, the parity bytes with their share of the stored pack bytes and the bytes of rows. Levels: `none | balanced | max`. Create defaults: `--level balanced --recovery 5%`, case-insensitive, growing with no cap.
- **chonkfs.app:** host app that owns the `.chonk` file type; on double-click it starts the chonkfs daemon (libfuse, `-o backend=fskit`) and opens Finder. A menu bar item lists mounted images with their compression ratio, squeeze progress and an eject button. First run checks that macFUSE is installed and its FSKit extension is enabled. Note: enable it via **By Category → File System Extensions**; the By App toggle doesn't stick on macOS 27.0.1.
- Finder shows the **real host free space**.
- **Stuck mount.** If the chonkfs daemon dies without unmounting (`kill -9`, a crash), macOS keeps listing the mount and programs that touch it (`mount`, `df`, Finder, `ls` of the mount point) can hang in an uninterruptible state; the image itself is fine and consistent as of its last commit (`chonkfs check`). chonkfs never kills a serving daemon and `chonkfs eject` refuses to touch a mount whose daemon is gone (it says so and removes the registry entry). Don't run `diskutil` on the mount path (it can target the system volume). Clearing the stuck mount has needed the user (DECISIONS.md → Milestone 3, P18); in the one observed case, terminating macFUSE's FSKit module process dropped it from the mount table.

## 9. Risks and spikes (do these first, in order)

| # | Risk | Spike | Kill / fallback |
|---|---|---|---|
| R1 | ~~FSKit mount of a file~~ **Done:** own FSKit needs a paid account; macFUSE FSKit backend works without kext or reboot | — | — |
| R2 | macFUSE-FSKit too slow for millions of small files | Benchmark the real core through the libfuse adapter (`bench/bench.sh`) against APFS | Tune caching; NFS add-on; own FSKit with a paid account |
| | **M3 status: measured, open.** On a 36k-file React/Vite tree chonkfs is 11–95× slower than APFS on metadata-heavy steps (`find` 47×, `du` 95×, copy-in 33×, `rm -rf` 30×) and 2.3–3.9× on `tsc`/`vite build`. FSKit's per-`stat` floor explains only a part (≈ 6 s of `find`'s 13.7 s); where the rest goes is unprofiled. A self-build runs inside a volume, but chonkfs is not yet at the "tools never notice" bar. Fallbacks unchanged; profiling and fewer round trips come first (STATE.md). | | |
| R3 | ~~redb inside our single file doesn't fit our commit ordering or metadata mirroring~~ **Done (M2):** fits; power-cut test passes | — | — |
| R4 | Squeeze CPU and disk I/O hurts foreground work | Measure on a 50 GB dev tree | Throttle, run only on AC power / when idle, nice levels |
| R5 | POSIX corners (rename over open files, hard links, xattrs, locks, mmap) break git or IDE tooling | Run the `pjdfstest` and `fsx` test suites plus the git test suite inside a mounted volume | Fix it or document the limits |
| | **M3 status: closed with documented limits.** Own conformance suite (21 tests), `fsx` (4 seeds × 10,000 ops, mmap on), and a `git clone` + `git fsck` + `cargo build` + `cargo test -p chonkfs-format` of this repository inside a volume pass; `pjdfstest` was not run (needs root, unsupported on macOS). Limits: `RENAME_SWAP`/`exchangedata` act as a plain rename, `fsync` is a no-op, locks are kernel-local, mode bits are advisory, xattr values above 64 KiB are refused, `ctime` after `setxattr` is stale in the live view (DECISIONS.md → Milestone 3). | | |

## 10. Milestones
1. ~~Spikes R1 + R2: decide the mount layer~~ **Done:** macFUSE FSKit backend (see DECISIONS.md).
2. ~~**Core store:** container, headers, redb backend, allocator, commit, crash-test harness, `create`/`check`. No compression yet.~~ **Done.**
3. ~~**VFS + libfuse adapter:** full read/write, passes basic POSIX tests; then benchmark (R2).~~ **Done** (merged): `chonkfs-vfs`, `chonkfs-core`, `chonkfs-mount-fuse`, `chonkfs mount`/`eject`, fsck; benchmark recorded, R2 stays open (§9).
4. ~~**Codec pipeline:** detection, packs, dedup, zstd/LZMA, squeeze, compaction.~~ **Done** (merged): `chonkfs-codec`, packed images (`packed` feature, FORMAT.md), squeeze (offline, background, repack, relocation, `--compact`), `chonkfs upgrade`; benchmark: DECISIONS.md → Milestone 4 — benchmark. Deferred within M4: dictionaries (D5), FastCDC (D3), write-time dedup (D4), hot/warm tiers, `.chonkrules`, the host-disk cache.
4b. **Sync-friendly split images:** ~512 MB slices, active vs sealed slices, per-slice throttled/scheduled squeeze, sync-safe handoff (DECISIONS.md → Sync-friendly mode).
5. **Safety:** fuzzing and the child-process preflight (M5 M1, merged); Reed-Solomon recovery data written and checked (M5 M2, format 0.4.0, on branch `orch/m5-safety`, not merged); scrub with repair, rollback (M5 M3, next).
6. **App:** double-click, menu bar, `info` stats, first-run extension setup.
7. Later: encryption → snapshots → JPEG/zip repack codecs → Linux FUSE → Windows WinFsp.

## 11. Open questions
- Resolved: macOS 27+, MIT OR Apache-2.0, free Personal Team signing tried first (see DECISIONS.md).
- Resolved: a free Personal Team **cannot** sign FSKit extensions ("Personal development teams … do not support the FSKit Module capability").
- Thresholds (small-file cutoff, pack sizes, cold-data age T, idle delay, cache size) are placeholders until benchmarked.

## 12. Future: encryption (not v1; considerations only)
- **Placement:** block-transform stage after compression (compress → encrypt → checksum + recovery data). Each feature below gets its own `incompat` bit.
- **Cipher:** authenticated encryption per extent: XChaCha20-Poly1305 or AES-256-GCM-SIV (hardware AES on Apple Silicon); random nonces. Append-only storage means a block is never rewritten under the same nonce. Audited crates only (RustCrypto, `argon2`, `zeroize`); keys kept out of swap (mlocked) and wiped after use.
- **What stays plaintext:** only magic, version, feature bits and key slots. Names, sizes and folder structure are encrypted.
- **Key without a password:** BLAKE3 checksums and Reed-Solomon recovery data cover the *ciphertext*, so `chonkfs scrub` verifies and repairs without the key.
- **Key slots (LUKS-style):** one random master key, wrapped once per slot: passphrase (Argon2id), key file, macOS Keychain / Touch ID, recovery key, YubiKey. Adding/removing a slot or changing a password is instant; rotating the master key = gradual rewrite by squeeze. Consider the audited **age** format (`rage`) for slots, which already has passphrase, X25519, YubiKey and Secure Enclave plugins.
- **Convert in place:** `chonkfs encrypt` / `chonkfs decrypt` flip the bit; new writes follow it immediately and squeeze rewrites old extents. **Caveat (must be documented):** previously written plaintext can survive in freed space, SSD wear-levelling, Time Machine, APFS snapshots and cloud copies. Encrypting later protects future copies only; encrypt at creation for sensitive data.
- **Vaults:** a folder subtree with its own master key and key slots, its own metadata tree, and extents tagged by key id. It shows as locked or hidden until unlocked. No deduplication across vaults (would reveal what's inside).
- **Read-only vs read-write keys (optional, more work):** writers also sign commits (Ed25519); reader slots get only the decryption key.
- **Not supported: hidden volumes / plausible deniability.** A growing file, compaction, deduplication and free-space tracking would overwrite or reveal hidden data; VeraCrypt depends on a fixed-size container filled with random data.
- **Other interactions:** the host-disk cache of decompressed data must be encrypted or turned off; extent sizes reveal rough file sizes (optional padding); deduplication only within one key domain.

## 13. Future: ransomware resilience (with snapshots)
- Snapshots alone don't protect: they're inside the image, which an attacker running as the user can encrypt or delete on the host, or purge through the CLI.
- **Retention lock:** snapshots can't be deleted before N days; early deletion needs password/Touch ID.
- **Detection:** per-write compressibility is already measured. A burst of compressible→random rewrites plus mass renames → instant snapshot, read-only freeze, alert. Tunable sensitivity and per-folder exclusions.
- **Immutable sealed slices:** user-immutable flag on sealed slices; any modification is reported as tampering (naive tools only).
- **Off-device versioned/immutable copies** (Syncthing versioning, cloud version history, S3/R2 object lock) are the only defence against root-level compromise; sealed slices never change, so they're ideal for this.

## Sources
- FSKit overview: https://developer.apple.com/documentation/fskit
- FSPathURLResource: https://developer.apple.com/documentation/fskit/fspathurlresource
- Passthrough sample: https://developer.apple.com/documentation/fskit/building-a-passthrough-file-system
- FSVolume (handlers): https://developer.apple.com/documentation/fskit/fsvolume
- KernelOffloadedIOHandler: https://developer.apple.com/documentation/fskit/fsvolume/kerneloffloadediohandler
- SeekRegionHandler: https://developer.apple.com/documentation/fskit/fsvolume/seekregionhandler
- fsmodule entitlement: https://developer.apple.com/documentation/bundleresources/entitlements/com.apple.developer.fskit.fsmodule
- Forum: no process attribution: https://developer.apple.com/forums/thread/766793
- Forum: macOS 26 mount flakiness: https://developer.apple.com/forums/thread/804432
- Forum: path-resource mounting notes: https://origin-devforums.apple.com/forums/profile/sgrabar/replies
- ExtendFS: https://github.com/kthchew/ExtendFS
- macFUSE FSKit backend: https://forums.macrumors.com/threads/macfuse-veracrypt.2485302/
- FUSE-T via FSKit: https://forum.rclone.org/t/macos-rclone-mount-with-fuse-t-via-fskit/53608
- redb StorageBackend: https://docs.rs/redb/latest/redb/trait.StorageBackend.html
- liblzma crate: https://docs.rs/crate/liblzma/latest
- lzma-rust2 filters: https://www.rustmax.net/api/lzma_rust2/filter/bcj
