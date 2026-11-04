# Roadmap

The one list of what chonkfs still needs, in order. Stages have names, not numbers. `STATE.md` says where work stopped; `DECISIONS.md` says why things are the way they are.

Older documents and commits use the old numbers; the last section maps them.

## Done
- **Mount layer:** macFUSE's FSKit backend, chosen by spike.
- **Core store:** container, headers, allocator, crash-safe commit, `create`, `check`.
- **Read/write volume:** `mount`, `eject`, fsck, POSIX tests, benchmark against APFS.
- **Compression:** detection, packs, dedup, zstd/LZMA, `squeeze`, compaction, metadata compression.
- **Bulk import:** `chonkfs import`.
- **Safety 1, untrusted images:** checked scans, fuzzing, child-process preflight.

## Now: Safety
Finishes when Safety 3 merges.
- **Safety 2, recovery data (in progress):** Reed-Solomon parity per pack, written by squeeze and verified by `check`. Format 0.4.0.
- **Safety 3, repair:** `chonkfs scrub`, self-healing reads, `mount --rollback`, `chonkfs rollback`, benchmark of recovery on against off (needs a quiet machine).

## Next (order is the user's call)
- **App:** double-click to mount, menu bar, `info` stats, first-run extension setup.
- **Split images:** about 512 MB slices, so cloud sync doesn't re-upload one huge file. Comes first if images will live in a synced folder.

## Later, in this order
1. Encryption
2. Snapshots
3. JPEG and zip repack codecs
4. Linux (FUSE)
5. Windows (WinFsp)

## Backlog (no stage yet)
- Compression: per-type dictionaries, FastCDC, write-time small-file dedup, write-path compression, `.chonkrules`, host-disk decoded cache.
- Commands: `chonkfs downgrade`, on-demand squeeze of a mounted volume, `chonkfs info --dupes`, `chonkfs sync`, `chonkfs eject --recursive`.
- Limits: enforce `max_size`, reserved space, extent-backed xattr values over 64 KiB.
- Tuning: benchmark the placeholder thresholds (small-file cutoff, pack sizes, cold-data age, idle delay, cache size, metadata block size).
- Open checks: copy-in timing on an idle machine (E1); recovery parity on x86_64 (waits for CI).

## Waiting on something else
- **Finder listing:** a macFUSE fix for the `-o local` wedge. Branch `shelved/finder-probe` is kept.
- **Own FSKit extension (speed):** a paid Apple Developer account.
- **NFS add-on:** the user asking for it.

## Old names
| Old | Here |
|---|---|
| Milestones 1-4 | Done (mount layer, core store, read/write volume, compression) |
| Milestone 4b | Split images |
| Milestone 5, "M5", `m5-safety` | Safety |
| M5 M1, M2, M3 | Safety 1, 2, 3 |
| Milestone 6 | App |
| Milestone 7 | Later |
