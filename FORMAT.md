# chonkfs on-disk format

Spec for format **v1** (chonkfs 0.1.0, milestone 2: container + metadata, no file data yet). The code in `crates/chonkfs-format` is the reference; any change to either updates both in the same commit, adds a feature bit (DECISIONS.md → Versioning & upgrades) and a golden fixture under `tests/fixtures/images/<version>/`.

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

### Feature bits
None are defined in v1. A reader refuses an image with unknown `incompat` bits, opens it read-only only with unknown `ro_compat` bits, and ignores unknown `compat` bits. Writers never set new bits on their own (no silent upgrades).

## Structural records (inside extents)
Envelope (8 bytes): `kind u16`, `flags u16` (reserved, zero), `len u32` = payload length; then the payload; anything after it in the extent is padding.

| Kind | Record | Payload |
|---|---|---|
| 1 | allocator state | `count u64` + free ranges `(slice_id u32, offset u64, len u64)`, sorted, coalesced; `count u64` + pending frees `(freed_in u64, slice_id u32, offset u64, len u64)`, oldest first |
| 2 | metadata page table | `logical_len u64`, `block_size u32` (16384 in v1), `count u64` = ⌈logical_len / block_size⌉, then `count` × `MirrorRef` (all zero = hole, reads as zeros) |

## Metadata
The metadata store is a **redb 4.3.0** database file (redb's own format, pinned; a redb format change needs a feature bit and a migration). Its logical bytes are split into 16 KiB blocks, each stored as a mirrored extent and listed in the page table; block `i` covers `[i·16384, (i+1)·16384)`.

Tables (v1):
| Table | Key → value | Meaning |
|---|---|---|
| `chonkfs.schema` | `&str` → `u64` | `"version"` → schema version (1). Newer than supported → refuse. |

## Commit protocol
1. New extents go to free gaps or `data_end`; nothing referenced by any root in the ring is overwritten.
2. The old allocator state is freed; the new one is placed (gaps first) and written.
3. The tail copy is written at the new `data_end`.
4. **Barrier** (`F_FULLFSYNC` on macOS).
5. The header goes to slot A if `sequence` is even, B if odd. 
6. **Barrier.**
7. The file is truncated to `data_end + 4096` if it is longer.

**Header-only commits** (marking the image open/clean, writable rollback) write steps 5–6 only, with the same or a truncated root ring.

**Deferred frees:** a range freed while building commit `S` is recorded as pending with `freed_in = S` and becomes reusable only once every root in the on-disk ring has `seq ≥ S`, so every root kept for rollback stays intact.

## Opening
1. Decode slots A and B; take the valid copy with the highest sequence number. Only if neither is valid, try the tail copy at `file length − 4096`.
2. Check feature bits (above).
3. Pick ring entry `rollback` (default 0). Its `data_end` must not exceed the file length (else: truncated image).
4. Read the allocator state (first copy, else the mirror) and release pending frees allowed by the ring.
5. A writable open performs a header-only commit with state = open; a clean close performs one with state = closed.
