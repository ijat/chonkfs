# chonkfs on-disk format

Spec for format **v1** (chonkfs 0.1.0, milestones 2–3: container, metadata store and the file system on top of it) plus the feature bits `packed` (chonkfs 0.2.0, milestone 4), `compressed-meta` (chonkfs 0.3.0, [below](#feature-compressed-meta-chonkfs-030)), `recovery` (chonkfs 0.4.0, [below](#feature-recovery-chonkfs-040)) and `encrypted` (chonkfs 0.6.0, [below](#feature-encrypted-chonkfs-060)). Nothing has been released, so v1 grew in place: the file-system tables below are part of v1, with no feature bit and no schema bump. Everything `packed` adds is in [Feature `packed`](#feature-packed-chonkfs-020); an image without the bit never has any of it. The code in `crates/chonkfs-format` is the reference; any change to either updates both in the same commit, adds a feature bit (DECISIONS.md → Versioning & upgrades) and a golden fixture under `tests/fixtures/images/<version>/`.

## Conventions
- All integers little-endian. Offsets and lengths in bytes.
- **Block size 4096.** Every extent starts on a block boundary and occupies whole blocks; bytes after its length are zero.
- **Checksums are BLAKE3-256.** Pointers carry the checksum of what they point to.
- **Ids are forever:** feature bits, header record tags, record kinds and (later) codec ids are assigned once and never reused.
- **Records may grow:** later versions may append fields to a header record or structural record payload; readers ignore trailing bytes they don't know. Anything an older reader must not ignore needs a feature bit.

## Single-file layout
```
0      Header slot A (4096)
4096   Header slot B (4096)
8192   extent area … up to data_end (block-aligned)
data_end  Tail header copy (4096)          file length = data_end + 4096 (may be longer after a crash)
```
Slice id 0 is the image file itself. Split images (DESIGN.md §4.4) will add a slice table behind an `incompat` bit.

## Header (4096 bytes)
| Offset | Size | Field |
|---|---|---|
| 0 | 8 | magic `89 43 48 4F 4E 4B 0D 0A` (`\x89CHONK\r\n`) |
| 8 | 1 | slot: 0 = A, 1 = B, 2 = tail copy |
| 9 | 1 | state: 0 = closed cleanly, 1 = open (in use, or the writer crashed) |
| 10 | 6 | reserved, zero |
| 16 | 8 | `compat` feature bits |
| 24 | 8 | `ro_compat` feature bits |
| 32 | 8 | `incompat` feature bits |
| 40 | 16 | image UUID |
| 56 | 8 | sequence number (commit counter, strictly increasing, starts at 1) |
| 64 | 8 × 208 | root ring, newest first; unused entries all zero |
| 1728 | 2336 | record area |
| 4064 | 32 | BLAKE3 of bytes 0..4064 |

**Root** (208 bytes): `seq u64` (commit that wrote it; 0 = empty entry), `data_end u64`, `alloc MirrorRef` (allocator state), `meta MirrorRef` (metadata page table; all zero = none). Ring entries have strictly decreasing `seq`, no gaps, and `ring[0].seq ≤ sequence` (header-only commits advance the sequence without a new root).

**MirrorRef** (96 bytes): two `ExtentRef`s holding identical bytes.
**ExtentRef** (48 bytes): `slice_id u32`, `len u32` (exact stored length), `offset u64`, `checksum [32]` (BLAKE3 of the `len` bytes).

**Record area:** a sequence of `tag u16, len u16, payload[len]`, terminated by tag 0 with len 0. Unknown tags are skipped and preserved verbatim when the header is rewritten.

| Tag | Record | Payload |
|---|---|---|
| 1 | settings (required) | `level u8` (0 none, 1 balanced, 2 max), `case_sensitive u8` (0/1), `recovery_percent u8`, reserved u8, `max_size u64` (0 = no cap) |
| 2 | creator version | UTF-8, diagnostics only |
| 3 | last writer version | UTF-8, diagnostics only |
| 4 | encryption (feature `encrypted`) | `scheme u16` = 1, reserved u16, `crypt_id [32]` ([below](#feature-encrypted-chonkfs-060)) |
| 5 | key slot (feature `encrypted`), one record per slot | `id [8]`, `kind u16`, reserved u16, then what the kind defines |
| 6 | header check (feature `encrypted`) | HMAC-SHA-256, exactly 32 bytes |

### Feature bits
A reader refuses an image with unknown `incompat` bits, opens it read-only only with unknown `ro_compat` bits, and ignores unknown `compat` bits. Writers never set new bits on their own: opening or mounting an image never changes its feature bits (no silent upgrades); only `chonkfs create` (new images) and an explicit `chonkfs upgrade` set them.

| Set | Bit | Name | Meaning |
|---|---|---|---|
| `incompat` | 0 (`1 << 0`) | `packed` | The image may hold kind-2 extent mappings, the `fs.chunk` and `fs.pack` tables, `next_pack`, and compressed packs (see [Feature `packed`](#feature-packed-chonkfs-020)). An older build can't read that data, can't keep its reference counts, and must refuse the image. |
| `incompat` | 1 (`1 << 1`) | `compressed-meta` | Metadata blocks may be stored compressed or transformed, and the metadata page table is record kind 3 (see [Feature `compressed-meta`](#feature-compressed-meta-chonkfs-030)). An older build would hand the stored bytes to redb as pages, so it must refuse the image. |
| `incompat` | 2 (`1 << 2`) | `encrypted` | The image opens only with a key: header records 4 to 6 exist and structural records are record kind 4 (see [Feature `encrypted`](#feature-encrypted-chonkfs-060)). An older build would take sealed bytes for damage, so it must refuse the image. Requires `packed` and `compressed-meta`. Set only when an image is created. |
| `ro_compat` | 0 (`1 << 0`) | `recovery` | Packs may have an `fs.recovery` row and a parity extent (see [Feature `recovery`](#feature-recovery-chonkfs-040)). An older build can read everything else in the image, but would free and move packs without their rows, so it may open the image read-only only. Requires `packed`. |

`compat` has no bits yet. Bits are assigned once and never reused. chonkfs 0.2.0 sets `packed` on every image it creates; a 0.1.0 image has no bits.

## Structural records (inside extents)
Envelope (8 bytes): `kind u16`, `flags u16` (reserved, zero), `len u32` = payload length; then the payload; anything after it in the extent is padding.

| Kind | Record | Payload |
|---|---|---|
| 1 | allocator state | `count u64` + free ranges `(slice_id u32, offset u64, len u64)`, sorted, coalesced; `count u64` + pending frees `(freed_in u64, slice_id u32, offset u64, len u64)`, oldest first |
| 2 | metadata page table | `logical_len u64`, `block_size u32` (16384 in v1), `count u64` = ⌈logical_len / block_size⌉, then `count` × `MirrorRef` (all zero = hole, reads as zeros) |
| 3 | coded metadata page table (feature `compressed-meta`) | `logical_len u64`, `block_size u32` (16384), `count u64` = ⌈logical_len / block_size⌉, then `count` × (`codec u16`, `transform u16`, `MirrorRef`), 100 bytes each. An all-zero entry is a hole; a hole with a nonzero codec or transform is invalid. Limits and decoding: [Feature `compressed-meta`](#feature-compressed-meta-chonkfs-030) |
| 4 | sealed record (feature `encrypted`) | a box holding another record, its own envelope included; nothing may follow it ([below](#sealed-records)) |

## Metadata
The metadata store is a **redb 4.3.0** database file (redb's own format, pinned; a redb format change needs a feature bit and a migration). Its logical bytes are split into 16 KiB blocks, each stored as a mirrored extent of 1 to `block_size` bytes (any other length is invalid; a shorter block is padded with zeros) and listed in the page table; block `i` covers `[i·16384, (i+1)·16384)`. Both copies of a block have the same length. With feature `compressed-meta`, a block may be stored compressed instead ([below](#feature-compressed-meta-chonkfs-030)).

Tables (v1):
| Table | Key → value | Meaning |
|---|---|---|
| `chonkfs.schema` | `&str` → `u64` | `"version"` → schema version (1). Newer than supported → refuse. |
| `fs.*` | see [File system](#file-system) | The file system: inodes, directory entries, file data mappings, extended attributes. |

## File system
The file system is a set of redb tables in the metadata store (so it is mirrored, checksummed and committed like all metadata). Keys are `&[u8]` and sort bytewise, so **every integer inside a key is big-endian** (byte order = numeric order); values are little-endian like the rest of the format. Decoders ignore trailing bytes of a value (records may grow) and reject everything else that is malformed. `chonkfs-format` (`fs.rs`, `keys.rs`, `names.rs`) is the reference.

An image without the `fs.*` tables is a bare metadata image (the 0.1.0 `basic.chonk` fixture is one; `fs-basic.chonk` is the file-system fixture: nested directories, files from 0 bytes to 200 KiB, a sparse file, a symlink, a hard link, extended attributes, a FIFO, a mixed-case name and an NFC name); the file-system layer refuses to mount it ("created before the file system existed; recreate it").

### Tables
| Table | Key | Value |
|---|---|---|
| `fs.super` | `&str` | `u64`. Row `"next_ino"`: the next inode number to hand out; monotonic, numbers are never reused. |
| `fs.inode` | `ino` (8) | inode record |
| `fs.dirent` | `parent ino` (8) ‖ name key (1..) | directory entry record |
| `fs.extmap` | `ino` (8) ‖ `file offset` (8) | extent mapping |
| `fs.xattr` | `ino` (8) ‖ attribute name bytes (1..) | xattr value |
| `fs.symlink` | `ino` (8) | the target's bytes (no record around them) |
| `fs.orphan` | `ino` (8) | empty. Unlinked inodes waiting to be purged. |

Inode numbers: **1 is the root directory** (it has no directory entry; its `parent` is 1); `next_ino` starts at 2. All rows of one inode (or one directory) are adjacent and sorted by offset (or name key), which is what makes a directory listing or a file's extent scan one range read.

### Inode record (96 bytes)
| Offset | Size | Field |
|---|---|---|
| 0 | 1 | kind: 1 file, 2 directory, 3 symlink, 4 fifo, 5 socket, 6 character device, 7 block device; anything else is invalid |
| 1 | 1 | reserved, zero |
| 2 | 2 | `perm`: mode bits `0o7777` (setuid, setgid, sticky, rwx ×3); larger is invalid |
| 4 | 4 | `uid` |
| 8 | 4 | `gid` |
| 12 | 4 | `nlink` |
| 16 | 4 | `flags`: BSD file flags, opaque to the format |
| 20 | 4 | reserved, zero |
| 24 | 8 | `size`: file bytes; directory: number of entries; symlink: target length. At most 2^63 − 1 (`MAX_FILE_SIZE`, the largest `off_t`); larger is invalid |
| 32 | 8 | `rdev` (devices; else 0) |
| 40 | 8 | `parent` (directories; else 0). At most 2^63 (`MAX_INO`); larger is invalid |
| 48 | 12 each | `atime`, `mtime`, `ctime`, `btime` (birth), in that order: `secs i64` since the Unix epoch + `nanos u32` (< 1,000,000,000; larger is invalid) |

Readers ignore the reserved bytes.

### Directory entry record
`ino u64` (2 to 2^63 = `MAX_INO`; anything else is invalid, so an adapter can add a small constant to any inode number without overflow, as macOS FSKit's `n + 2` does), `kind u8` (the inode's kind, as above), `name_len u16`, `name` (UTF-8, the name exactly as the user wrote it). The name must pass the name rules below; a record whose name doesn't is invalid.

### Extent mapping (57 bytes)
`kind u8`, `codec u16`, `transform u16`, `logical_len u32` (1 to 65,536 = `MAX_MAPPING_LEN`), then one `ExtentRef` (48) whose `len` is at most 69,632 bytes (`MAX_MAPPED_EXTENT_LEN`: 64 KiB plus 4 KiB of room for a block transform's overhead). A mapping outside these limits is invalid. It says that file bytes `[offset, offset + logical_len)` (the offset is in the key) are stored in that extent, compressed with `codec`, then transformed by `transform`. An unknown mapping **kind** is an error (the reader can't tell how to find the bytes).

**Limits that bound a read.** Within one file, consecutive mappings start at least 4096 bytes apart (`MIN_MAPPING_SPACING`). Together with the length limits this bounds what a reader has to load and hash per requested byte, whatever an image claims (a crafted image must not make a 4 KiB read touch gigabytes). These three limits are the whole contract: a read of `L` bytes meets at most `1 + ⌈(L − 1) / 4096⌉` mappings and loads each one's extent (≤ 69,632 bytes) once, so at most about `17 × L` stored bytes (≈ 17.9 MB for a 1 MiB read). The reference reader refuses (as damaged, `EIO`) a read that meets more mappings than the spacing allows, before loading anything more, and reads every image within the limits (so `chonkfs check` and the reader agree). Writers stay within all three limits; a larger chunk or a denser layout needs an `incompat` feature bit. Kind 2 (pack references, feature `packed`) has its own bounded limits, below.

| Mapping kind | Meaning |
|---|---|
| 1 | direct: one checksummed extent holds the bytes |
| 2 | chunk: bytes inside a chunk of a pack (feature `packed`; [below](#feature-packed-chonkfs-020)) |

| Codec id | Meaning |
|---|---|
| 0 | raw: the extent holds the bytes as they are (`logical_len ≤ extent.len`; bytes past `logical_len` are ignored) |
| 1 | zstd: one or more zstd frames, no dictionary. In packs (feature `packed`) and in metadata blocks (feature `compressed-meta`, [below](#feature-compressed-meta-chonkfs-030)); 0.3.0 writes it for metadata blocks |
| 2 | xz: one xz stream. In packs (feature `packed`) and in metadata blocks (feature `compressed-meta`); no chonkfs version writes it for metadata blocks yet |

| Transform id | Meaning |
|---|---|
| 0 | none |
| 1 | sealed (feature `encrypted`): the stored bytes are a box as in [Sealed pieces](#sealed-pieces) |

An image with `encrypted` stores every pack, kind-1 mapping and metadata block with transform 1, under the file-data key (packs, mappings) or the metadata-block key; an image without it uses transform 0 everywhere. The other one is corruption, for a reader and for `check`, never a newer format.

Kind-1 (direct) mappings are raw-only: codec 0. Codec and transform ids are assigned once and never reused. Unknown ids decode fine; a reader rejects them only when it has to read the data ("needs a newer chonkfs"). File bytes not covered by any mapping read as zeros (holes). The reader accepts any sorted, non-overlapping mappings within the limits above; the version-1 writer makes one mapping per 64 KiB block, block-aligned, which is writer policy, not format.

### Xattr value
`kind u8` then the payload. Kind 1 = inline: the payload (possibly empty) is the attribute's value, running to the end of the row. Any other kind is an error. Names are the attribute's bytes as the OS gave them; the writer caps values at 64 KiB.

### Names
A valid file name is 1 to 255 **bytes** of UTF-8, with no `/` and no NUL byte, and is not `.` or `..`. A name that isn't valid UTF-8 is rejected, as APFS does.

The directory key under which an entry is stored is the **name key** (algorithm 1):

| Image setting | Name key |
|---|---|
| case-sensitive | `NFD(name)` |
| case-insensitive (the default) | `NFD(casefold(NFD(name)))` |

where NFD is Unicode canonical decomposition, `casefold` is Unicode *full* case folding (`ß` → `ss`), and the key is the UTF-8 of the result. This is Unicode's canonical caseless match (D145) for case-insensitive images. Both modes are insensitive to Unicode normalization (`é` as U+00E9 and as `e` + U+0301 are one file), and the original spelling is kept in the entry record and returned unchanged. The setting is the header's `case_sensitive` and can't change after creation.

The algorithm is defined by two crates, pinned exactly: `unicode-normalization 0.1.24` (Unicode 16.0.0) and `unicase 2.9.0` (its case-folding tables were generated on 2026-01-06; the Unicode version isn't stated by the crate, so it's unknown here). A different Unicode table can give another key for a name already stored, so **bumping either crate needs a feature bit and a key migration**. Only names containing code points assigned in a newer Unicode version are affected.

### Consistency rules
A valid image satisfies these (`chonkfs check` verifies them):
- **Namespace.**
  - Every directory entry's inode exists and has the entry's kind.
  - Non-directories have `nlink` = the number of entries naming them, and `parent` 0.
  - Each non-root directory is named by exactly one entry, its `parent` is that entry's directory, and its `nlink` = 2 + its child directories. The root has `parent` 1 and no entry; its `nlink` is computed the same way. A directory with `nlink` 0 (removed while still open) has no entry and no children.
  - Every inode is reachable from the root or listed in `fs.orphan`, and `fs.orphan` lists exactly the inodes with `nlink` 0.
  - Each entry's key equals `dirent_key(parent, name_key(original name))`.
  - Symlinks, and only symlinks, have an `fs.symlink` row, and its length equals `size`.
  - `next_ino` is greater than every inode number.
  - A directory's `size` is its number of entries.
  - Every `fs.xattr` row belongs to an existing inode, has a name of 1 to 255 bytes and a decodable value.
- **Data.** Mappings exist only for regular files; per file they are sorted by offset, don't overlap, and start at least 4096 bytes apart; they lie inside `[0, size)`; `logical_len` and `extent.len` are within the mapping limits; codec and transform ids are known (to the reader that wants the data); a raw mapping has `logical_len ≤ extent.len`; every extent is in slice 0, block-aligned, inside the extent area (`offset + len ≤ data_end`) and passes its checksum. The reader accepts any sorted, non-overlapping layout, not just the writer's block-aligned one.
- **Space.** Every extent referenced by a mapping is referenced once, lies in allocated space, and overlaps no other live extent and no free or pending range; allocated space is exactly the live extents plus pending frees.

## Feature `packed` (chonkfs 0.2.0)
Incompat bit 0. Only images with the bit may contain anything in this section; a reader without the bit treats a kind-2 mapping, `fs.chunk`, `fs.pack` or `next_pack` as corruption. Data flows **kind-2 mapping → chunk → pack → extent**: a mapping names a chunk by the BLAKE3 of the chunk's bytes, the chunk row says where inside which pack those bytes sit (and how many mappings name it), the pack row points at one extent that holds one compressed frame. Moving or repacking data therefore rewrites only pack or chunk rows, never the mappings that reference them, and identical chunks are stored once.

### Tables and rows
| Table / row | Key | Value |
|---|---|---|
| `fs.extmap` kind 2 | `ino` (8) ‖ `file offset` (8), as for kind 1 | chunk mapping (41 bytes) |
| `fs.chunk` | BLAKE3-256 of the chunk's bytes (32) | chunk record (24 bytes) |
| `fs.pack` | pack id (8, big-endian) | pack record (60 bytes) |
| `fs.super` row `"next_pack"` | | `u64`: the next pack id to hand out. Starts at 1; monotonic; ids are never reused |

**Chunk mapping (41 bytes):** `kind u8 = 2`, `chunk [32]`, `skip u32`, `logical_len u32`. File bytes `[offset, offset + logical_len)` are the `logical_len` bytes at `skip` in the chunk's bytes. Limits: `logical_len` in 1 to 1,048,576 (`MAX_PACK_RAW_LEN`) and `skip + logical_len ≤ 1,048,576` (the sum is checked without overflow).

**Chunk record (24 bytes):** `pack u64` (≥ 1), `skip u32`, `len u32` (≥ 1), `refcount u64` (≥ 1). The chunk is the `len` bytes at `skip` inside the pack's raw bytes. Limit: `skip + len ≤ 1,048,576`.

**Pack record (60 bytes):** `extent ExtentRef` (48; `len` in 1 to 1,052,672 = `MAX_PACK_STORED_LEN`, a pack's raw maximum plus 4 KiB for a transform's overhead), `codec u16`, `transform u16`, `raw_len u32` (1 to 1,048,576), `live_bytes u32` (1 to `raw_len`). The extent holds `transform(codec(raw))`, where `raw` is `raw_len` bytes: the live chunks back to back, plus the bytes of chunks that died until the pack is repacked. Codec and transform ids decode whatever they are and are refused at use, as for direct mappings.

A record outside any limit here is invalid (decoders refuse it); trailing bytes after a record's known fields are ignored, as everywhere.

### Codecs and decoding contract
Pack codecs are 0 raw, 1 zstd, 2 xz (ids above). A decoder must produce **exactly `raw_len` bytes and consume the whole stored input**; anything shorter, longer or followed by trailing bytes is corruption. Decoders never allocate more than `raw_len` plus codec state: zstd decodes into a buffer of `raw_len` bytes and errors if the output would be larger; xz decodes with a memory limit of 4 MiB (`MAX_XZ_DECODER_MEMORY`), so writers cap the xz dictionary at 1 MiB. Kind-1 mappings stay raw-only. The extent's checksum is verified before any decoder sees its bytes.

### Limits that bound a read
All mapping kinds: consecutive starts at least 4096 apart. Kind 2 additionally: consecutive kind-2 starts at least 262,144 apart (`MIN_CHUNK_MAPPING_SPACING`). A read of `L` bytes therefore meets at most `N = 1 + ⌈(L − 1) / 4096⌉` mappings, at most `N₂ = 1 + ⌈(L − 1) / 262,144⌉` of them kind 2. Stored bytes loaded are at most `N × 69,632 + N₂ × 1,052,672`; bytes decoded are at most `N₂ × 1,048,576`. A reader that heals damaged packs from their recovery data (feature `recovery`) loads, per kind-2 mapping, the pack once (after a read error, block by block once more) and at most its parity extent on top (at most `257 × 4096 = 1,052,672` bytes by the row's limits): degraded, stored bytes loaded are at most `N × 69,632 + N₂ × 2 × 1,052,672`, plus Reed-Solomon work bounded by k, m ≤ 257; bytes decoded don't change.

| Read `L` | N | N₂ | Stored bytes loaded | Degraded (packs healed) | Bytes decoded |
|---|---|---|---|---|---|
| 4 KiB | 2 | 2 | 2 × 69,632 + 2 × 1,052,672 = 2,244,608 (≈ 2.2 MB) | 2 × 69,632 + 2 × 2 × 1,052,672 = 4,349,952 (≈ 4.3 MB) | 2 MiB |
| 1 MiB | 257 | 5 | 257 × 69,632 + 5 × 1,052,672 = 23,158,784 (≈ 23.2 MB) | 257 × 69,632 + 5 × 2 × 1,052,672 = 28,422,144 (≈ 28.4 MB) | 5 MiB |

(The bound counts the mapping that begins before the read and reaches into it, which is why a 4 KiB read can meet two.)

The reference reader, `chonkfs check` and the decoders agree on these limits; nothing the reader refuses is accepted by `check`.

**Scans of stored rows (reader behaviour, no format change).** The reference reader treats the rows a table scan returns as untrusted. It refuses (as damaged, `EIO`) a scan whose keys leave the range asked for or do not strictly increase, a directory that yields more entries than its `size`, and a mapping that starts at or past its file's `size`, or more mappings than spacing allows in `[0, size)` (these also cannot be rows of a valid image: `size` is a directory's entry count, and mappings lie inside `[0, size)`). It also refuses extent-map rows of an inode that is missing or not a regular file, and xattr rows of a missing inode. It refuses at the first such row, before using it. `chonkfs check` reports the same conditions as problems, so the reader and `check` agree here too. Writers never produce them, and every image the 0.1.0, 0.2.0 and 0.3.0 writers made (the golden images) is read unchanged.

### Consistency rules
In addition to those above, an image with `packed` satisfies (`chonkfs check` verifies them):
- **Feature bit.** `fs.chunk`, `fs.pack`, `next_pack` and kind-2 mappings exist only when bit 0 is set.
- **Reference counts.** Every chunk's `refcount` equals the number of kind-2 mappings naming it; there is no chunk with refcount 0 and no mapping naming a missing chunk.
- **Packs.** Every chunk's pack exists and the chunk lies inside it (`skip + len ≤ raw_len`); every pack's `live_bytes` equals the sum of `len` over its chunks; no pack has `live_bytes` 0 (it would have been freed); every pack extent is referenced by exactly one pack, lies in allocated space and overlaps nothing else live.
- **Ids.** `next_pack` is greater than every pack id.
- **Hash.** A chunk's key is the BLAKE3 of the `len` bytes at `skip` of its pack's decoded bytes.
- **Spacing.** Consecutive kind-2 mappings of a file start at least 262,144 apart; kind-2 mappings follow the same sorted, non-overlapping, inside-`[0, size)` rules as kind 1.

### Upgrade
`chonkfs create` (0.2.0 and later) sets `packed`. Mounting or opening never changes feature bits: an image without `packed` never gains the new tables, rows or mappings, and an older build keeps reading and writing it. `chonkfs upgrade IMAGE` sets the bit with one header-only commit and says that chonkfs older than 0.2.0 will no longer open the image. There is no downgrade in 0.2.0.

### What chonkfs 0.2.0 writes (informative, not part of the contract)
The format allows more than the writer uses; a reader must accept the former. Reference images: `tests/fixtures/images/0.2.0/fs-packed.chonk` (read by `crates/chonkfs-core/tests/golden.rs`).
- **Placement.** Kind-2 mappings start at multiples of 1,048,576 only (a file of at most 64 KiB: offset 0) and cover one cell each, the last cell possibly shorter. A cell of all zeros gets no mapping: it is a hole.
- **Packs.** Files of at most 64 KiB share *solid* packs (one open pack per detected content class; a pack closes at 256 KiB of raw bytes or 1,024 files); a larger file's cell is one chunk in a pack of its own. A chunk whose compressed form isn't smaller is stored with codec 0. Identical chunks (same BLAKE3) are stored once, whichever file they came from.
- **Writes.** Foreground writes are always kind-1 raw blocks. A write that touches a kind-2 mapping rewrites its whole range (≤ 1 MiB) as raw blocks; a truncate through a kind-2 mapping keeps the chunk reference and shortens `logical_len`.
- **Reclaim.** Dropping a kind-2 mapping decrements its chunk; at 0 the chunk row goes and its `len` leaves the pack's `live_bytes`; at 0 the pack row goes and its extent is freed after the commit. Squeeze rewrites packs with at most half their bytes live (repack), unless the new pack and its parity would take more blocks than the old ones give back. `chonkfs squeeze --compact` (offline) also relocates extents and metadata blocks downwards and truncates the file; it ends with a header-only commit that keeps one root in the ring, so the older roots, and the space only they referenced, are gone.

## Feature `compressed-meta` (chonkfs 0.3.0)
Incompat bit 1. Metadata blocks may be stored compressed (and, later, transformed), and the page table is record kind 3, which names each block's codec and transform. A reader accepts a kind-2 page table on an image with the bit (an upgraded image keeps one until its metadata next changes) and treats a kind-3 table on an image without the bit as corruption.

### Limits
Checked for every entry of the page table when it is loaded, before any block is read through it; `chonkfs check` applies the same checks, so the two accept and refuse the same tables. Kind-2 entries are codec 0 with transform 0.

| Entry | Each copy's length |
|---|---|
| codec 0, transform 0 (raw) | 1 to 16,384 |
| codec ≠ 0, transform 0 (compressed) | 1 to 16,383: strictly less than a block |
| transform ≠ 0 | 1 to 20,480 (`MAX_META_STORED_LEN`: a block plus 4 KiB for the transform); transform 1 only whole 4 KiB blocks, so 4096 to 20,480 |

- Both copies of a block have the same length.
- The codec and transform must be ones the reader has (codec ids as in [File system](#file-system): 0 raw, 1 zstd, 2 xz; transform 0 none); an unknown id refuses the table ("needs a newer chonkfs").

Reading one block therefore loads and hashes at most 20,480 bytes per copy and decodes at most 16,384.

### Decoding contract
1. Read a copy and verify its checksum (the second copy if the first fails).
2. Undo the transform (transform 1: open the box under the metadata-block key, with `outer` = 0), producing at most 20,480 bytes.
3. Codec 0: the result is the block, 1 to 16,384 bytes, padded with zeros to 16,384. Any other codec: decode to **exactly 16,384 bytes**, consuming the whole input; anything shorter, longer or followed by trailing bytes is corruption, and a decoder never produces more than 16,384 bytes (the pack codecs' contract, [above](#codecs-and-decoding-contract), with `raw_len` = 16,384).

A block that fails any step is an I/O error for the reader and a problem for `check`, which decodes both copies of every compressed block.

### Upgrade
`chonkfs create` (0.3.0 and later) sets `packed | compressed-meta`. Mounting or opening never sets the bit: an image without it keeps kind-2 page tables and raw blocks whatever this build does to it, so 0.2.0 keeps opening it. `chonkfs upgrade IMAGE` adds the bits the image lacks with one header-only commit and names, per bit, the oldest chonkfs that can still open the image (`packed`: 0.2.0, `compressed-meta`: 0.3.0). After it, blocks are stored compressed as they change; `chonkfs squeeze --compact` converts the rest at once. There is no downgrade.

### What chonkfs 0.3.0 writes (informative, not part of the contract)
Reference image: `tests/fixtures/images/0.3.0/fs-meta.chonk` (the 0.2.0 recipe on an image with both bits; read by `crates/chonkfs-core/tests/golden.rs`).
- Every page table written to an image with the bit is kind 3; an image without it gets kind 2 and raw 16,384-byte blocks, exactly as 0.2.0 writes them.
- Unless the volume's level is `none`, each changed block is compressed with zstd at level 3 (one frame, no dictionary) and kept only if that saves at least one 4 KiB extent block (stored length ≤ 12,288), else stored raw. Transform 0 only (an encrypted image: [Feature `encrypted`](#feature-encrypted-chonkfs-060)).
- **Relocation** (`squeeze --compact`) moves a block by copying its stored bytes, as they are, to two new extents that both end below the point it is moving blocks from; a block for which the free space there has no room for both copies stays where it is. So the copies of one image can be any mix of lengths.
- **Recompression.** `squeeze --compact` on an image with the bit, at a level other than `none`, rewrites compressed every block stored raw whose compressed form would save a 4 KiB extent block (an upgraded image's blocks, or blocks written at level `none`).

## Feature `recovery` (chonkfs 0.4.0)
`ro_compat` bit 0. Only images with the bit may contain anything in this section. It requires `packed`: an image with `recovery` but not `packed` holding any `fs.recovery` row is corrupt. A pack's stored bytes are the data shards of an erasure code; the parity shards sit in an extent of their own, and one row binds the two. A pack survives up to `m` damaged or unreadable 4096-byte blocks anywhere in pack and parity together. Protection covers packs only: kind-1 data has checksums but no redundancy until squeeze packs it, and metadata stays mirrored.

### Tables and rows
| Table | Key | Value |
|---|---|---|
| `fs.recovery` | pack id (8, big-endian), as in `fs.pack` | recovery record (88 bytes plus 8 per block) |

**Recovery record:**

| Offset | Size | Field |
|---|---|---|
| 0 | 2 | `scheme u16` = 1 |
| 2 | 2 | `data u16` (k) |
| 4 | 2 | `parity u16` (m) |
| 6 | 2 | reserved: written 0, ignored on read |
| 8 | 32 | `pack_checksum`: the checksum of the pack extent this parity was computed from |
| 40 | 48 | `parity ExtentRef`: the parity shards back to back; its checksum is the BLAKE3-256 of those `m × 4096` bytes |
| 88 | 8 × (k + m) | block hashes: k data blocks (zero-padded), then m parity blocks. Each is the first 8 bytes of the BLAKE3 of the 4096-byte block |

**Limits.** 1 ≤ k ≤ 257, 1 ≤ m ≤ k, `parity.len` = m × 4096, and the row holds all k + m hashes. A decoder reads k and m before it allocates, so a row costs at most 514 hashes. A row outside any limit is invalid; trailing bytes after the hashes are ignored. m does not have to match the volume's `recovery_percent`: a row keeps the m it was written with.

**Unknown schemes.** A row whose `scheme` isn't 1 is invalid. Unlike a pack's codec id, it can't be refused at use: the row's length depends on the scheme, so nothing past the fixed fields is readable. A new scheme therefore needs its own feature bit, because a writer must not free or relocate rows it can't read.

**Binding.** A row is current for a pack when k = ⌈`pack.extent.len` / 4096⌉ and `pack_checksum` = `pack.extent.checksum`. The pack's offset plays no part: a pack can move and keep its row. A row that doesn't bind is stale: it is never used for repair, and `check` reports it.

### Scheme 1
Reed-Solomon over GF(2^16) (the Leopard construction), exactly as the `reed-solomon-simd` crate 3.1.0 computes it, with `original_count` = k, `recovery_count` = m and 4096-byte shards. The k data shards are the pack's stored bytes zero-padded to whole blocks; shard `i` of the parity is bytes `[i·4096, (i+1)·4096)` of the parity extent. Parity is a pure function of k, m and the stored bytes. The crate is pinned exactly: a build whose parity differs is a different scheme.

**Golden vectors.** The input is `(k − 1) × 4096 + 1000` bytes from a 64-bit linear congruential generator: `s₀ = 1`, `sᵢ₊₁ = sᵢ × 6364136223846793005 + 1442695040888963407 mod 2⁶⁴`, and byte `i` is the top byte of `sᵢ₊₁`. Each row gives the BLAKE3-256 of the `m × 4096` parity bytes, taken from the crate's portable `NoSimd` engine; every engine must produce the same bytes (`crates/chonkfs-codec/src/recovery.rs` tests this). `(4, 3)` takes the crate's low-rate path, the others its high-rate one.

| k | m | BLAKE3-256 of the parity bytes |
|---|---|---|
| 4 | 3 | `98ce94293fb916c8e49fa4223e3005741d6522c486aab099ea7971144545c75a` |
| 20 | 2 | `5282b93fc7266f8b0344ce48368a4c15837be8226c770e6f9c7ae7dd089220bb` |
| 257 | 13 | `d3e0e81b1a9abdca0dc79db636e2c0e4f4dc859c805804c5d25ec0d50535147a` |
| 257 | 129 | `b12e0375c6e79ee3a0cb51e7870e190c05a99a1f4012006d4bcf9deffbc81cf8` |

### Repair contract
No format change: this section only says what the readers and `chonkfs scrub` may do with the rows 0.4.0 already writes. No bit, record or id was added, and every 0.4.0 image is read, healed and scrubbed unchanged.

Two places apply the contract:
- **Reads heal in memory.** A pack whose checksum fails is rebuilt from its row and parity if the row binds, and the result is served and cached. Nothing is written to the image, even by a writable volume. A failed rebuild (no row, a stale row, an undecodable row, more than `m` bad blocks) leaves the read failing with the error the damaged pack gives without recovery data.
- **`chonkfs scrub` restores in place.** It rewrites a damaged pack from the rebuilt bytes, and a damaged parity extent from the parity that scheme 1 computes from the pack, only when the parity's BLAKE3-256 equals the row's `parity.checksum`. See the commit protocol's exception below.

Neither uses a row that doesn't bind. A pack without a row, and kind-1 data, have no second copy to repair from: scrub names them and leaves them.

A block counts as present only if its hash matches, parity blocks included: a corrupted parity block otherwise decodes without error into wrong bytes. With at least k blocks present, the missing data blocks are rebuilt, the result is cut to `pack.extent.len` bytes, and it is used **only if its BLAKE3-256 equals `pack.extent.checksum`**, whatever the block hashes said. Short hashes can therefore lose a repair but never pass wrong bytes. The work is bounded by k, m ≤ 257 shards of 4096 bytes.

### Consistency rules
In addition to those above, an image with `recovery` satisfies (`chonkfs check` verifies them):
- **Feature bit.** `fs.recovery` holds rows only when the bit is set.
- **Pack exists.** Every row's key names a row of `fs.pack`.
- **Binding.** Every row binds its pack, as defined above, so k and the pack's length agree.
- **Shape.** Every row satisfies the limits above.
- **Parity extent.** It lies in the extent area, in allocated space, is referenced by exactly one row, and overlaps nothing else live.
- **Hashes.** Each hash is the hash of its block as stored.
- **Parity.** The parity extent's bytes equal scheme 1's parity of the pack's stored bytes.

A pack without a row is valid: it is unprotected, not inconsistent.

### Upgrade
`chonkfs create` (0.4.0 and later) sets `recovery`, with `packed | compressed-meta`, unless `--recovery 0` asks for no recovery data: such an image holds none either way, and without the bit it stays writable by older builds. `chonkfs upgrade IMAGE` adds the bit, and `packed` and `compressed-meta` if either is missing, with one header-only commit, and says that chonkfs older than 0.4.0 can then open the image read-only only; it leaves an image whose `recovery_percent` is 0 without the bit and says why. Mounting or opening never sets it: an image without the bit gets no table, no rows and no parity extents. There is no downgrade.

### What older builds do
Observed with chonkfs 0.3.0 (commit `e932b30`, built from a throwaway `git archive`) on copies of the 0.4.0 reference image (2026-11-04): `check` opens it read-only, lists `ro_compat 0x1` among the features, checksum-reads every extent, reports exactly the parity as leaked space (`PROBLEM   94208 bytes are allocated but referenced by nothing (leak)`, the image's parity bytes) and exits 1; `squeeze` and `squeeze --compact` stop with `image can only be opened read-only by this chonkfs (unknown ro_compat features 0x1)` and exit 2; none of the commands changed a byte of the file. Not probed: serving files through a mount (the throwaway build had no mount support), so "serves every file" rests on `check` reading every extent and on the rule for `ro_compat` bits. The same holds for any build that knows the image's `incompat` bits and not `recovery`.

### What chonkfs 0.4.0 writes (informative, not part of the contract)
Reference image: `tests/fixtures/images/0.4.0/fs-recovery.chonk` (an image made without the bit, upgraded with `Store::enable_features` as `chonkfs upgrade` does, then the 0.3.0 recipe squeezed with backfill off, so 11 of its 12 packs have a row and one is unprotected; read by `crates/chonkfs-core/tests/golden.rs` and `crates/chonkfs-core/tests/recovery.rs`).
- **New packs.** Squeeze and repack give every pack a row in the transaction that inserts its pack row, with m = max(1, ⌈k × `recovery_percent` / 100⌉), at most k. At 0 % they write no rows.
- **Backfill.** Squeeze adds a row to any pack that lacks one or whose row is stale, after verifying the pack against its checksum; a stale row's parity is freed. A damaged pack is skipped.
- **Release.** Freeing a pack frees its parity and removes its row in the same transaction.
- **Compaction.** `squeeze --compact` moves parity extents like pack extents and rewrites only the row's `parity` field.

## Feature `encrypted` (chonkfs 0.6.0)
Incompat bit 2. Requires `packed` and `compressed-meta`. An image is created encrypted or not at all: no upgrade sets the bit, and `Store::enable_features` refuses it. Everything needed to open it is in the header; there is no header field, key or record outside this section.

The cryptography is lunecrypto 1.0.0: XChaCha20-Poly1305 boxes, HKDF-SHA-256, HMAC-SHA-256. `chonkfs-crypt` is the reference for keys, slots and boxes. A **box** (lunecrypto AEAD box v1) is the three bytes `01 00 01` (version 1; suite 1 as a big-endian `u16`), a random 24-byte nonce, the XChaCha20-Poly1305 ciphertext and its 16-byte tag: 43 bytes more than its plaintext. **The AEAD's associated data is always those three header bytes followed by the associated data named below**, so a box with "empty" associated data is still authenticated with `01 00 01`. A reader refuses any other header. HKDF is RFC 5869 (extract with the salt, then expand with `info`).

### Keys
A volume has one random 32-byte **master key** and one random 32-byte `crypt_id` (record 4). Each key below is HKDF-SHA-256 with the master key as input, `crypt_id` as salt, this ASCII `info`, and 32 bytes of output:

| `info` | Use |
|---|---|
| `chonkfs v1 header check` | HMAC-SHA-256 of header copies |
| `chonkfs v1 structural records` | boxes of sealed records |
| `chonkfs v1 file data` | boxes of file data and packs |
| `chonkfs v1 metadata blocks` | boxes of metadata blocks |
| `chonkfs v1 slot labels` | boxes of slot labels |

`scheme` 1 is all of this section. Any other scheme refuses the image.

### Header records
- An image with the bit has exactly one record 4 and exactly one record 6. An image without the bit has none of 4, 5 and 6. Record 6 is exactly 32 bytes; record 4 is at least 36 and later bytes are ignored.
- There is one record 5 per slot. No two slots have the same `id`. Neither the number nor the length of slots is a reason to refuse an image: the record area is the only bound.
- A header that breaks one of these rules (or the required features) while its BLAKE3 is right is still the copy its sequence number makes it. If it is the newest, the image is refused as corrupt; an older copy isn't used instead.

**Refused, in this order** ([Opening](#opening)): an unknown `incompat` bit; then, as corrupt, the bit without `packed` and `compressed-meta`, a missing or second record 4 or 6, a record of the wrong size, a scheme other than 1, records 4 to 6 without the bit, a slot shorter than 12 bytes, a slot of kind 1, 2 or 4 shorter than 226 bytes, two slots with one `id`; then a missing key; then a key that opens no slot of its kind (one answer, whatever the reason); then a header check that doesn't match. A box that doesn't open, or isn't in the padded form, is damage of what holds it, never a reason to try another key.

**Writers.** Slots, like unknown records, are written back byte for byte whether or not the writer knows their kind. chonkfs adds no ninth slot, and none that would leave fewer than 64 bytes of the record area free (a later version text may be longer). It never writes a set of slots without a key file or a recovery code.

### Key slots
Each slot holds the master key for one way of opening the volume.

| Offset | Size | Field |
|---|---|---|
| 0 | 8 | `id`, random |
| 8 | 2 | `kind`: 1 key file, 2 recovery code, 3 reserved for a password, 4 secret saved on a computer |
| 10 | 2 | reserved: written 0, ignored on read (the header check covers it) |
| 12 | 32 | `salt`, random |
| 44 | 75 | box of the 32-byte master key, sealed with the wrap key |
| 119 | 107 | box of the 64-byte label, sealed with the slot-label key |

Kinds 1, 2 and 4 are 226 bytes: a shorter one is corrupt, later bytes are ignored. **Of any other kind, 3 included, only the first 12 bytes are defined**; its length is free (at least 12), and it is kept and skipped. A new kind therefore needs no feature bit.

- **Wrap key:** HKDF-SHA-256 with the secret as input, `salt` as salt, `info` = `chonkfs v1 slot wrap: key file`, `chonkfs v1 slot wrap: recovery code` or `chonkfs v1 slot wrap: saved key`, 32 bytes.
- **Associated data of both boxes:** the ASCII text `chonkfs v1 slot`, the image UUID (16), `crypt_id` (32), `id` (8), `kind` (2, little-endian).
- **Label plaintext:** creation time in Unix seconds (`u64`), text length (`u8`, at most 55), the UTF-8 text, zeros up to 64 bytes.
- **Secrets:** a key file's 32 bytes, a recovery code's 18 bytes, a saved secret's 32 bytes. A reader tries a secret only on slots of its own kind.

### Key file and recovery code
Not part of the image, but frozen with it.

**Key file:** one ASCII line, `chonkfs-key-v1:` + the 32 bytes in 64 lower-case hexadecimal digits + `:` + 8 lower-case hexadecimal digits: the first 4 bytes of the SHA-256 of everything before that second colon. At most one line ending (LF, CRLF or CR) may follow. Anything else, or more than 4096 bytes, is not a key file.

**Recovery code:** 20 bytes in Crockford base32 (`0123456789ABCDEFGHJKMNPQRSTVWXYZ`, most significant bit first), 32 characters written as 8 groups of 4 joined by `-`. The first 18 bytes are the secret, the last 2 their CRC-16 (polynomial 0x1021, initial value 0xFFFF, most significant bit first), big-endian. A reader ignores case, spaces and dashes, and takes O as 0, I and L as 1; U is invalid. A wrong checksum means a mistyped code and is reported before any slot is tried.

### Header check
Record 6 is the HMAC-SHA-256, under the header-check key, of bytes 0..4064 of its copy **as stored** (bytes after the end marker included), with the record's own 32 payload bytes zero. The BLAKE3 at 4064 is computed after it. The slot byte differs between copies, so each copy has its own check.

The check covers the feature bits, settings, slots and the root ring; the roots name every extent by its BLAKE3-256, and those name others in turn. So changed, moved or swapped extents are refused with no key-dependent data in the pointers, and relocation, mirrors, recovery data and restores work on stored bytes without a key. What it can't show is that a whole image, or its newest commit, was replaced by an older one.

### Sealed pieces
Every piece is a box with **empty** associated data (its key names the volume and the use) and one padding rule. `outer` is the number of clear bytes stored in front of the box: 8 for a sealed record, 0 for a block transform. The plaintext is the data's length (`u32`), the data, and as many zeros as make `outer` + box length the smallest multiple of 4096 that fits. A reader requires exactly this form: the multiple, a length that fits, no block more than needed, all padding zero. So stored lengths are multiples of 4096 and show a piece's size only in those steps.

### Sealed pieces of files and metadata
Transform 1 is a box with `outer` = 0: a full pack of 1,048,576 raw bytes is 1,052,672 stored (`MAX_PACK_STORED_LEN`), a 65,536-byte mapping 69,632 (`MAX_MAPPED_EXTENT_LEN`), a raw metadata block 20,480 (`MAX_META_STORED_LEN`). Every stored length of a transform 1 piece is a multiple of 4096; another is corruption. The codec is applied first, then the box; extent checksums, recovery block hashes and parity cover the stored bytes, so healing, relocation and compaction need no key and re-encrypt nothing. The plaintext of a kind-1 box may be longer than the mapping's `logical_len` (truncation shortens the mapping only).

A writer keeps a compressed metadata block only if it saves at least one 4 KiB extent block **after** sealing (a raw block seals to 20,480 bytes, five blocks). Images are reproducible byte for byte only when they are not encrypted: every box has a random nonce.

### Sealed records
On an image with the bit the allocator state and the metadata page table are record kind 4: the 8-byte envelope, whose `len` is the box's length, then a box (`outer` = 8, structural-records key) holding the whole inner record of kind 1, 2 or 3 with its envelope. The box ends the extent; trailing bytes are invalid. A record of kind 1, 2 or 3 in the clear is refused on an image with the bit, and kind 4 on an image without it. Both copies of a mirrored record hold the same box.

**Allocator state.** Placing the state's own extents can shorten it. With U the length of the encoded record measured before its extents are carved out of the free list, each copy reserves 8 + 43 + 4 + U rounded up to 4096 bytes; the record encoded afterwards is zero-padded to exactly U and then sealed. Its extent's `len` therefore equals its reservation, and freeing it returns every reserved block.

### Changing the slots
Adding or removing a slot rewrites the header only, in this order, each step durable before the next: a header-only commit to one start slot, a second one to the other, the tail copy, and the truncation to `data_end + 4096` if the file is longer. It is refused while uncommitted extents exist, because the tail copy would overwrite them. A power cut leaves an image whose newest copy holds the old or the new set; making the same change again finishes it, even if the newest copy already has the new set.

Copies that pass their check but hold other slots than the newest one mark a change that was cut short: `chonkfs check` reports them and `chonkfs scrub` rewrites them. When a change is complete, a removed slot is nowhere in the file. For that, a writer never leaves an old tail copy in free space: the extents that grow over it overwrite it, and where such a write failed, the next commit zeroes the gap.

## Commit protocol
1. New extents go to free gaps or `data_end`; nothing referenced by any root in the ring is overwritten.
2. The old allocator state is freed; the new one is placed (gaps first) and written.
3. The tail copy is written at the new `data_end`.
4. **Barrier** (`F_FULLFSYNC` on macOS).
5. The header goes to slot A if `sequence` is even, B if odd.
6. **Barrier.**
7. The file is truncated to `data_end + 4096` if it is longer.

On an image with `encrypted`, step 2 writes a sealed record ([above](#sealed-records)), and every header copy written by any step here gets its own keyed check.

**Header-only commits** (marking the image open/clean, writable rollback, changing key slots) write steps 5–6 only, with the same or a truncated root ring.

**The one exception to step 1: a restore.** `chonkfs scrub` writes bytes over an extent that already exists, in place, with no commit, no new root and no ring slot. Each restore must satisfy all of these, and the store refuses the whole batch before writing anything if one item fails:
- the bytes equal the extent's checksum and length (so they are exactly what every writer of that extent wrote, zero padding of the last block included);
- the extent's blocks lie inside the extent area, below the newest root's `data_end`, over **allocated** space: live or pending, never free;
- no two items of one batch overlap, and the caller has shown that no other live extent overlaps the target (`check` reports overlaps; scrub restores nothing on an image where it finds one).

Why that is sound for every root in the ring: rule 1 says nothing a ring root references is overwritten, and the deferred frees below keep a range out of reuse until every ring root is newer than the commit that freed it. So all roots that reference a range reference the same extent there, and bytes matching that extent's checksum are right for all of them; pending space is allowed because an older root's own structures live there. One barrier follows the batch. A power cut mid-write leaves an extent with old bytes, new bytes or a mix; a mix fails its checksum like the damage it was repairing, and a rerun finishes it. No header changes, so the image opens at every root as it did before (tested by cutting power at every write of a scrub). Scrub never frees, allocates or relocates anything.

**Tail copy and file length.** `chonkfs scrub` rewrites a tail copy that does not decode with the current header, at the newest root's `data_end` (it refuses when uncommitted extents lie there). `chonkfs rollback IMAGE N` is a writable open at ring entry N followed by a header-only commit, a tail copy written at that root's `data_end` and a trim of the file to `data_end + 4096`, so the dropped commits' tail cannot bring their roots back if both start slots are lost later. The space of the dropped commits is reused by later writes. The newest commit's header is not recovered if its start slot is lost: that looks exactly like a torn commit, and every open already uses the older slot. Scrub rewrites a bad start slot with the current header (its open and close are header-only commits).

**Deferred frees:** a range freed while building commit `S` is recorded as pending with `freed_in = S` and becomes reusable only once every root in the on-disk ring has `seq ≥ S`, so every root kept for rollback stays intact. This describes space a commit's roots referenced. Space allocated and freed between two commits was never referenced by any root, so a writer may reuse it at once and never records it (DESIGN.md §4.1); it changes nothing a reader sees on disk.

## Opening
1. Decode slots A and B; take the valid copy with the highest sequence number. Only if neither is valid, try the tail copy at `file length − 4096`.
2. Check feature bits (above). With `encrypted`: without a key, stop here. Otherwise open a slot of the key's kind with it, derive the keys, and check record 6 of the copy chosen in step 1, on its bytes as read. If no slot opens or the check fails, the image is refused; no other copy is tried. Only then is any root followed. A caller that has a key refuses an image without `encrypted`. The other copies aren't checked when opening; `chonkfs check` does that.
3. Pick ring entry `rollback` (default 0). The newest root's `data_end` must not exceed the file length (else: truncated image). An older root's may: commits trim the file's tail, and no retained root references what the trim cut off (space reaches the free list only once every root in the ring is newer than the commit that freed it), so its `data_end` is a stale upper bound. Such a root opens if its allocator state and metadata root (both copies of each) lie inside the file, else it is refused as truncated; its allocator then ends at the extent area's real end (free and pending ranges past it are dropped) and its recorded `data_end` is lowered to match.
4. Read the allocator state (first copy, else the mirror) and release pending frees allowed by the ring.
5. A writable open performs a header-only commit with state = open; a clean close performs one with state = closed. `chonkfs scrub` and `chonkfs rollback` close with the state the image was opened with, so a crash marker stays: the state is display-only and only `check` shows it.
