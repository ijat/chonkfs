# fuzz/

libFuzzer driver for the fuzz targets in `crates/chonkfs-fuzz`: every parser
of untrusted input in chonkfs. Why and what it found: DECISIONS.md → "M5 M1".

This is its own cargo workspace with its own `Cargo.lock` (`libfuzzer-sys`
pinned `=0.4.13`), listed in the root `exclude`. So `cargo build --workspace`,
clippy and `cargo test --workspace` never compile libFuzzer, and the root
lockfile never contains it. Only `run.sh build` builds it.

## Toolchain

The pinned stable 1.92.0 (`rust-toolchain.toml`). No nightly, no `cargo-fuzz`,
no sanitizer: `run.sh build` passes the sancov flags (`-Cpasses=sancov-module`,
inline 8-bit counters, PC table, trace-compares) to one `cargo build` and an
explicit `--target`, which keeps them off build scripts. The release profile
keeps `debug-assertions` and `overflow-checks` on: an overflow or a failed
debug assertion in chonkfs code is a finding (re-run it with both off to say
what a release build does). Limits per input: `-timeout=10`,
`-rss_limit_mb=2048`.

## Commands (`fuzz/run.sh`, from anywhere in the repo)

| command | does |
|---|---|
| `build` | builds every driver binary into `fuzz/target/<host>/release/` |
| `seed` | writes the seed corpora to `fuzz/corpus/<target>/` (derived from the golden images at run time; no binary copies in git) |
| `canary` | checks the harness against known-bad inputs: a panic must be reported as a crash, a hang as a timeout, an OOM as out-of-memory, and fork mode must run on past a crash and keep its artifact. Run it first; if it fails, no result of the other commands can be trusted |
| `smoke [secs=60]` | every target for `secs` on its corpus, prints first and last coverage and exec/s; a target that reports a finding is continued in fork mode so its throughput is still measured |
| `campaign <target> [secs=1800] [workers=5]` | one target in fork mode (`-fork=N -ignore_crashes=1 -ignore_timeouts=1 -ignore_ooms=1`), so one run collects every finding |
| `repro <target> <file>` | runs one input once |

Output goes to `fuzz/logs/`, findings to `fuzz/artifacts/<target>/`,
corpora to `fuzz/corpus/<target>/`; all gitignored along with `fuzz/target/`.
The script writes and removes files only under those four directories and
never touches a mount. **Do not run a fuzzer while a gated mount suite or a
benchmark runs** (a campaign takes 5 of the cores).

`repro` is a single-file libFuzzer run: it shows a panic or timeout but writes
no artifact and does not enforce the RSS limit. To reproduce an out-of-memory
input, put it in a directory and run the driver binary on the directory.

## Targets

`header` (the A/B headers), `key_file` (the content of a key file and a typed
recovery code; it aborts if an accepted code doesn't read back as shown),
`sealed` (key slot records, sealed structural records and sealed pieces, under
the fixed keys of the encrypted golden image; it aborts if a slot isn't kept as
read or sealed data doesn't open to itself), `records` (allocator state and metadata page
table), `rows` (every row decoder of the file system tables, the recovery
row included), `pack` (the decoded bytes of a pack), `recovery` (Reed-Solomon
reconstruction: a round trip with seeded damage, and crafted blocks, parity
and hashes; it aborts if `reconstruct` returns bytes that aren't the pack or
loses a pack with at most m damaged blocks), `meta_block` (a coded metadata
block), `volume` (redb bytes sealed into a valid image on a `SimDisk`, with
the `recovery` bit when the features byte has bit 2, then `Meta`/`Volume`
open read-only and writable, a bounded walk, a bounded scan of `fs.recovery`,
truncate, squeeze, compaction and fsck), `image` (a whole image through
`Store::open` with resealed headers, rollback 0-8) and `repair` (a whole image, or redb bytes sealed as in `volume`, plus up
to 32 selectors that flip or make unreadable blocks of it; a read-only walk
that self-heals, a dry-run scrub and a repairing scrub on `SimDisk` copies. It
aborts if a read of the damaged or scrubbed image returns other bytes than the
undamaged image's, if the walk or the dry run writes, if the scrub changes a
byte outside the header slots, the tail copy and the extents it reports, or if
an extent it reports restored doesn't read back verified). Volumes and stores
live in memory; no target does host I/O.

## Adding a target

1. A `fn(&[u8])` in `crates/chonkfs-fuzz/src/targets/` that never panics, hangs
   or allocates without bound on any input, and returns normally; export it
   from `targets/mod.rs`.
2. An entry in `TARGETS` (`crates/chonkfs-fuzz/src/lib.rs`) and its seeds in
   `seeds::seeds` (derived from the golden images, never copied bytes). The
   replay test in `cargo test` then runs it on every seed and regression.
3. `fuzz/fuzz_targets/<name>.rs` (copy `header.rs`) and a `[[bin]]` for it in
   `fuzz/Cargo.toml`; the replay test fails if a target has no driver binary.
4. Its name in `TARGETS` and a `-max_len` case in `fuzz/run.sh`.
5. `run.sh seed`, `build`, `canary`, then `smoke`.

## Regressions and parked findings

- **`crates/chonkfs-fuzz/regressions/<target>/`**: the minimized input of
  every finding that was fixed in chonkfs. Replayed by `cargo test` on every
  run. Commit it with the fix, named after what it triggered.
- **`crates/chonkfs-fuzz/parked/<target>/`**: repros of faults inside redb
  (65 files, all `volume`; its README has the table). No in-process test
  reads them, because one may hang, abort or exhaust memory. They are replayed
  only through the real binary by `crates/chonkfs-cli/tests/preflight.rs`,
  where the preflight child takes the crash and its deadline bounds a hang.
  To look at one by hand, seal it into an image (`targets::seal_volume_image`)
  and run `chonkfs __preflight IMAGE --rehearse` bounded in time (CLAUDE.md
  T3).
