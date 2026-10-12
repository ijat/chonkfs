<p align="center">
  <img src="branding/mascot.jpg" alt="chonkfs mascot: a cute chubby orange cat sitting in a cardboard box labelled chonkfs" width="320">
</p>

<h1 align="center">chonkfs</h1>

<p align="center">
  <b>A folder that takes up less space and still works like a folder.</b><br>
  One <code>.chonk</code> file you mount like a drive. Everything inside is compressed by file type,
  stored once, and protected against corruption, and your tools never notice.
</p>

> [!WARNING]
> **chonkfs is early in development. There is no usable release yet.** The crash-safe container
> and `chonkfs create` / `chonkfs check` exist; nothing can be mounted or stored in an image yet.
> Numbers below are goals or estimates until benchmarks are published.

## Why

Dev folders are fat: `node_modules` in every project, `target/` and `DerivedData` build output,
old projects you might reopen one day. macOS has no NTFS-style "compress this folder" switch,
and the alternatives each miss something:

| | zip / 7z | APFS compression | NTFS compression | VeraCrypt / ZFS in a file | **chonkfs** |
|---|---|---|---|---|---|
| Work inside it live (git, IDE, builds) | ❌ extract first | ✅ | ✅ | ✅ | ✅ |
| Strong, per-file-type compression | one codec | weak, manual | weak (LZNT1) | none / one codec | ✅ |
| New files compressed automatically | n/a | ❌ | ✅ | ZFS only | ✅ |
| Duplicates stored once | ❌ | ❌ | ❌ | ZFS only (RAM-hungry) | ✅ |
| Detects and repairs corruption | ❌ | ❌ | ❌ | ZFS with extra disks | ✅ |
| Image file shrinks when you delete | ❌ | n/a (not a file) | n/a (not a file) | ❌ | ✅ |
| One portable file | ✅ | ❌ | ❌ | ✅ | ✅ |
| Works on a Mac without a kernel extension | ✅ | ✅ | ❌ (no NTFS write) | VeraCrypt via macFUSE; ZFS needs a kext | ✅ (macFUSE FSKit backend) |

## How it works (planned)

- **One image file.** `chonkfs create work.chonk`, then mount it by double-clicking or with `chonkfs mount`. It grows as needed and shrinks after deletes.
- **Fast now, small later.** Writes get light, fast compression so builds and `git checkout` stay quick. Data that stops changing is recompressed hard in the background ("squeeze") while you're idle.
- **Smart per file type.** Detected from the file's contents: source and text get zstd/LZMA with trained dictionaries, executables get an executable filter, and already-compressed media is stored as-is. Nothing is ever stored larger than the original.
- **Tiny files packed together.** Thousands of small files share compressed blocks, where most of a dev folder's savings come from.
- **Duplicates stored once.** Twelve copies of the same package take the space of one; each copy still behaves as an independent file.
- **Paranoid about your data.** Append-only, crash-safe commits (`F_FULLFSYNC`), checksums on every block, metadata stored twice, 5% recovery data by default, and `chonkfs scrub` to verify and repair.
- **Built to last.** Feature-flagged on-disk format: newer versions always open older images, and upgrades are never silent.

Rough expectation for a typical 200 GB dev folder: about **half the size**. That's an estimate, not a measurement: dependencies and build output shrink a lot, while git history and media barely shrink.

## Requirements (planned)

- macOS 27 or later (Linux and Windows adapters come later; the core is OS-neutral).
- [macFUSE](https://macfuse.github.io/) 5.x with its **FSKit backend** enabled. No kernel extension and no reboot. Enable it in *System Settings → General → Login Items & Extensions → By Category → File System Extensions*.

## Roadmap

1. ~~Design and mount-layer spikes~~ ✅
2. ~~Core store: single-file container, crash-safe commits, metadata, `create` / `check`~~ ✅
3. File-system core + libfuse adapter, POSIX tests, benchmarks
4. Compression pipeline: type detection, packing, deduplication, squeeze
5. Sync-friendly split images: ~512 MB slices so Syncthing/Dropbox only rescan and send what changed
6. Safety: recovery data, scrub, rollback, fuzzing
7. `chonkfs.app`: double-click mounting and a menu bar item
8. Later: encryption, snapshots, JPEG/zip recompression, NFS add-on, parity across slices, Linux, Windows

## Building

```sh
cargo build --release          # binary: target/release/chonkfs
chonkfs create work.chonk      # new empty image
chonkfs check work.chonk       # verify headers, every metadata copy, allocator, database
```

## Docs

- [`DESIGN.md`](DESIGN.md): the full design (format, compression, safety, UX, risks).
- [`DECISIONS.md`](DECISIONS.md): every decision and spike finding, with reasons.
- [`FORMAT.md`](FORMAT.md): the on-disk format spec.
- [`STATE.md`](STATE.md): where development is and what's next.
- [`spikes/`](spikes/): experiments behind the mount-layer choice.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT), at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in this project, as defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.
