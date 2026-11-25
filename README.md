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
> **chonkfs is early in development; v0.4.0 is a pre-release, not for data you can't lose.** You can
> create an image, mount it read-write through macFUSE (macOS) or libfuse3 (Linux x86_64), use it like a folder (git, builds and `fsx`
> run inside it) and eject it, with crash-safe commits. Files are compressed, packed and
> deduplicated by "squeeze" (background while mounted, or `chonkfs squeeze` on an unmounted image).
> chonkfs is far slower than APFS on metadata-heavy work (see [Performance](#performance-today)). Compression numbers below are measurements only where they
> say so; the rest are goals.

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
| Detects and repairs corruption | ❌ | ❌ | ❌ | ZFS with extra disks | detects ✅; repairs from a mirror copy or recovery data ✅ (`chonkfs scrub`, packs and metadata) |
| Image file shrinks when you delete | ❌ | n/a (not a file) | n/a (not a file) | ❌ | ✅ (`squeeze --compact`) |
| One portable file | ✅ | ❌ | ❌ | ✅ | ✅ |
| Works on a Mac without a kernel extension | ✅ | ✅ | ❌ (no NTFS write) | VeraCrypt via macFUSE; ZFS needs a kext | ✅ (macFUSE FSKit backend) |

## How it works

- **One image file.** `chonkfs create work.chonk`, then mount it by double-clicking or with `chonkfs mount`. It grows as needed; `chonkfs squeeze --compact` (unmounted) shrinks it to its live data at once, at the price of the older rollback slots.
- **Fast now, small later.** Writes land as plain blocks, so builds and `git checkout` stay quick. Data that stops changing is compressed hard in the background ("squeeze") while you're idle, or on demand with `chonkfs squeeze`.
- **Smart per file type.** Detected from the file's contents: source and text get zstd-19 (and LZMA at the `max` level), ARM64 executables an executable filter, and already-compressed media is stored as-is. Nothing is ever stored larger than the original. (Trained dictionaries are not built yet.)
- **Tiny files packed together.** Thousands of small files share compressed blocks, where most of a dev folder's savings come from.
- **Duplicates stored once.** Twelve copies of the same package take the space of one, found when squeeze runs (identical files and identical 1 MiB blocks); each copy still behaves as an independent file.
- **Paranoid about your data.** Append-only, crash-safe commits (`F_FULLFSYNC`), checksums on every block, metadata stored twice, and 5% recovery data per pack by default (`squeeze` writes it, `chonkfs check` verifies it). `chonkfs scrub` repairs damage from it (and from the second copy of the metadata), and reads of a damaged pack are served from the recovery data meanwhile. Data squeeze hasn't packed yet has no recovery data: damage there is found and named, not repaired.
- **Built to last.** Feature-flagged on-disk format: newer versions always open older images, and upgrades are never silent.

Rough expectation for a typical 200 GB dev folder: about **half the size**. That's an estimate, not a measurement: dependencies and build output shrink a lot, while git history and media barely shrink.

## Requirements

- **macOS:** macOS 27 or later, Apple Silicon. [macFUSE](https://macfuse.github.io/) 5.x with its **FSKit backend** enabled (5.5.0 is installed on the development Mac; 5.4.0 was the first tested). No kernel extension and no reboot. Enable it in *System Settings → General → Login Items & Extensions → By Category → File System Extensions*.
- **Linux:** x86_64 with libfuse3 3.17 or newer (the `fuse3` package, which provides `fusermount3`) and `/dev/fuse`; building also needs `pkg-config` and the libfuse3 headers (`libfuse3-dev`). Built and run on Debian 13 (kernel 6.12, libfuse 3.17.2); other distributions, older libfuse and other CPUs are untested. See *Linux* below.
- **Windows:** x86_64, built with Rust 1.92 (MSVC) and run on Windows 11 (build 26200). Only the command-line tool works, and there is **no mount yet**: nothing else needs installing. See *Windows* below.

## Roadmap

1. ~~Design and mount-layer spikes~~ ✅
2. ~~Core store: single-file container, crash-safe commits, metadata, `create` / `check`~~ ✅
3. ~~File-system core + libfuse adapter, POSIX tests, benchmarks~~ ✅
4. ~~Compression pipeline: type detection, packing, deduplication, squeeze~~ ✅
5. Sync-friendly split images: ~512 MB slices so Syncthing/Dropbox only rescan and send what changed (on hold)
6. ~~Safety: fuzzing and the preflight, recovery data written and checked (0.4.0), repair with `scrub`, read-path self-heal, `rollback`~~ ✅ (the benchmark of the recovery cost is still to do)
7. ~~`chonkfs.app`: double-click mounting and a menu bar item~~ ✅ (see *Using the App*)
8. ~~Linux x86_64 (libfuse3), from the same sources~~ ✅ (see *Linux*)
9. ~~Windows x86_64: the command-line tool without a mount~~ ✅ (see *Windows*)
10. Windows mount, on [Dokany](https://dokan-dev.github.io/) 2.3.1 (next)
11. Later: encryption, snapshots, JPEG/zip recompression, NFS add-on, parity across slices

## Using the App

`chonkfs.app` mounts `.chonk` images for you. It never serves a volume itself: every mount and eject runs the `chonkfs` command-line tool bundled inside it (`chonkfs.app/Contents/MacOS/chonkfs`), so each volume keeps its own daemon, and the App's state comes from the registry and status files those daemons already write. It is built with [luneui-rs](https://github.com/lune-rs/luneui-rs) and is not signed with a Developer ID (ad-hoc only).

A pre-release build (`chonkfs.app` with the CLI inside, Apple Silicon, macOS 27+) is attached to each GitHub release. It needs [macFUSE](https://macfuse.github.io) with its FSKit extension enabled (5.4.0 is the only version tested). Because the App is ad-hoc signed and not notarized, a downloaded copy is blocked by Gatekeeper: after unzipping, run `xattr -dr com.apple.quarantine chonkfs.app` (or use *System Settings → Privacy & Security → Open Anyway*). To build it yourself:

```sh
apps/macos/bundle.sh             # builds target/chonkfs.app (release build of the CLI and the App; needs macFUSE's headers)
apps/macos/bundle.sh --install   # copies it to ~/Applications/chonkfs.app and registers it with Launch Services
apps/macos/bundle.sh --uninstall # unregisters and deletes that copy and the login item's plist
```

- **First run.** The App lives in the menu bar (no Dock icon until its window is open). Open it by hand and its window shows two sections, *Images* and *Settings*. If macFUSE isn't usable yet, *Images* says so at the top and *Settings → Setup* has the steps: install macFUSE (*Get macFUSE*), enable its FSKit extension in *System Settings → General → Login Items & Extensions → By Category → File System Extensions* (*Open System Settings*), then *Check again*, which mounts and ejects a scratch image to prove it works.
- **Mounting.** Double-click a `.chonk` (or *Open With → chonkfs*). An image the App has not seen before opens the mount sheet in its window: where to mount it, and whether to mount it at start. An image it knows mounts at once at its stored location and opens the volume in Finder. *Mount a file…* in *Images* picks an image from a panel, and *Images* lists recent images (the last 20 you used, plus any that has its own location or Mount at start) with *Mount*, *Open*, *Eject*, and under *More*: *Change location…* and *Forget* (drops the App's record; the file stays). A mounted image shows its ratio and what background squeeze is doing; an unmounted one shows the ratio from its last mount, as such.
- **Where a volume mounts.** The image's own location if you set one, otherwise the default folder from *Settings* plus `/<image name>` (the App creates that one folder if it's missing), otherwise `/Volumes/<image name>`, as `chonkfs mount` does. Locations are absolute (`/…` or `~/…`). The mount command's own checks and messages decide whether the place is usable, and the App shows them next to the field.
- **Mount at start.** A per-image switch (in the list and in the sheet). Every time the App starts, the images that have it on and aren't mounted are mounted, one after another, most recently used first. One that fails says why in its row. An image whose mount didn't answer in time is left alone for the rest of the session (a stuck mount point is never hit twice); quit and reopen chonkfs to try it again.
- **Start at login.** A switch in *Settings*. It writes a LaunchAgent, `~/Library/LaunchAgents/dev.izzat.chonkfs.login.plist`, that opens the App in the menu bar at login (no window) so Mount at start runs; an image that was refused gets one more try a minute later. It is available only when the App runs from `/Applications` or `~/Applications` (use `--install`). macOS may also switch the item off under *System Settings → General → Login Items & Extensions*; the App can't read that switch, and *Settings* has a button that opens the pane.
- **Quit.** *Quit chonkfs* in the menu bar item ends only the App: volumes stay mounted, each served by its own daemon. Closing the window keeps the App in the menu bar. Eject from the App, or `chonkfs eject`, as usual.
- **Uninstall.** `bundle.sh --uninstall` removes the installed App, its Launch Services registration and the login plist. It leaves your images, the App's own state (the list of images and settings, in `~/Library/Application Support/chonkfs/app/`), its log (`~/Library/Logs/chonkfs/app.log`) and any mounts.

## Building and using

```sh
cargo build --release          # binary: target/release/chonkfs (needs macFUSE's headers, or libfuse3's on Linux, to build the mount support)
chonkfs create work.chonk      # new empty image
chonkfs import work.chonk ~/src/app   # unmounted: copy a folder in as /app, without going through a mount (optional DEST folder)
chonkfs mount work.chonk       # macOS: mounts at /Volumes/work; or: chonkfs mount work.chonk ~/some/empty/dir (Linux: the directory is required)
chonkfs status                 # what each mounted volume is doing: size, background squeeze, totals
chonkfs info work.chonk        # what an image is: uuid, features, versions, and its contents against its size (never mounts it)
chonkfs eject /Volumes/work    # unmount and wait until the image is closed (Linux: the mount point you gave)
chonkfs check work.chonk       # verify headers, every metadata copy, allocator, database, file system
chonkfs squeeze work.chonk     # unmounted: compress, pack and deduplicate everything now (--threads N)
chonkfs squeeze --compact work.chonk   # ...and shrink the file to its live data; keeps only the newest rollback slot
chonkfs upgrade work.chonk     # image made by an older chonkfs: enable the features of this version (--dry-run to look)
chonkfs scrub work.chonk       # unmounted: find damage and repair it in place (--dry-run to look; keep a backup first)
chonkfs rollback work.chonk    # list the older commits the image keeps; `rollback work.chonk 2` makes the one 2 commits back the newest
chonkfs mount work.chonk --rollback 2   # look at the image as it was 2 commits ago, read-only, changing nothing
```

`chonkfs mount` runs in the background and prints `mounted …` once the volume is live; `--foreground` serves in the terminal (Ctrl-C unmounts), `--readonly` refuses all changes, `--sync` makes every change durable before it returns (much slower), `--no-squeeze` turns off background squeeze. Logs go to `~/Library/Logs/chonkfs/` (Linux: `$XDG_STATE_HOME/chonkfs/logs`, by default `~/.local/state/chonkfs/logs`). Its exit status is 0 when mounted, 2 when it was refused or failed, and 3 when it couldn't confirm the outcome (the volume wasn't ready in time, or the serving process vanished or reported an error and kept running): the mount may still be starting or stuck, so don't retry it; the message names the log. `chonkfs info IMAGE` shows an unmounted image's uuid, features, the versions that created and last wrote it, the number of files and their total size against the image's size; it opens the image read-only in a child process after the same crash screen as `check` (exit 1 with a PROBLEM line if the metadata crashes it). For a mounted image it reads the daemon's status file instead and never touches the image or the mount point.

`chonkfs import IMAGE SOURCE [DEST]` copies a file or folder into an unmounted image as `DEST/<name>` (default `/`), like `cp -R` into the mounted volume would, but straight into the image instead of one FSKit round trip at a time: contents (zero blocks stay holes), permissions, owner, times, user flags, extended attributes, symlinks, hard links, fifos and device nodes. The name must be free; a refusal leaves the image untouched. Items it can't copy (unreadable, sockets, a name the image can't hold) are skipped with a warning and exit status 1. It commits every few seconds while it runs, so if it stops on an error, what it copied so far stays. The data lands unsqueezed; run `chonkfs squeeze` afterwards to compress it now.

Before `mount`, `squeeze` and `import` open an image (and inside `check`), chonkfs runs a short check of it in a separate process (`chonkfs __preflight`, hidden; it also reads a bounded part of the recovery table): the metadata database can crash on a crafted or damaged image, and that must not take down your command or a mounted volume. A crash or a check that takes longer than 60 s (`CHONKFS_PREFLIGHT_TIMEOUT=<seconds>` to change it) refuses the image as "damaged or crafted"; `chonkfs check` reports it as a problem. If only the integrity check fails, commands that write refuse, and `chonkfs mount --readonly` still works (with a warning) so you can copy your data out. It costs about 0.1 s on a 1 GB image. It is a screen, not a guarantee: do not mount images from sources you do not trust.

Every command says what it is doing: results on stdout, steps (`• …`) and progress on stderr. On a terminal, `squeeze`, `--compact` and `check` show a live bar (bytes done, rate, ETA, ratio so far); piped or in a log they print a progress line every 5 s instead. `-q` prints errors only (and `check`'s problems); `-v`, `-vv`, `-vvv` add info, debug and trace logs (`CHONKFS_LOG=<tracing filter>` overrides). `chonkfs status [MOUNTPOINT|IMAGE]` reads a status file each mount rewrites every 2 s: image size, last commit, whether background squeeze is waiting (and for how long), running (with its progress), up to date, off or stopped by an error, and what it squeezed so far; it never touches the mount itself, so it can't hang on a stuck one.

While a writable volume is mounted and has had no requests for 30 s, chonkfs squeezes files that haven't changed for 5 minutes: compresses, packs and deduplicates them, at most 64 MiB per pass, using half the cores. Any request stops a pass before its next step; what it finished stays. Each pass that changed something is one commit, so it takes one of the 8 rollback slots. Squeezing never changes anything you can see (names, sizes, times, contents); a write to a squeezed file turns the touched 1 MiB (at most) back into plain blocks until it is squeezed again.

`chonkfs scrub IMAGE` (the image must not be mounted) reads everything `check` reads, then repairs what has a good copy left: a metadata copy from its mirror, a pack from its recovery data (up to as many bad 4 KiB blocks as the pack has parity blocks, 5 % by default), recovery data from its pack, a header copy. It prints what it repaired, what it could not (with the files that breaks) and exits 0 when nothing `check` would flag is left, 1 when something is, 2 when it couldn't scrub; `--dry-run` writes nothing and says what it would do. **It writes in place, into your image, and a write can't be undone: keep a backup before you run it**, and run `--dry-run` first. It only writes bytes that match their recorded checksum, over space the image already uses, and a power cut during a scrub leaves an image you can scrub again; it does not touch names, contents or older commits. What it can't repair is named and left as it is: data squeeze hasn't packed yet (one copy, no recovery data; `check`'s "N of N packs protected" doesn't count it), a pack with more bad blocks than its recovery data covers, a metadata block whose two copies are both bad. A mounted volume heals damaged packs in memory as it reads them (nothing is written), and `chonkfs status` then says to eject and scrub.

`chonkfs rollback IMAGE` lists the commits an image keeps, newest first. The image keeps the last 8, and a commit comes about 1 s after activity stops and at least every 5 s while busy, so on a busy volume that reaches back seconds to minutes, not days; `squeeze --compact` keeps only 1. `chonkfs mount IMAGE --rollback N` shows the state N commits ago, read-only, without changing the file. `chonkfs rollback IMAGE N` makes that state the image itself, for when the newest commits are damaged beyond `scrub`: everything written since is gone and the space is reused by the next writes, so it can't be undone (`--dry-run` names the commits it would drop).

Space comes back in steps: deleting or squeezing frees the old data only once the 8 rollback slots have moved past it, so the file shrinks as later commits happen. `chonkfs squeeze --compact` gives it back at once by dropping every rollback slot but the newest (it says so), and leaves up to about 1 MB of slack. `chonkfs create` makes images with the `packed` feature that squeeze needs and, since 0.3.0, `compressed-meta`, which stores the metadata compressed too, and, since 0.4.0, `recovery` (unless `--recovery 0`): `squeeze` then writes Reed-Solomon parity for every pack, about 8% more space on a tree like the benchmark's at the default 5% (7.8% on the 36,067-file tree: 6.9% parity, 0.9% metadata; DECISIONS.md → "M5 M2"), and `chonkfs check` prints how many packs are protected. `scrub` and reads use that data to repair a pack. `chonkfs upgrade` adds what an older image lacks and says which older chonkfs can no longer open it afterwards (0.1.x for `packed`, 0.2.x for `compressed-meta`; for `recovery` any older chonkfs opens the image read-only only); there is no downgrade, so keep a copy if you may need one. On an upgraded image metadata is compressed as it changes, and `chonkfs squeeze --compact` converts the rest at once.

### When your data reaches the disk

chonkfs commits about 1 s after activity stops, at least every 5 s while busy, and on eject. A crash or power loss rolls the volume back to its last commit: consistent and in order, but later changes are lost. **On macOS**, `fsync`/`F_FULLFSYNC` succeed without forcing a commit, because macOS's FSKit backend doesn't pass them to FUSE file systems. Use `chonkfs eject` (or mount with `--sync`, slower) when data must be on disk now. **On Linux**, an application's `fsync`, `fdatasync` and directory `fsync` are delivered and each one commits before it returns, so a program that syncs often is as slow as one commit per call; `chonkfs eject` and `--sync` work as above.

### Known limits on macOS

- `renamex_np(RENAME_SWAP)` and `exchangedata` act as a plain rename (macFUSE 5.4 doesn't tell the file system which one was asked for).
- File permission bits are advisory: FSKit doesn't enforce them (even for the owner), so don't rely on them to keep other local users out. Whether other users can reach a mount at all was not tested. Ownership is stored. The mount is `nosuid,nodev`.
- Extended attribute values above 64 KiB are refused (large resource forks may fail to copy). Setting an xattr to an empty value with plain `setxattr` removes it. Removing a missing attribute fails with `ENOATTR` (macFUSE 5.5.0 sends a real remove; 5.4.0 let it succeed).
- `ctime` right after `setxattr` can look stale until the volume is remounted (FSKit re-reads attributes only after its own changes).
- Rust's `remove_dir_all` (and so `cargo clean`) can fail with "Directory not empty" on a very large folder: after a `cargo build` of this repository inside a volume, one file was left in a folder of 3,593 entries, while `rm -rf` removed everything. chonkfs serves the whole listing; the loss is between macFUSE's FSKit backend and Rust, and is still to be investigated.
- `flock`/`fcntl` locks work between processes on the same Mac (the kernel handles them); they aren't visible inside the image.

### Linux

`chonkfs` on Linux is the same program, built from the same sources, with the same images: an image made on a Mac mounts on Linux and the reverse, unchanged (checked in both directions, file names, contents, links and attributes included). What differs:

- **Mount point.** It is required and must be an existing directory (an empty one is best: what is in it is hidden while the volume is mounted): `chonkfs mount work.chonk ~/work` (there is no default place like `/Volumes`; without one, `mount` refuses before it starts). The mount belongs to your user: other users, including `sudo`, can't read it (chonkfs never passes `allow_other`), and file permission bits are advisory, as on macOS (`chmod 000` does not stop the owner).
- **Where chonkfs keeps its state.** The list of running mounts is `$XDG_STATE_HOME/chonkfs/mounts` and the logs `$XDG_STATE_HOME/chonkfs/logs`; `XDG_STATE_HOME` counts only if it is set, not empty and an absolute path, otherwise `~/.local/state` is used.
- **`fsync` is a commit.** See *When your data reaches the disk*.
- **`chonkfs eject --force` is a lazy detach** (`fusermount3 -u -z`): the mount point is released at once and files that are still open keep working until they are closed; the daemon exits then. `eject --force` waits for that up to `--timeout`, and if a program keeps a file open it says it couldn't confirm the unmount (exit 2). A plain `chonkfs eject` on a busy mount says so and leaves it.
- **Spellings of a name.** A default volume treats names that differ only in letter case or Unicode normalization as one name, and a `--case-sensitive` volume still does so for normalization (`café` typed as NFC or NFD is one file). A rename that only changes such a spelling (`foo` → `Foo`; on a `--case-sensitive` volume NFC → NFD) does nothing on Linux: the kernel treats both names as the same file and never asks chonkfs, so the command succeeds and the name stays as it was (measured on a default volume). Rename through a temporary name instead: `mv foo tmp && mv tmp Foo`. To avoid stale names (a deleted file staying visible under its other spelling), Linux does not cache names for any volume (attributes keep their 1 s cache), so every lookup of a name reaches chonkfs again (the cost is not measured).
- **Birth time.** Files report no creation time (`created()`) on Linux: FUSE has no field for it.
- **Extended attributes.** Every name stored in an image is listed, `com.apple.*` names from a Mac image included (`getfattr -d` shows only `user.*` unless you pass `-m -`; `cp -a` and `rsync -aX` carry `user.*`). Linux refuses `user.*` attributes on symlinks. Setting an empty value without flags stores an empty value, and removing a missing attribute fails with `ENODATA`.
- **If a mount gets stuck.** libfuse's `auto_unmount` makes a `fusermount3` watcher remove the mount once the daemon is gone. In the one test of that (the daemon killed with SIGKILL, once, on Debian 13), the mount was gone after 50 ms and `chonkfs eject` said the daemon was gone and cleared its record, the image checked clean and remounted with its last commit. Still, stop a volume with `chonkfs eject` (or SIGTERM / Ctrl-C), never `kill -9`; if a mount is somehow left behind, `fusermount3 -u <mount point>` removes it, and a mount that doesn't answer is not something to retry.
- **Not covered:** other distributions and older libfuse than 3.17 (untested), ARM Linux, containers without `/dev/fuse`, and running as root.

### Windows

`chonkfs.exe` is the same program built for Windows x86_64 from the same sources. **It can't mount yet**: the Windows mount layer (Dokany) is the next milestone, so on Windows an image can be created, filled, checked, repaired and moved, but its files can't be read back out until it is mounted on a Mac or Linux machine (or, later, here).

- **What works:** `create`, `import`, `check`, `info`, `status` (it lists no volumes), `squeeze`, `scrub`, `upgrade`, `rollback`, and the preflight that runs before them. Run on one Windows 11 machine (build 26200): the test suite (everything except the tests that need a mount) passes there, and images made on Windows were checked and mounted on a Mac; images made on a Mac and on Linux were taken through `check`, `info`, `scrub`, `squeeze`, `rollback` and `upgrade` on Windows and checked again on their own system. The image format is unchanged.
- **`chonkfs mount` says so and stops.** `chonkfs mount work.chonk X:` exits 2 with "mount backend unavailable: chonkfs has no Windows mount layer yet…" before it opens the image or touches the mount point, and registers nothing. The starting process resolves the two paths first, so a folder or drive that doesn't exist (`X:\mnt` with no `X:` drive) is reported as "can't resolve …", exit 2, instead. `chonkfs eject` is there for the day a Windows volume is served: it asks the registered process to stop through a named event (`Local\chonkfs-stop-<pid>`; such an event belongs to one Windows session, so a process in another session probably can't be reached, which is not tested: `eject` then fails with exit 2) and never ends a process; `--force` changes nothing yet.
- **Where chonkfs keeps its state.** `%LOCALAPPDATA%\chonkfs\mounts` and `%LOCALAPPDATA%\chonkfs\logs`. `LOCALAPPDATA` must be set to an absolute path, otherwise the command fails and names the variable (there is no fallback). `HOME` is not used.
- **`import` on Windows** copies regular files and folders: file contents, the read-only attribute (a read-only file is stored as mode `0444`, any other as `0644`; folders `0755`), modified, access and creation times as Windows reports them, and hard links (two names of one file stay one file). Everything is stored as owner 0/0, which chonkfs never checks. **Symbolic links and junctions are skipped with a warning and never followed** (so nothing outside the folder is read; the command exits 1, like any import that skipped something). There are no extended attributes, alternate data streams or special files, and a name that isn't valid Unicode is refused with its path rather than altered.
- **Paths.** An image or mount point path that starts with `\\?\` and a drive letter (`\\?\C:\x`) is recorded in the registry and matched as `C:\x`; other `\\?\` forms (`\\?\UNC\…`, `\\?\Volume{…}`) are kept as typed.
- **Not covered:** other Windows versions, ARM, a mount, and anything run from a desktop session (the tests ran over SSH). The CI job for Windows is configured (`windows-latest`) but GitHub Actions hasn't run it, so it is unverified; the run on the Windows machine is what the claims above rest on.

### Images from other people

A downloaded image carries macOS's quarantine (`com.apple.quarantine`). chonkfs passes it on: every file and folder in the mounted volume reports the image's quarantine, whatever quarantine the image itself stores for it (the image's author controls those), so Gatekeeper checks apps and scripts from the image just as it would for a quarantined disk image (checked on macOS 27: an unsigned app inside a quarantined image is blocked). A quarantine set on an item through the volume (Gatekeeper does this after "Open Anyway"; browsers and Archive Utility do it for downloads saved there) is what the item reports until the volume is ejected. It is also stored in the image, but ignored there while the image is quarantined; once you trust the image, its items show the quarantine they were given, as on APFS. Removing a quarantine through the volume only lasts until eject and doesn't change what the image stores. `xattr -d com.apple.quarantine` on an item inside can't remove the inherited value (with macFUSE 5.5.0 it fails with `ENOATTR`, and nothing is recorded); remove it from the image file itself (`xattr -d com.apple.quarantine work.chonk`) and remount if you trust the image. On Linux this does not apply: there is no quarantine, and an image's `com.apple.quarantine` attribute is ignored wherever the host file system can't store it (ext4 on Debian 13 checked); on one that stores any attribute name, chonkfs reads and passes it on as on macOS. Damaged or hostile images make reads fail with an I/O error instead of hanging the volume: per read, chonkfs never loads much more stored data than was asked for.

### If a mount gets stuck

If the chonkfs process dies without unmounting (for example `kill -9`), macOS can keep listing the mount, and programs that touch it (`mount`, `df`, Finder, `ls`) may hang. The image is fine: run `chonkfs check work.chonk`. Always stop a mounted volume with `chonkfs eject` (or SIGTERM / Ctrl-C), never `kill -9`, and don't run `diskutil` on the mount path. `chonkfs eject` on a mount whose process is gone says so and clears its record, but it can't clear macOS's side; that has needed help from the user (see [`DECISIONS.md`](DECISIONS.md) → Milestone 3, P18).

### Performance today

Compression, measured on that same tree after `chonkfs squeeze --compact` (0.3.0 build, median of 3): 325 MB of files become an **80 MB image, 4.06× smaller** (the files alone squeeze 5.2× and take 63 MB; the metadata, compressed 2.1× since 0.3.0, takes 14 MB; milestone 4 without metadata compression gave 97 MB, 3.3×), squeeze plus compaction took 9.4 s on 10 cores, and reads are as fast as from an unsqueezed volume. After `rm -rf` of the whole tree, `squeeze --compact` shrinks the image to 100 KiB. Unsqueezed, the image is 1.4× the data. Details: [`DECISIONS.md`](DECISIONS.md) → Milestone 4 — benchmark and Follow-ups — Phase B results.

First measurement against APFS (a 36,069-file React/Vite tree, 325 MB, copied in and then scanned, searched, type-checked and built; median of 3): `tsc` 2.3x slower, `vite build` 3.9x, `rg` 11.7x, `git status` 11.5x, copy-in 33x, `rm -rf` 30x, `find` 47x, `du` 95x. Every call crosses FSKit (about 145 µs per `stat` against 1.4 µs on APFS); the profile shows where the time goes (DECISIONS.md → Pre-M4 profile) and nothing has been tuned since. Details: [`DECISIONS.md`](DECISIONS.md) → Milestone 3 — benchmark vs APFS; method in [`bench/README.md`](bench/README.md).

## Docs

- [`DESIGN.md`](DESIGN.md): the full design (format, compression, safety, UX, risks).
- [`DECISIONS.md`](DECISIONS.md): every decision and spike finding, with reasons.
- [`FORMAT.md`](FORMAT.md): the on-disk format spec.
- [`STATE.md`](STATE.md): where development is and what's next.
- [`spikes/`](spikes/): experiments behind the mount-layer choice.
- [`bench/`](bench/): the benchmark against APFS and its results.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT), at your option.

The binary bundles C code under other licences (libzstd, liblzma, BLAKE3); [`NOTICE`](NOTICE) reproduces the notices they require, and binary distributions must include it.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in this project, as defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.
