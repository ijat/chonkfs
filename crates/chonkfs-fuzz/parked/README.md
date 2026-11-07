# Parked findings

Repros of findings inside redb itself (a panic, hang or unbounded allocation
in a dependency chonkfs pins), kept for the upstream report. One directory
per target, one file per finding, raw bytes as the target takes them.

**No test opens these in-process.** A repro here may hang, abort or exhaust
memory, and a gate that replayed it would too. `chonkfs-cli`'s
`tests/preflight.rs` replays the `volume` repros only through the real
`chonkfs` binary (each sealed into a scratch image), where the preflight
child takes the crash and its deadline bounds a hang. To look at one by hand,
run it the same way, or bounded in time and memory.

## volume (M1 campaign, 2026-10-29, redb 4.3.0)

Found by the 30-minute `volume` campaign (plus the step-6 smoke). Each file
is `[flags][features][redb bytes]` for `targets::volume`; the redb bytes are
sealed into a valid image, so every finding below is redb trusting the
contents of its own file (page types, lengths, allocator bitmaps, table
definitions) and panicking instead of returning `StorageError::Corrupted`.
None is a hang or an unbounded allocation. One repro per distinct panic site
(debug-assertion build); "release" is the same input with debug-assertions
and overflow-checks off. Sizes are bytes: libFuzzer's `-minimize_crash`
moved most inputs to a different panic site, so where it could not keep the
site the repro is the smallest campaign artifact with it (94,210 B is a
golden-derived redb file; redb's layout fixes its length).

**Added in M5 M2 (2026-11-04, redb 4.3.0): `cached_file-772-13`,
`page_manager-1731-76`, `transactions-89-37`.** The 300 s `volume` campaign
of 0.4.0 (seeded with the `recovery` bit, so the volume also opens
`fs.recovery`) made 1,777 artifacts. Replayed on the driver with
`RUST_BACKTRACE=1`, every one panics inside redb-4.3.0 (35 distinct sites,
none in chonkfs code); 32 sites were already parked, and these three are the
others, one raw campaign artifact each. For these three the "release
behaviour" column is what the real binary's preflight does in a release
build (`cargo test --release -p chonkfs-cli --test preflight`), not a
re-run of the driver without debug assertions.

Kinds: "panic" unwinds (`chonkfs check`/`squeeze`/`import` exit with a
panic; at the FUSE edge `guard` turns it into EIO; the committer and
background-squeeze threads catch it and stop). "abort" is a second panic in a
redb `Drop` while unwinding: the process aborts and no `catch_unwind`
contains it, so a serving mount daemon dies.

| file | bytes | kind | signature (debug build) | release behaviour | redb location; chonkfs caller |
|---|---|---|---|---|---|
| abort-extractif-cursor | 94210 | abort (release only) | release: btree_cursor.rs:469 panic in a write op, then `ExtractIf::drop` panics again (btree_base.rs:669) while unwinding; debug build panics earlier at btree_base.rs:261 in open | abort (SIGABRT) | btree_cursor.rs:469 + table.rs:1086 drop; caller core/volume.rs:210 (write-op commit) |
| abort-extractif-poison | 577538 | abort | panic in bitmap.rs:187 (debug) / 192 (release) during commit, then `ExtractIf::drop` unwraps a poisoned mutex (page_manager.rs:2219) while unwinding | abort (SIGABRT) | transactions.rs:2485 process_freed_pages; caller meta/lib.rs:242 (publish) |
| abort-table-drop | 94210 | abort (release only) | release: types.rs:43 in the orphan scan, then `Table::drop` unwraps a poisoned mutex (transactions.rs:1647) while unwinding; debug panics at types.rs:43 in open | abort (SIGABRT) | transactions.rs:1647; caller core/orphan.rs:29 via schema.rs:79 (writable open) |
| base-151-9 | 94210 | panic | `tree_store/page_store/base.rs:151:9` assertion failed: regional_start < region_size | no panic (debug-assert/overflow only) | `tree_store/page_store/base.rs:151:9`; caller `chonkfs-meta/src/lib.rs:415:10` |
| bitmap-108-21 | 94210 | panic | `tree_store/page_store/bitmap.rs:108:21` range end index 8 out of range for slice of length 4 | panic `tree_store/page_store/bitmap.rs:108:21` from `chonkfs-meta/src/lib.rs:415:10` | `tree_store/page_store/bitmap.rs:108:21`; caller `chonkfs-meta/src/lib.rs:415:10` |
| bitmap-112-60 | 94210 | panic | `tree_store/page_store/bitmap.rs:112:60` range start index 5120 out of range for slice of length 188 | panic `tree_store/page_store/bitmap.rs:112:60` from `chonkfs-meta/src/lib.rs:415:10` | `tree_store/page_store/bitmap.rs:112:60`; caller `chonkfs-meta/src/lib.rs:415:10` |
| bitmap-182-39 | 94210 | panic | `tree_store/page_store/bitmap.rs:182:39` attempt to subtract with overflow | panic `tree_store/page_store/bitmap.rs:192:9` from `chonkfs-core/src/volume.rs:210:69` | `tree_store/page_store/bitmap.rs:182:39`; caller `chonkfs-core/src/volume.rs:210:69` |
| bitmap-187-28 | 577538 | panic | `tree_store/page_store/bitmap.rs:187:28` attempt to subtract with overflow | panic `tree_store/page_store/bitmap.rs:192:9` from `chonkfs-core/src/volume.rs:210:69` | `tree_store/page_store/bitmap.rs:187:28`; caller `chonkfs-core/src/volume.rs:210:69` |
| bitmap-255-28 | 94210 | panic | `tree_store/page_store/bitmap.rs:255:28` range end index 3 out of range for slice of length 0 | panic `tree_store/page_store/bitmap.rs:255:28` from `chonkfs-meta/src/verify.rs:210:14` | `tree_store/page_store/bitmap.rs:255:28`; caller `chonkfs-meta/src/verify.rs:210:14` |
| bitmap-261-30 | 94210 | panic | `tree_store/page_store/bitmap.rs:261:30` index out of bounds: the len is 0 but the index is 0 | panic `tree_store/page_store/bitmap.rs:261:30` from `chonkfs-meta/src/verify.rs:210:14` | `tree_store/page_store/bitmap.rs:261:30`; caller `chonkfs-meta/src/verify.rs:210:14` |
| bitmap-275-28 | 94210 | panic | `tree_store/page_store/bitmap.rs:275:28` range end index 66846721 out of range for slice of length 1 | panic `tree_store/page_store/bitmap.rs:275:28` from `chonkfs-meta/src/lib.rs:242:21` | `tree_store/page_store/bitmap.rs:275:28`; caller `chonkfs-meta/src/lib.rs:242:21` |
| bitmap-282-23 | 94210 | panic | `tree_store/page_store/bitmap.rs:282:23` attempt to subtract with overflow | panic `tree_store/page_store/bitmap.rs:282:9` from `chonkfs-meta/src/lib.rs:415:10` | `tree_store/page_store/bitmap.rs:282:23`; caller `chonkfs-meta/src/lib.rs:415:10` |
| bitmap-282-9 | 94210 | panic | `tree_store/page_store/bitmap.rs:282:9` assertion `left == right` failed   left: 0  right: 6 | panic `tree_store/page_store/bitmap.rs:282:9` from `chonkfs-meta/src/lib.rs:415:10` | `tree_store/page_store/bitmap.rs:282:9`; caller `chonkfs-meta/src/lib.rs:415:10` |
| bitmap-323-30 | 94210 | panic | `tree_store/page_store/bitmap.rs:323:30` index out of bounds: the len is 1 but the index is 24 | panic `tree_store/page_store/bitmap.rs:323:30` from `chonkfs-core/src/volume.rs:210:69` | `tree_store/page_store/bitmap.rs:323:30`; caller `chonkfs-core/src/volume.rs:210:69` |
| bitmap-34-24 | 94210 | panic | `tree_store/page_store/bitmap.rs:34:24` attempt to subtract with overflow | panic `tree_store/page_store/bitmap.rs:57:9` from `chonkfs-meta/src/lib.rs:330:34` | `tree_store/page_store/bitmap.rs:34:24`; caller `chonkfs-meta/src/lib.rs:330:34` |
| bitmap-366-9 | 94210 | panic | `tree_store/page_store/bitmap.rs:366:9` assertion failed: bit < self.len | panic `tree_store/page_store/bitmap.rs:384:9` from `chonkfs-core/src/volume.rs:210:69` | `tree_store/page_store/bitmap.rs:366:9`; caller `chonkfs-core/src/volume.rs:210:69` |
| bitmap-368-30 | 577538 | panic | `tree_store/page_store/bitmap.rs:368:30` index out of bounds: the len is 0 but the index is 0 | panic `tree_store/page_store/bitmap.rs:57:9` from `chonkfs-meta/src/lib.rs:415:10` | `tree_store/page_store/bitmap.rs:368:30`; caller `chonkfs-meta/src/lib.rs:415:10` |
| bitmap-374-9 | 94210 | panic | `tree_store/page_store/bitmap.rs:374:9` assertion failed: bit < self.len | panic `tree_store/page_store/bitmap.rs:374:9` from `chonkfs-meta/src/lib.rs:398:9` | `tree_store/page_store/bitmap.rs:374:9`; caller `chonkfs-meta/src/lib.rs:398:9` |
| bitmap-384-9 | 577538 | panic | `tree_store/page_store/bitmap.rs:384:9` 0 must be less than 0 | panic `tree_store/page_store/bitmap.rs:384:9` from `chonkfs-meta/src/lib.rs:330:34` | `tree_store/page_store/bitmap.rs:384:9`; caller `chonkfs-meta/src/lib.rs:330:34` |
| bitmap-386-18 | 94210 | panic | `tree_store/page_store/bitmap.rs:386:18` index out of bounds: the len is 0 but the index is 0 | panic `tree_store/page_store/bitmap.rs:386:18` from `chonkfs-core/src/volume.rs:210:69` | `tree_store/page_store/bitmap.rs:386:18`; caller `chonkfs-core/src/volume.rs:210:69` |
| bitmap-47-22 | 94210 | panic | `tree_store/page_store/bitmap.rs:47:22` called `Option::unwrap()` on a `None` value | panic `tree_store/page_store/bitmap.rs:47:22` from `chonkfs-core/src/volume.rs:210:69` | `tree_store/page_store/bitmap.rs:47:22`; caller `chonkfs-core/src/volume.rs:210:69` |
| bitmap-57-9 | 94210 | panic | `tree_store/page_store/bitmap.rs:57:9` assertion failed: i < self.get_height() | panic `tree_store/page_store/bitmap.rs:57:9` from `chonkfs-core/src/volume.rs:372:5` | `tree_store/page_store/bitmap.rs:57:9`; caller `chonkfs-core/src/volume.rs:372:5` |
| bitmap-97-17 | 94210 | panic | `tree_store/page_store/bitmap.rs:97:17` range end index 4 out of range for slice of length 1 | panic `tree_store/page_store/bitmap.rs:97:17` from `chonkfs-meta/src/lib.rs:415:10` | `tree_store/page_store/bitmap.rs:97:17`; caller `chonkfs-meta/src/lib.rs:415:10` |
| btree-1112-22 | 12290 | panic | `tree_store/btree.rs:1112:22` internal error: entered unreachable code | panic `tree_store/btree.rs:1112:22` from `chonkfs-meta/src/lib.rs:415:10` | `tree_store/btree.rs:1112:22`; caller `chonkfs-meta/src/lib.rs:415:10` |
| btree-145-18 | 94210 | panic | `tree_store/btree.rs:145:18` internal error: entered unreachable code | panic `tree_store/btree_cursor.rs:168:18` from `chonkfs-core/src/checked.rs:189:37` | `tree_store/btree.rs:145:18`; caller `chonkfs-meta/src/lib.rs:415:10` |
| btree_base-1911-33 | 94210 | panic | `tree_store/btree_base.rs:1911:33` slice index starts at 60 but ends at 3 | panic `tree_store/btree_base.rs:1911:33` from `chonkfs-meta/src/lib.rs:415:10` | `tree_store/btree_base.rs:1911:33`; caller `chonkfs-meta/src/lib.rs:415:10` |
| btree_base-1939-31 | 94210 | panic | `tree_store/btree_base.rs:1939:31` range start index 413720 out of range for slice of length 40 | panic `tree_store/btree_base.rs:1885:33` from `chonkfs-core/src/fsck.rs:311:21` | `tree_store/btree_base.rs:1939:31`; caller `chonkfs-meta/src/lib.rs:415:10` |
| btree_base-261-42 | 94210 | panic | `tree_store/btree_base.rs:261:42` range end index 2130707231 out of range for slice of length  | panic `tree_store/btree_base.rs:261:42` from `chonkfs-core/src/fsck.rs:986` | `tree_store/btree_base.rs:261:42`; caller `chonkfs-core/src/fsck.rs:986` |
| btree_base-664-19 | 94210 | panic | `tree_store/btree_base.rs:664:19` range start index 65556 out of range for slice of length 409 | panic `tree_store/btree_base.rs:664:19` from `chonkfs-core/src/fsck.rs:311:21` | `tree_store/btree_base.rs:664:19`; caller `chonkfs-core/src/fsck.rs:311:21` |
| btree_base-664-38 | 94210 | panic | `tree_store/btree_base.rs:664:38` called `Option::unwrap()` on a `None` value | panic `tree_store/btree_base.rs:664:38` from `chonkfs-meta/src/lib.rs:415:10` | `tree_store/btree_base.rs:664:38`; caller `chonkfs-meta/src/lib.rs:415:10` |
| btree_base-669-31 | 94210 | panic | `tree_store/btree_base.rs:669:31` range start index 67108864 out of range for slice of length  | panic `tree_store/btree_base.rs:669:31` from `chonkfs-core/src/checked.rs:189:37` | `tree_store/btree_base.rs:669:31`; caller `chonkfs-core/src/checked.rs:189:37` |
| btree_cursor-168-18 | 94210 | panic | `tree_store/btree_cursor.rs:168:18` internal error: entered unreachable code | panic `tree_store/btree_cursor.rs:168:18` from `chonkfs-meta/src/lib.rs:415:10` | `tree_store/btree_cursor.rs:168:18`; caller `chonkfs-meta/src/lib.rs:415:10` |
| btree_cursor-234-10 | 94210 | panic | `tree_store/btree_cursor.rs:234:10` cursor entry must exist | panic `tree_store/btree_cursor.rs:234:10` from `chonkfs-core/src/checked.rs:189:37` | `tree_store/btree_cursor.rs:234:10`; caller `chonkfs-core/src/checked.rs:189:37` |
| btree_cursor-270-51 | 94210 | panic | `tree_store/btree_cursor.rs:270:51` attempt to subtract with overflow | panic `tree_store/btree_cursor.rs:258:10` from `chonkfs-core/src/checked.rs:189:37` | `tree_store/btree_cursor.rs:270:51`; caller `chonkfs-core/src/checked.rs:189:37` |
| btree_iters-35-28 | 94210 | panic | `tree_store/btree_iters.rs:35:28` range end index 838861084 out of range for slice of length 4 | panic `tree_store/btree_iters.rs:35:28` from `chonkfs-core/src/checked.rs:189:37` | `tree_store/btree_iters.rs:35:28`; caller `chonkfs-core/src/checked.rs:189:37` |
| btree_iters-47-42 | 94210 | panic | `tree_store/btree_iters.rs:47:42` range end index 131395 out of range for slice of length 4096 | panic `tree_store/btree_base.rs:261:42` from `chonkfs-core/src/fsck.rs:1009:52` | `tree_store/btree_iters.rs:47:42`; caller `chonkfs-meta/src/lib.rs:415:10` |
| btree_mutator-255-38 | 565250 | panic | `tree_store/btree_mutator.rs:255:38` attempt to subtract with overflow | no panic (debug-assert/overflow only) | `tree_store/btree_mutator.rs:255:38`; caller `chonkfs-core/src/volume.rs:210:69` |
| buddy_allocator-136-52 | 94210 | panic | `tree_store/page_store/buddy_allocator.rs:136:52` range end index 134217956 out of range for slice of length 6 | panic `tree_store/page_store/buddy_allocator.rs:136:52` from `chonkfs-meta/src/lib.rs:415:10` | `tree_store/page_store/buddy_allocator.rs:136:52`; caller `chonkfs-meta/src/lib.rs:415:10` |
| buddy_allocator-267-17 | 73730 | panic | `tree_store/page_store/buddy_allocator.rs:267:17` assertion failed: self.record_alloc_inner(page, order) | panic `tree_store/page_store/buddy_allocator.rs:267:17` from `chonkfs-meta/src/lib.rs:415:10` | `tree_store/page_store/buddy_allocator.rs:267:17`; caller `chonkfs-meta/src/lib.rs:415:10` |
| buddy_allocator-275-21 | 167938 | panic | `tree_store/page_store/buddy_allocator.rs:275:21` assertion failed: self.record_alloc_inner(page, order) | panic `tree_store/page_store/buddy_allocator.rs:275:21` from `chonkfs-meta/src/lib.rs:415:10` | `tree_store/page_store/buddy_allocator.rs:275:21`; caller `chonkfs-meta/src/lib.rs:415:10` |
| buddy_allocator-306-25 | 94210 | panic | `tree_store/page_store/buddy_allocator.rs:306:25` assertion failed: !found | panic `tree_store/page_store/bitmap.rs:384:9` from `chonkfs-meta/src/lib.rs:330:34` | `tree_store/page_store/buddy_allocator.rs:306:25`; caller `chonkfs-meta/src/lib.rs:330:34` |
| buddy_allocator-441-9 | 94210 | panic | `tree_store/page_store/buddy_allocator.rs:441:9` assertion failed: self.get_order_free_mut(order).get(page_nu | abort (SIGABRT): panic in a redb Drop while unwinding (`WritablePage::drop`, cached_file.rs:45 poison unwrap) | `tree_store/page_store/buddy_allocator.rs:441:9`; caller `chonkfs-core/src/volume.rs:372:5` |
| cached_file-657-17 | 94210 | panic | `tree_store/page_store/cached_file.rs:657:17` assertion `left == right` failed   left: 4096  right: 8192 | no panic (debug-assert/overflow only) | `tree_store/page_store/cached_file.rs:657:17`; caller `chonkfs-meta/src/lib.rs:415:10` |
| cached_file-772-13 | 577538 | panic | `tree_store/page_store/cached_file.rs:772:13` assertion `left == right` failed | preflight, release build: integrity check false | `tree_store/page_store/cached_file.rs:772:13`; caller `chonkfs-core/src/volume.rs:217:69` |
| core-mod-1134-5 | 577538 | panic | `core/num/mod.rs:1134:5` attempt to multiply with overflow (a `u64` multiply inlined into redb) | panic `tree_store/page_store/buddy_allocator.rs:235:28` from `chonkfs-meta/src/lib.rs:415:10` | `tree_store/page_store/region.rs:185:35`; caller `chonkfs-meta/src/lib.rs:415:10` |
| page_manager-1286-9 | 94210 | panic | `tree_store/page_store/page_manager.rs:1286:9` assertion failed: self.allocated_pages.lock().unwrap().inser | no panic (debug-assert/overflow only) | `tree_store/page_store/page_manager.rs:1286:9`; caller `chonkfs-meta/src/lib.rs:415:10` |
| page_manager-1731-76 | 577538 | panic | `tree_store/page_store/page_manager.rs:1731:76` called `Result::unwrap()` on an `Err` value: TryFromSliceError(()) | preflight, release build: panic (exit 101) | `tree_store/page_store/page_manager.rs:1731:76`; caller `chonkfs-meta/src/lib.rs:418:10` |
| page_manager-1749-18 | 577538 | panic | `tree_store/page_store/page_manager.rs:1749:18` called `Option::unwrap()` on a `None` value | panic `tree_store/page_store/page_manager.rs:1749:18` from `chonkfs-meta/src/lib.rs:415:10` | `tree_store/page_store/page_manager.rs:1749:18`; caller `chonkfs-meta/src/lib.rs:415:10` |
| page_manager-2232-13 | 94210 | panic | `tree_store/page_store/page_manager.rs:2232:13` assertion failed: self.allocated_pages.lock().unwrap().inser | abort (SIGABRT): panic in a redb Drop while unwinding (`WritablePage::drop`, cached_file.rs:45 poison unwrap) | `tree_store/page_store/page_manager.rs:2232:13`; caller `chonkfs-core/src/inode.rs:153:23` |
| page_manager-364-53 | 94210 | panic | `tree_store/page_store/page_manager.rs:364:53` index out of bounds: the len is 1 but the index is 2 | panic `tree_store/page_store/page_manager.rs:364:53` from `chonkfs-meta/src/lib.rs:330:34` | `tree_store/page_store/page_manager.rs:364:53`; caller `chonkfs-meta/src/lib.rs:330:34` |
| region-183-21 | 94210 | panic | `tree_store/page_store/region.rs:183:21` assertion failed: new_region.num_pages() >= allocator.len() | panic `tree_store/page_store/region.rs:183:21` from `chonkfs-meta/src/lib.rs:415:10` | `tree_store/page_store/region.rs:183:21`; caller `chonkfs-meta/src/lib.rs:415:10` |
| region-56-40 | 94210 | panic | `tree_store/page_store/region.rs:56:40` range end index 4040 out of range for slice of length 4036 | panic `tree_store/page_store/region.rs:56:40` from `chonkfs-meta/src/lib.rs:415:10` | `tree_store/page_store/region.rs:56:40`; caller `chonkfs-meta/src/lib.rs:415:10` |
| region-64-22 | 94210 | panic | `tree_store/page_store/region.rs:64:22` range end index 64192 out of range for slice of length 4036 | panic `tree_store/page_store/region.rs:64:22` from `chonkfs-meta/src/lib.rs:415:10` | `tree_store/page_store/region.rs:64:22`; caller `chonkfs-meta/src/lib.rs:415:10` |
| table_tree-212-18 | 94210 | panic | `tree_store/table_tree.rs:212:18` called `Option::unwrap()` on a `None` value | panic `tree_store/table_tree.rs:359:65` from `chonkfs-core/src/volume.rs:210:69` | `tree_store/table_tree.rs:212:18`; caller `chonkfs-meta/src/lib.rs:415:10` |
| table_tree_base-366-9 | 94210 | panic | `tree_store/table_tree_base.rs:366:9` assertion failed: data.len() > 22 | panic `tree_store/table_tree_base.rs:368:43` from `chonkfs-meta/src/lib.rs:415:10` | `tree_store/table_tree_base.rs:366:9`; caller `chonkfs-meta/src/lib.rs:415:10` |
| table_tree_base-369-9 | 94210 | panic | `tree_store/table_tree_base.rs:369:9` assertion failed: !legacy | panic `tree_store/table_tree_base.rs:369:9` from `chonkfs-core/src/volume.rs:372:5` | `tree_store/table_tree_base.rs:369:9`; caller `chonkfs-meta/src/lib.rs:415:10` |
| table_tree_base-393-24 | 94210 | panic | `tree_store/table_tree_base.rs:393:24` index out of bounds: the len is 42 but the index is 42 | panic `tree_store/table_tree_base.rs:48:18` from `chonkfs-core/src/fsck.rs:1009:52` | `tree_store/table_tree_base.rs:393:24`; caller `chonkfs-meta/src/lib.rs:415:10` |
| table_tree_base-439-50 | 94210 | panic | `tree_store/table_tree_base.rs:439:50` range end index 4294967359 out of range for slice of length  | panic `tree_store/table_tree_base.rs:48:18` from `chonkfs-core/src/fsck.rs:279:19` | `tree_store/table_tree_base.rs:439:50`; caller `chonkfs-meta/src/lib.rs:415:10` |
| table_tree_base-48-18 | 94210 | panic | `tree_store/table_tree_base.rs:48:18` internal error: entered unreachable code | panic `types.rs:721:36` from `chonkfs-meta/src/lib.rs:93:14` | `tree_store/table_tree_base.rs:48:18`; caller `chonkfs-meta/src/lib.rs:415:10` |
| transactions-235-18 | 65538 | panic | `transactions.rs:235:18` internal error: entered unreachable code | panic `transactions.rs:235:18` from `chonkfs-meta/src/lib.rs:415:10` | `transactions.rs:235:18`; caller `chonkfs-meta/src/lib.rs:415:10` |
| transactions-89-37 | 94210 | panic | `transactions.rs:89:37` range end index 2 out of range for slice of length 0 | preflight, release build: integrity check false | `transactions.rs:89:37`; caller `chonkfs-meta/src/lib.rs:418:10` |
| types-104-60 | 94210 | panic | `types.rs:104:60` index out of bounds: the len is 0 but the index is 0 | panic `tree_store/table_tree_base.rs:48:18` from `chonkfs-core/src/fsck.rs:279:19` | `types.rs:104:60`; caller `chonkfs-meta/src/lib.rs:415:10` |
| types-105-54 | 94210 | panic | `types.rs:105:54` called `Result::unwrap()` on an `Err` value: Utf8Error { val | panic `types.rs:105:54` from `chonkfs-core/src/volume.rs:372:5` | `types.rs:105:54`; caller `chonkfs-meta/src/lib.rs:415:10` |
| types-43-18 | 94210 | panic | `types.rs:43:18` internal error: entered unreachable code | panic `tree_store/table_tree_base.rs:48:18` from `chonkfs-core/src/fsck.rs:279:19` | `types.rs:43:18`; caller `chonkfs-meta/src/lib.rs:415:10` |
| types-721-36 | 94210 | panic | `types.rs:721:36` called `Result::unwrap()` on an `Err` value: Utf8Error { val | panic `types.rs:721:36` from `chonkfs-meta/src/lib.rs:415:10` | `types.rs:721:36`; caller `chonkfs-meta/src/lib.rs:415:10` |

## repair (M5 M3 step 10, 2026-11-07, redb 4.3.0)

Found by the 600 s `repair` campaign (5 workers, 155,008 executions) and its 60 s smoke. The target seals redb bytes into an image like `volume` (input `[flags][damage count][damage selectors][features][redb bytes]`), so its findings are redb panics again; the campaign made 16 artifacts, all inside redb-4.3.0 (none in chonkfs code, none an oracle abort of the target). 15 are sites already parked under `volume` (`table_tree_base-369-9`, `btree_base-261-42`, `btree-1112-22`, `btree-145-18`, `bitmap-282-9`); one site is new and parked here as the raw `repair` input. It is **not** a `volume` repro: it panics in redb's drop at the end of the read-only `Volume::close` after the target's read walk (up to 512 KiB of each of 16 files), which the preflight's 64 KiB walk does not read, so `preflight.rs` does not replay it and nothing in `cargo test` opens it.

| file | bytes | kind | signature (debug build) | release behaviour | redb location; chonkfs caller |
|---|---|---|---|---|---|
| region-81-32 | 565257 | panic | `tree_store/page_store/region.rs:81:32` index out of bounds: the len is 0 but the index is 0 | not measured (driver build only) | `tree_store/page_store/region.rs:81:32`; caller `chonkfs-meta/src/lib.rs:400:9` (`Meta::close_with_len`, from `Volume::close`) |
