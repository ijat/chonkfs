# Regressions

One directory per target (`regressions/<target>/`, a name from `TARGETS`),
holding the minimized input of every finding that was fixed in chonkfs. Each
file is the raw bytes the target takes. `tests/replay.rs` runs every file
through its target on every `cargo test`, so a fixed finding stays fixed.

Name a file after what it triggered (`oversized-readdir`, not a hash), and
commit it in the same change as the fix. Create the directory with the first
file.
