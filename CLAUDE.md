# chonkfs

A single-file, mountable, heavily compressed volume, like a VeraCrypt container but compressing instead of encrypting (encryption comes later). Mac first. Rust core with a thin mount adapter per OS.

## Read first, every session
1. **`STATE.md`:** where work stopped and what to do next. Update it whenever you stop.
2. **`DECISIONS.md`:** settled decisions and findings. Don't re-open them unless the user asks.
3. **`DESIGN.md`:** the full design (format, compression, safety, UX, risks, milestones). Claims tagged UNVERIFIED haven't been checked; verify before relying on them.

## Layout
```
DECISIONS.md   decisions log + spike findings (append, don't rewrite history)
DESIGN.md      design doc
FORMAT.md      on-disk format spec (keep in sync with crates/chonkfs-format)
STATE.md       resume point for the next agent
crates/        product code (Cargo workspace; layout below)
apps/macos/     chonkfs.app: the App (own crate chonkfs-app, a workspace member outside default-members), bundle.sh, smoke.sh; macOS only
tests/fixtures/images/<version>/   golden images, read by crates/chonkfs-meta/tests/golden.rs and crates/chonkfs-core/tests/golden.rs
bench/         benchmark vs APFS (bench.sh, results/, README.md)
fuzz/          libFuzzer driver for crates/chonkfs-fuzz (own cargo workspace, run.sh, README.md); never part of the product build
spikes/        throwaway experiments, not product code (see spikes/CLAUDE.md)
```

## Hard constraints
- **Mount layer = FUSE through macFUSE's FSKit backend** (`-o backend=fskit`), using **libfuse's own C API**. Don't use the `fuser` crate on macOS: it fails with that backend ("Unspecified Error").
- **No NFS work** until the user asks. NFS loopback is a future optional add-on.
- **No own FSKit extension:** a free Personal Team can't sign the FSKit capability. Shelved unless the user gets a paid Apple Developer account.
- **No kernel extensions, never restart the machine**, and don't ask the user to reboot for chonkfs work.
- macOS 27+ only. License: MIT OR Apache-2.0.
- Durability on macOS: commits use `F_FULLFSYNC`; a plain `fsync` isn't enough.

## Environment facts (checked 2026-10-12; macOS updated to 27.2 by 2026-10-29)
- macOS 27.2 (was 27.0.1 when checked), Apple Silicon, Xcode 27.0, cargo 1.92, XcodeGen 2.46 (Homebrew).
- macFUSE 5.4.0 is installed; its FSKit extension is enabled, but under heavy mount load (gated suites) it can drop out for ~25 s or stay off (STATE.md → "Where the App (M1) stands"): before blaming a gated mount failure on code, check `/usr/bin/log show` for `fsmodule.macfuse not enabled`. Headers are in `/usr/local/include/fuse` and `/usr/local/include/fuse3`, libraries in `/usr/local/lib`.
- To enable a third-party FSKit extension in System Settings, use **General → Login Items & Extensions → By Category → File System Extensions**. The toggle in the "By App" list doesn't stay on in macOS 27.0.1.
- Debug FSKit/macFUSE with `/usr/bin/log show …` (in zsh, plain `log` is a builtin) and `pluginkit -mA -p com.apple.fskit.fsmodule`.

## Engineering standards
The user expects idiomatic best practice, clean code, a sound project structure and extension points that make future add-ons (NFS, encryption, new codecs, Linux/Windows, snapshots) cheap. Concretely:

**Target workspace layout** (create crates as milestones need them, keep the boundaries; built so far: format, store, meta, codec, vfs, core, registry, mount-fuse, cli, fuzz, app):
```
crates/
  chonkfs-format/      on-disk types + (de)serialization, versioning, feature flags; no I/O
  chonkfs-store/       container file: headers, extents, allocator, commit, compaction
  chonkfs-meta/        metadata B-tree (redb StorageBackend over chonkfs-store)
  chonkfs-codec/       Codec trait + registry, type detection, packing, dedup
  chonkfs-vfs/         OS-neutral file-system trait + types (the only API adapters see)
  chonkfs-core/        implements chonkfs-vfs on store + meta + codec; squeeze, scrub
  chonkfs-mount-fuse/  libfuse adapter (C shim + safe Rust wrapper); all FUSE unsafe lives here
  chonkfs-mount-nfs/   future add-on, behind a cargo feature
  chonkfs-cli/         `chonkfs` binary (clap)
  chonkfs-registry/    the CLI-App contract: key=value codecs (registry, status), names, shared constants; leaf, no workspace dependency
  chonkfs-fuzz/        fuzz targets + golden-derived seeds, replayed by cargo test (outside default-members; driver in fuzz/)
apps/macos/          chonkfs.app: the App (Rust on luneui-rs; bundle.sh, smoke.sh), drives the bundled CLI
```
- **Dependencies point inward only:** adapters/cli → core → (store, meta, codec) → format. Nothing depends on an adapter. Mount adapters only see `chonkfs-vfs`.
- **Extension points are traits with registries**, not `match` trees spread across crates:
  - `Codec` (id, detect/score, compress, decompress), registered by id.
  - `MountBackend` (FUSE now; NFS, own FSKit, WinFsp later).
  - A block-transform stage between codec and store, so encryption slots in later without touching codecs.
  - On-disk codec ids and feature bits are stable and never reused.
- **Errors:** `thiserror` enums in library crates, `anyhow` only in binaries. No `unwrap`/`expect`/`panic!` in library code paths except provable invariants with a comment. Map to errno only at the adapter edge.
- **Unsafe:** only in FFI/adapter crates. Every block gets a `// SAFETY:` comment; the safe wrapper upholds the invariants.
- **Quality gates** before calling work done: `cargo fmt --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`, `cargo test --release -p chonkfs-core --test crash_squeeze`. Unit tests next to the code; crash, fuzz and property tests (`proptest`) for format/store/core; integration tests mount a real volume. Run the gates with `CHONKFS_REQUIRE_FUSE=1` (a missing libfuse3 is then a build error instead of a stub adapter) on this Mac; CI builds the stub. `chonkfs-app` builds its GUI only on macOS (on Linux it is a stub `main` with no GUI dependencies, so the Linux stub gate compiles none of the toolkit); `apps/macos/bundle.sh` builds the bundle and `apps/macos/smoke.sh` is the one live run of the App (in a logged-in GUI session, announced first; never launch the App binary by hand otherwise).
- **Mount tests** are `#[ignore]` and need `CHONKFS_MOUNT_TESTS=1`, one at a time: `CHONKFS_MOUNT_TESTS=1 cargo test -p chonkfs-cli --test posix --test e2e --test mount -- --ignored --test-threads=1` and `-p chonkfs-mount-fuse --test smoke` (same flags), and `cargo build -p chonkfs-cli && CHONKFS_MOUNT_TESTS=1 cargo test -p chonkfs-app --test mount -- --ignored --test-threads=1` (the App's test drives `target/<profile>/chonkfs`, so build the CLI first). `e2e` also needs `CHONKFS_FSX=<path to fsx 0.3.2>` (installed outside the repo, see `crates/chonkfs-cli/tests/e2e.rs`). Run the gated suites ≥ 5 times in a row after touching the mount path: some bugs only show on the third run.
- **Style:** small modules with one job, descriptive names, doc comments (`///`) on public items explaining *why*, no dead code or commented-out code, no premature generalisation beyond the extension points above.
- **Logging:** `tracing` (structured), no `println!` in libraries.
- **Format changes:** follow DECISIONS.md → Versioning & upgrades. Add a feature bit (compat/ro_compat/incompat, chosen honestly), never reuse ids, never remove a decoder, update `FORMAT.md` and DESIGN.md §4, and add a golden fixture image in the same change. Never auto-upgrade an image on mount.

## Conventions
- Rust 2024 edition rules: `#[unsafe(no_mangle)]`, `unsafe extern "C" {}`.
- Unmount everything you mounted and stop background servers before you finish.
- **Mount safety (a wedged mount can only be cleared by the user; DECISIONS.md → Milestone 3, P18):**
  - **T1** Never SIGKILL or SIGSTOP a process that serves a mount. Stop daemons with `chonkfs eject`, `/sbin/umount <mnt>`, or SIGTERM/SIGINT.
  - **T2** Never run `diskutil` on a chonkfs mount point or a path inside one (it can target the system volume).
  - **T3** Run every command that may touch a mount whose daemon could be dead (`umount`, `mount` with no arguments, `df`, `stat`/`ls` of the mount point) with a bounded wait (≤ 10 s): start it in the background with output to a file, poll `kill -0 <pid>`, and on timeout send one SIGTERM and return without `wait`ing (see `bounded` in `bench/bench.sh`). A process stuck in uninterruptible sleep ignores every signal, so `alarm`/`timeout`-style wrappers, a blocking `wait`, or a pipe/`$(…)` reading its output all hang with it. A timeout means wedged: stop and report the stuck pid; no retry, no `umount -f` without a live daemon, no killing system processes, no reboot.
- Benchmark claims need numbers from `bench/bench.sh` against an APFS baseline; sanity-check implausibly fast results.
