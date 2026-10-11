# Spike R2 — mount-layer bake-off

One in-memory file system (`src/memfs.rs`) behind two adapters, benchmarked against plain APFS on a real dev tree.

| Adapter | Path | Needs |
|---|---|---|
| NFS loopback | `src/nfs_adapter.rs` (crate `nfsserve` 0.11) | nothing installed; `mount_nfs` as a normal user |
| macFUSE, FSKit backend | `src/fuse_hl.c` (libfuse2 high-level API) → `src/fuse_c.rs` (C ABI) | macFUSE ≥ 5.x, its FSKit extension enabled; **no reboot, no kext** |

The `fuser` crate was dropped: on macOS it drives the FUSE device itself and fails with macFUSE's FSKit backend ("Unspecified Error"). libfuse's own `fuse_main` works.

## Run
```sh
cargo build --release
./bench.sh <source-tree> apfs|nfs|fuse [runs]   # TSV: kind, run, step, seconds, exit code
```
Steps: copy-in, find ×2, `du`, read-all (`tar`), `rg -uu`, `git status`, `tsc --noEmit`, `vite build`, `rm -rf`.
Caveats: memfs lives in RAM (measures mount overhead only); no cold-cache runs (the macOS `purge` needs sudo); NFS has no xattrs, so `cp -R` creates AppleDouble `._` files.
