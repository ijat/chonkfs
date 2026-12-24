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
> **chonkfs is early in development; v0.6.0 is early software, not for data you can't lose.** You can
> create an image, mount it read-write through macFUSE (macOS), libfuse3 (Linux x86_64) or Dokany (Windows x86_64), use it like a folder (git, builds and `fsx`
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
- **Windows:** x86_64, built with Rust 1.92 (MSVC) and run on Windows 11 (build 26200). Every command but `mount` needs nothing installed; **mounting needs [Dokany](https://dokan-dev.github.io/) 2.x** (2.3.1 is the version tested), installed from its own MSI, and a `chonkfs.exe` that was built against Dokany's development files. See *Windows* below.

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
10. ~~Windows mount, on [Dokany](https://dokan-dev.github.io/) 2.3.1~~ ✅ (see *Windows*)
11. ~~Encryption~~ ✅ (see *Encrypted volumes*)
12. Later: snapshots, JPEG/zip recompression, NFS add-on, parity across slices

## Using the App

`chonkfs.app` mounts `.chonk` images for you. It never serves a volume itself: every mount and eject runs the `chonkfs` command-line tool bundled inside it (`chonkfs.app/Contents/MacOS/chonkfs`), so each volume keeps its own daemon, and the App's state comes from the registry and status files those daemons already write. It is built with [luneui-rs](https://github.com/lune-rs/luneui-rs) and is not signed with a Developer ID (ad-hoc only).

The installers of a GitHub release (from 0.5.0 on; see *Installers* below) install `chonkfs.app` with the CLI inside (Apple Silicon, macOS 27+). It needs [macFUSE](https://macfuse.github.io) with its FSKit extension enabled (5.x; 5.5.0 is installed on the development Mac and 5.4.0 was the first tested, as in *Requirements*). The App is ad-hoc signed and neither it nor the installer is notarized, so the first time macOS blocks them: use *System Settings → Privacy & Security → Open Anyway*. To build it yourself:

```sh
apps/desktop/bundle.sh             # builds target/chonkfs.app (release build of the CLI and the App; needs macFUSE's headers)
apps/desktop/bundle.sh --install   # copies it to ~/Applications/chonkfs.app and registers it with Launch Services
apps/desktop/bundle.sh --uninstall # unregisters and deletes that copy and the login item's plist
```

- **First run.** The App lives in the menu bar (no Dock icon until its window is open). Open it by hand and its window shows two sections, *Images* and *Settings*. If macFUSE isn't usable yet, *Images* says so at the top and *Settings → Setup* has the steps: install macFUSE (*Get macFUSE*), enable its FSKit extension in *System Settings → General → Login Items & Extensions → By Category → File System Extensions* (*Open System Settings*), then *Check again*, which mounts and ejects a scratch image to prove it works.
- **Mounting.** Double-click a `.chonk` (or *Open With → chonkfs*). An image the App has not seen before opens the mount sheet in its window: where to mount it, and whether to mount it at start. An image it knows mounts at once at its stored location and opens the volume in Finder. *Mount a file…* in *Images* picks an image from a panel, and *Images* lists recent images (the last 20 you used, plus any that has its own location or Mount at start) with *Mount*, *Open*, *Eject*, and under *More*: *Change location…* and *Forget* (drops the App's record; the file stays). A mounted image shows its ratio and what background squeeze is doing; an unmounted one shows the ratio from its last mount, as such.
- **Where a volume mounts.** The image's own location if you set one, otherwise the default folder from *Settings* plus `/<image name>` (the App creates that one folder if it's missing), otherwise `/Volumes/<image name>`, as `chonkfs mount` does. Locations are absolute (`/…` or `~/…`). The mount command's own checks and messages decide whether the place is usable, and the App shows them next to the field.
- **Encrypted volumes.** Opening one asks for its key file or recovery code, unless a key is saved on the computer. The App can remember where the key file is (its location, not the key) and save a key on the computer. *Mount at start* needs one of those two; on Windows it cannot use a saved key, so such a volume is listed as locked until you unlock it. An unmounted image's *More* menu has *Encrypt…* and *Decrypt…*. See *Encrypted volumes* below.
- **Mount at start.** A per-image switch (in the list and in the sheet). Every time the App starts, the images that have it on and aren't mounted are mounted, one after another, most recently used first. One that fails says why in its row. An image whose mount didn't answer in time is left alone for the rest of the session (a stuck mount point is never hit twice); quit and reopen chonkfs to try it again.
- **Start at login.** A switch in *Settings*. It writes a LaunchAgent, `~/Library/LaunchAgents/dev.izzat.chonkfs.login.plist`, that opens the App in the menu bar at login (no window) so Mount at start runs; an image that was refused gets one more try a minute later. It is available only when the App runs from `/Applications` or `~/Applications` (use `--install`). macOS may also switch the item off under *System Settings → General → Login Items & Extensions*; the App can't read that switch, and *Settings* has a button that opens the pane.
- **Quit.** *Quit chonkfs* in the menu bar item ends only the App: volumes stay mounted, each served by its own daemon. Closing the window keeps the App in the menu bar. Eject from the App, or `chonkfs eject`, as usual.
- **Uninstall.** `bundle.sh --uninstall` removes the installed App, its Launch Services registration and the login plist. It leaves your images, the App's own state (the list of images and settings, in `~/Library/Application Support/chonkfs/app/`), its log (`~/Library/Logs/chonkfs/app.log`) and any mounts.

### Installers

From 0.5.0 on, each GitHub release carries a [lunepack](https://github.com/lune-rs/lunepack) installer for each system: a Windows setup `.exe` and a macOS `.dmg`. They are added a few minutes after a release is published, and the release's notes say what to expect. Each installs the App and the command-line tool beside it for the current user (no administrator rights); neither installs macFUSE or Dokany, which you still install yourself. On Windows it also adds a Start menu entry and `.chonk` as an "Open with" choice (nothing is made the default), and *Start at login* can be switched on from an installed copy. The installers are not signed with a certificate or notarized: Windows SmartScreen warns on the first run and macOS asks once (*Open Anyway*). **chonkfs does not update itself yet**, and a setup file run over an installed copy installs nothing: to move to a newer version, eject your volumes, switch *Start at login* off, uninstall, then run the new installer (your images and the App's list stay). Installers built from this repository with the scripts (a test build, signed with a throwaway key made for the check) were tried once: the `.dmg` installed on a Mac, passed the App's live smoke test and uninstalled cleanly, and the setup `.exe` installed, started from the Start menu, mounted an image by double-click, registered itself for login (the switch wrote and removed its login entry; a real sign-in was not tried) and uninstalled on a Windows 11 desktop. Uninstalling does not remove the *Start at login* entry (seen on Windows); switch it off in *Settings* first. How the installers are built and how a release reaches users: [`packaging/README.md`](packaging/README.md), which also says what has and has not been published yet.

## Building and using

```sh
cargo build --release          # binary: target/release/chonkfs (needs macFUSE's headers, or libfuse3's on Linux, to build the mount support)
chonkfs create work.chonk      # new empty image
chonkfs import work.chonk ~/src/app   # unmounted: copy a folder in as /app, without going through a mount (optional DEST folder)
chonkfs mount work.chonk       # macOS: mounts at /Volumes/work; or: chonkfs mount work.chonk ~/some/empty/dir (Linux: the directory is required; Windows: a free drive letter, `chonkfs mount work.chonk X:`)
chonkfs status                 # what each mounted volume is doing: size, background squeeze, totals
chonkfs info work.chonk        # what an image is: uuid, features, versions, and its contents against its size (never mounts it)
chonkfs eject /Volumes/work    # unmount and wait until the image is closed (Linux: the mount point you gave; Windows: `chonkfs eject X:`)
chonkfs check work.chonk       # verify headers, every metadata copy, allocator, database, file system
chonkfs squeeze work.chonk     # unmounted: compress, pack and deduplicate everything now (--threads N)
chonkfs squeeze --compact work.chonk   # ...and shrink the file to its live data; keeps only the newest rollback slot
chonkfs upgrade work.chonk     # image made by an older chonkfs: enable the features of this version (--dry-run to look)
chonkfs scrub work.chonk       # unmounted: find damage and repair it in place (--dry-run to look; keep a backup first)
chonkfs rollback work.chonk    # list the older commits the image keeps; `rollback work.chonk 2` makes the one 2 commits back the newest
chonkfs mount work.chonk --rollback 2   # look at the image as it was 2 commits ago, read-only, changing nothing
```

`chonkfs mount` runs in the background and prints `mounted …` once the volume is live; `--foreground` serves in the terminal (Ctrl-C unmounts), `--readonly` refuses all changes, `--sync` makes every change durable before it returns (much slower), `--no-squeeze` turns off background squeeze. Logs go to `~/Library/Logs/chonkfs/` (Linux: `$XDG_STATE_HOME/chonkfs/logs`, by default `~/.local/state/chonkfs/logs`; Windows: `%LOCALAPPDATA%\chonkfs\logs`). Its exit status is 0 when mounted, 2 when it was refused or failed, and 3 when it couldn't confirm the outcome (the volume wasn't ready in time, or the serving process vanished or reported an error and kept running): the mount may still be starting or stuck, so don't retry it; the message names the log. `chonkfs info IMAGE` shows an unmounted image's uuid, features, the versions that created and last wrote it, the number of files and their total size against the image's size; it opens the image read-only in a child process after the same crash screen as `check` (exit 1 with a PROBLEM line if the metadata crashes it). For a mounted image it reads the daemon's status file instead and never touches the image or the mount point.

`chonkfs import IMAGE SOURCE [DEST]` copies a file or folder into an unmounted image as `DEST/<name>` (default `/`), like `cp -R` into the mounted volume would, but straight into the image instead of one FSKit round trip at a time: contents (zero blocks stay holes), permissions, owner, times, user flags, extended attributes, symlinks, hard links, fifos and device nodes. The name must be free; a refusal leaves the image untouched. Items it can't copy (unreadable, sockets, a name the image can't hold) are skipped with a warning and exit status 1. It commits every few seconds while it runs, so if it stops on an error, what it copied so far stays. The data lands unsqueezed; run `chonkfs squeeze` afterwards to compress it now.

Before `mount`, `squeeze` and `import` open an image (and inside `check`), chonkfs runs a short check of it in a separate process (`chonkfs __preflight`, hidden; it also reads a bounded part of the recovery table): the metadata database can crash on a crafted or damaged image, and that must not take down your command or a mounted volume. A crash or a check that takes longer than 60 s (`CHONKFS_PREFLIGHT_TIMEOUT=<seconds>` to change it) refuses the image as "damaged or crafted"; `chonkfs check` reports it as a problem. If only the integrity check fails, commands that write refuse, and `chonkfs mount --readonly` still works (with a warning) so you can copy your data out. It costs about 0.1 s on a 1 GB image. It is a screen, not a guarantee: do not mount images from sources you do not trust.

Every command says what it is doing: results on stdout, steps (`• …`) and progress on stderr. On a terminal, `squeeze`, `--compact` and `check` show a live bar (bytes done, rate, ETA, ratio so far); piped or in a log they print a progress line every 5 s instead. `-q` prints errors only (and `check`'s problems); `-v`, `-vv`, `-vvv` add info, debug and trace logs (`CHONKFS_LOG=<tracing filter>` overrides). `chonkfs status [MOUNTPOINT|IMAGE]` reads a status file each mount rewrites every 2 s: image size, last commit, whether background squeeze is waiting (and for how long), running (with its progress), up to date, off or stopped by an error, and what it squeezed so far; it never touches the mount itself, so it can't hang on a stuck one.

While a writable volume is mounted and has had no requests for 30 s, chonkfs squeezes files that haven't changed for 5 minutes: compresses, packs and deduplicates them, at most 64 MiB per pass, using half the cores. Any request stops a pass before its next step; what it finished stays. Each pass that changed something is one commit, so it takes one of the 8 rollback slots. Squeezing never changes anything you can see (names, sizes, times, contents); a write to a squeezed file turns the touched 1 MiB (at most) back into plain blocks until it is squeezed again.

`chonkfs scrub IMAGE` (the image must not be mounted) reads everything `check` reads, then repairs what has a good copy left: a metadata copy from its mirror, a pack from its recovery data (up to as many bad 4 KiB blocks as the pack has parity blocks, 5 % by default), recovery data from its pack, a header copy. It prints what it repaired, what it could not (with the files that breaks) and exits 0 when nothing `check` would flag is left, 1 when something is, 2 when it couldn't scrub; `--dry-run` writes nothing and says what it would do. **It writes in place, into your image, and a write can't be undone: keep a backup before you run it**, and run `--dry-run` first. It only writes bytes that match their recorded checksum, over space the image already uses, and a power cut during a scrub leaves an image you can scrub again; it does not touch names, contents or older commits. What it can't repair is named and left as it is: data squeeze hasn't packed yet (one copy, no recovery data; `check`'s "N of N packs protected" doesn't count it), a pack with more bad blocks than its recovery data covers, a metadata block whose two copies are both bad. A mounted volume heals damaged packs in memory as it reads them (nothing is written), and `chonkfs status` then says to eject and scrub.

`chonkfs rollback IMAGE` lists the commits an image keeps, newest first. The image keeps the last 8, and a commit comes about 1 s after activity stops and at least every 5 s while busy, so on a busy volume that reaches back seconds to minutes, not days; `squeeze --compact` keeps only 1. `chonkfs mount IMAGE --rollback N` shows the state N commits ago, read-only, without changing the file. `chonkfs rollback IMAGE N` makes that state the image itself, for when the newest commits are damaged beyond `scrub`: everything written since is gone and the space is reused by the next writes, so it can't be undone (`--dry-run` names the commits it would drop).

Space comes back in steps: deleting or squeezing frees the old data only once the 8 rollback slots have moved past it, so the file shrinks as later commits happen. `chonkfs squeeze --compact` gives it back at once by dropping every rollback slot but the newest (it says so), and leaves up to about 1 MB of slack. `chonkfs create` makes images with the `packed` feature that squeeze needs and, since 0.3.0, `compressed-meta`, which stores the metadata compressed too, and, since 0.4.0, `recovery` (unless `--recovery 0`): `squeeze` then writes Reed-Solomon parity for every pack, about 8% more space on a tree like the benchmark's at the default 5% (7.8% on the 36,067-file tree: 6.9% parity, 0.9% metadata; DECISIONS.md → "M5 M2"), and `chonkfs check` prints how many packs are protected. `scrub` and reads use that data to repair a pack. `chonkfs upgrade` adds what an older image lacks and says which older chonkfs can no longer open it afterwards (0.1.x for `packed`, 0.2.x for `compressed-meta`; for `recovery` any older chonkfs opens the image read-only only); there is no downgrade, so keep a copy if you may need one. On an upgraded image metadata is compressed as it changes, and `chonkfs squeeze --compact` converts the rest at once.

### Encrypted volumes

From 0.6.0 a volume can be encrypted: file contents, names, sizes and the folder structure. chonkfs 0.5.0 and older refuse an encrypted volume ("needs a newer chonkfs").

```sh
chonkfs create --encrypt --new-key-file ~/keys/work.key work.chonk   # also prints a recovery code, once (--no-recovery-code to skip it)
chonkfs mount work.chonk --key-file ~/keys/work.key                  # or --recovery-code: typed at a hidden prompt, or one line on stdin
chonkfs key list work.chonk                                          # the ways in: their kinds; with a key, ids, dates and labels
chonkfs key add work.chonk --key-file ~/keys/work.key --new-key-file /Volumes/USB/work.key   # or --from-key-file PATH, --new-recovery-code
chonkfs key remove work.chonk 3455c8fa9544ef6f --key-file ~/keys/work.key   # a slot id, or the key file to take out
```

Every command that opens an image takes `--key-file PATH`, `--recovery-code` or `--saved-key`; a volume opens with any one of its ways in (there is no password). **If you lose every key file and the recovery code, the data is gone for good**; a saved key lives only on that computer. A key file is one line of random text that chonkfs made; keep it apart from the image (chonkfs warns when it is in the same folder, or on a drive such as a FAT or exFAT stick that keeps no file permissions). Without a key, `chonkfs info` shows only the header: the image's id, features, versions and that it is encrypted; `key list` shows how many ways in there are and of what kind.

`key add` and `key remove` change only the header and need the image unmounted; a key file or recovery code must always remain. Removing a way in does not lock it out of a copy of the image made before, or of an older state of the file.

#### A key saved on this computer

On macOS and Windows a computer can keep a key of its own for a volume, as one more way in next to the key file and recovery code (never instead of them: losing the computer must not lose the volume). It is off unless you ask for it:

```sh
chonkfs key save work.chonk --key-file ~/keys/work.key    # or create --encrypt --save-key, encrypt --save-key
chonkfs mount work.chonk                                  # asks, then opens with the saved key (--saved-key says so explicitly)
chonkfs key forget work.chonk                             # takes it out of the volume and off this computer
```

Before chonkfs uses a saved key it asks you: Touch ID or your login password on macOS, Windows Hello on Windows (saving is refused where nothing can be asked, for example when Windows Hello has no PIN). A command given no key option uses the saved key if this computer has one; `info` and `key list` never ask. **That question is chonkfs's own.** Neither the macOS Keychain nor Windows Credential Manager asks for a password before it hands the key to the program that saved it, so anything running as you can get at it: the Keychain lets another program read it after its own "allow" dialog, and on Windows any program of your account can read it silently. What is stored is a random secret with its own way in, never the volume's master key or a key file; `key remove` and `decrypt` delete it too.

- **After a chonkfs update macOS asks again**, in a Keychain dialog, because each build is a different program to it (builds are ad-hoc signed). Press "Always Allow" to be asked once per build. The key file always works.
- On Windows the prompt belongs to the console window the command runs in, so a command with no window can't ask (exit 24). If you leave it unanswered, the command gives up after 60 s but Windows keeps the prompt on screen; answering it later unlocks nothing, so press Cancel.
- On Linux, saved keys are not available.
- A copy of the volume file opens with the same saved key on the same computer. A deleted volume leaves a harmless item behind.

#### Switching an existing volume over

An existing volume is switched over while it is unmounted:

```sh
chonkfs encrypt work.chonk --new-key-file ~/keys/work.key   # or --use-key-file PATH; shows a recovery code and waits for "yes" (--no-recovery-code to skip it)
chonkfs decrypt work.chonk --key-file ~/keys/work.key       # or --recovery-code
```

Both write a complete new volume to `work.chonk.converting` beside the old one, check it in full and only then put it in the old one's place under the same name, so they need free space for a whole second copy (they say how much, as an upper bound, and refuse without it). Until that last step the image is not touched: Ctrl-C removes the new file, and a crash or power cut leaves the old volume, with a `.converting` file that the next run removes. If that file can't be told to belong to this volume, the command names it and stops. The volume keeps its id, settings, permissions, extended attributes, quarantine and access control list (on Windows its access rules and Mark-of-the-Web); if one of the marks or lists can't be copied the conversion stops and the image stays as it was; the older commits kept for `rollback` are dropped. A volume with damaged file data is not converted: the message names the files, and `chonkfs scrub` repairs what can be repaired. An image with other hard links, or one that belongs to another user, is refused; for a symlink, the file it points to is converted.

**Encrypting covers only that file.** Backups (Time Machine), snapshots, cloud copies, other copies and freed disk blocks (on an SSD you cannot overwrite them) still hold the old, readable data, so for sensitive data encrypt a volume before you store it there. A conversion does not keep the file's creation date or Finder flags. Every `encrypt` makes a new master key: to lock out for good a key file you removed, decrypt the volume and encrypt it again.

These exit codes mean the key, for every command: 20 the image is encrypted and no key was given; 21 it doesn't open the image (a mistyped recovery code too); 22 nothing was entered at the prompt, or the question about a saved key was cancelled or not answered within 60 s; 23 the key file is missing, unreadable or not a chonkfs key file; 24 the key saved on this computer can't be used (the message says why and points to the key file; nothing is ever removed). A key given for an image that is not encrypted is refused (exit 2), since the file may not be the one you think. A key reaches the processes chonkfs starts on their standard input, never in arguments or environment.

#### What encryption does not hide or do

Without the key, someone who has the file still sees that it is an encrypted chonkfs volume, its settings and versions, how many ways in it has and of which kind, its size now and at its last 8 commits, the size of each stored piece in 4 KiB steps (so someone who has the same large file could recognise it, unless the compression level is `none`), and, from two copies, which parts changed. It does not protect against an older copy of the file being put back, against someone who had a removed key file and an old copy, or against malware running as you while the volume is unlocked. The full list is in [`DESIGN.md`](DESIGN.md) section 12. `encrypt` and `decrypt` have not been tested against a real power cut (only against being killed). Their cost was measured on an Apple Silicon Mac mini that was also busy with other work (load average 12 to 21), so read the times as rough: for a volume holding 4 GiB (half of it incompressible, not yet squeezed), `encrypt` took 25 to 32 s and `decrypt` 26 to 31 s, against about 1.5 s for a plain copy of the image, and the encrypted image was 6 % larger. Peak memory was about 16 MiB for 1 GiB and 50 MiB for 4 GiB, so it rises with the volume's size; how far was not measured. Nothing was measured on Linux or Windows.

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

`chonkfs.exe` is the same program built for Windows x86_64 from the same sources, with the same images: an image made on Windows mounts on a Mac or Linux machine and the reverse, unchanged (six images written on Windows, macOS and Linux were checked and mounted read-only on each of the other two systems). **It mounts through [Dokany](https://dokan-dev.github.io/) 2.x**: `chonkfs mount work.chonk X:` serves the image as drive `X:` and `chonkfs eject X:` ends it. **On Windows chonkfs uses the Dokany library (`dokan2.dll`), which is licensed under the GNU Lesser General Public License v3; see [`licenses/dokany/`](licenses/dokany/).**

- **Every command works:** `create`, `import`, `check`, `info`, `status`, `mount`, `eject`, `squeeze`, `scrub`, `upgrade`, `rollback`, and the preflight that runs before them. Images made on a Mac and on Linux were taken through `check`, `info`, `scrub`, `squeeze`, `rollback` and `upgrade` on Windows and checked again on their own system. The image format is unchanged.
- **What you need.** Dokany 2.x installed from its own MSI (the tested version is 2.3.1.1000; its kernel driver `Dokan2` must be running, which the installer arranges). At run time chonkfs loads `dokan2.dll` from `C:\Windows\System32` only (never from its own folder, the current folder or `PATH`: a planted copy was not loaded in any of the three places) and accepts a Dokany 2.x one; with anything else, or no driver, `mount` exits 2 and says so. A `chonkfs.exe` is built with Dokany's development files (the MSI run with `INSTALLDEVFILES=1`; `build.rs` reads `CHONKFS_DOKANY_DIR`, else the `DokanLibrary2` variable the installer sets, and `CHONKFS_REQUIRE_DOKANY=1` makes a missing SDK a build error); one built without them (CI's `windows-latest` build is such a one) is a stub whose `mount` exits 2 saying it was built without Dokany. Every other command works either way.
- **Mounting.** The mount point is a free drive letter and nothing else: `X:`, `x:` or `X:\`, with no default. A folder, a network path or a `\\?\` path is refused (exit 2, "give a free drive letter such as X:") before anything is opened, and so is a letter already in use. Exit status, `mounted …` and `--foreground`, `--readonly`, `--sync`, `--rollback` are as on the other systems; a foreground mount ends on `chonkfs eject` (a Ctrl-C or console close handler exists and was not exercised). The volume is named `chonkfs`, takes names of up to 255 UTF-16 units, keeps the case of a name (and is case-insensitive unless the image is `--case-sensitive`), reports the host drive's free space, and maps Windows' read-only, hidden, system and archive attributes onto the BSD user flags an image stores for macOS (the mapping is unit-tested; Explorer was not looked at). A read-only mount is write-protected. Dokany removes a volume whose request takes longer than 60 s (chonkfs's setting; it never fired in the tests); the daemon then closes the image cleanly. An application's `fsync` (`FlushFileBuffers`) commits at once, as on Linux. Paths and image names match without regard to case (`x:` and `X:\`, `Work.chonk` and `work.chonk` find the same mount).
- **Who can open files.** Only the user who ran `chonkfs mount` and the `SYSTEM` account (antivirus and system components act as SYSTEM). Any other account is refused with "Access denied", even for the drive's label or its root folder: measured with `LOCAL SERVICE`, which got "Access is denied" from `vol`, `dir` and `type`, while the user and `SYSTEM` read the same file. Other accounts, administrators of another account included, are refused by the same check on the requester's user SID (tested against a list of SIDs, not run live). A confined process of the mounting user is refused too: a token whose integrity level is below medium (low or untrusted), an AppContainer, a restricted or write-restricted token, or an impersonation that only identifies (identification or anonymous level) gets "Access denied" like another account. That is stricter than NTFS, where a low-integrity process of the user can still read the user's files under the default no-write-up policy, so a sandboxed reader (a browser's renderer, a low-integrity tool) can't open files on the drive. Measured: a low-integrity `cmd` of the user, started on the Windows test machine, was refused by `type`, `echo >` and `dir`; the token rules were unit-tested on tokens built from the user's own (primary, impersonation at each level, restricted, write-restricted, medium, low and untrusted integrity); the AppContainer rule is in the code and was not exercised (no AppContainer process was built). This is the Linux mount's rule (no `allow_other`). The drive letter itself is visible from other sessions (measured between two SSH sessions and a desktop session). Whether Dokany's driver also enforces the security descriptor chonkfs returns (one fixed descriptor) was not measured: the check is chonkfs's own, in the daemon.
- **`eject`.** `chonkfs eject X:` (or the image) asks the serving process to stop through a named event (`Local\chonkfs-stop-<pid>`) and waits until the image is closed; it never terminates a process. **It never reports "busy"**: files still open on the drive lose access when the volume goes (the holder's next call fails at once), whatever was open, and what was written before the eject is in the image (checked). A process in another Windows session can't be reached through its event: `eject` then exits 2, "can't be reached from this session" (measured once: a mount started in a desktop session, `eject` from SSH). **`--force` then removes the drive through Dokany instead** (`DokanRemoveMountPoint`), which the daemon sees as "unmounted from outside" and closes cleanly (measured: exit 0, image checks clean). `eject` on a mount whose daemon is gone clears its record (exit 2, as on the other systems); if Windows still lists the letter, `dokanctl /u X:` from an administrator prompt removes it (how long Windows keeps such a letter was not measured).
- **A mount started over SSH survives the session.** `chonkfs mount` detaches its daemon from the starting session's job object, so closing the SSH connection leaves the drive mounted and usable from the next one (measured with the product: written in the first session, read, listed and ejected from a second one; and `ssh host chonkfs mount …` returns once the mount is ready). If the starting session's job forbids that (Task Scheduler's does; so does `cargo test` over SSH), `mount` still succeeds and prints one `warning:` line saying the mount ends when that session ends.
- **Logoff and shutdown were not tested.** A detached daemon has no window or console to be told anything at logoff or shutdown, so expect it to be ended like a crash: the last few seconds of writes (at most about 5 s, the commit timer) are lost, the image is consistent at its last commit, and `chonkfs check` says it wasn't closed cleanly (an overwritten tail copy of such an image is a note there, not a problem). Eject before you log off.
- **Downloaded images are refused until unblocked.** When `<image>:Zone.Identifier` marks an image as from the Internet (zone 3 or higher), or can't be read as local (no `ZoneId` line, any `ZoneId` that isn't exactly 0, 1 or 2, text that isn't UTF-8 or UTF-16 with a byte-order mark, more than 64 KiB, any read error but "no such stream"), `mount` and `import` exit 2 naming the zone and `Unblock-File <image>`; `check`, `info`, `squeeze` and the rest still work. An image on a drive that holds no named streams (FAT, exFAT) can't carry a mark and mounts. Files inside the volume carry no Mark-of-the-Web (the volume has no streams), unlike the Mac's inherited quarantine.
- **Names Windows can't hold are not listed.** A stored name that no Windows path can name is left out of directory listings on Windows: names holding `\` or `:` (a Finder name written with `/` is stored as `:`, so images made on a Mac often hold them). They stay in the image and show on macOS and Linux; on Windows they can't be listed, opened or deleted, so a folder holding only such names can't be deleted there (rename them on macOS or Linux first). Before this was done they were listed and failed to open; a folder copied out of a Mac image on Windows now silently lacks those files. Unit-tested on the name rules; a copy of a Mac image holding `:` names was not run on Windows.
- **What the layer doesn't give.** The volume has no alternate data streams, reparse points (symbolic links, junctions, or anything else), hard links, extended attributes, byte-range locks that conflict across handles, or stored security descriptors; of the 78 `winfsp-tests` (the file-system conformance suite) 42 pass and 36 fail, the same 36 in 5 rounds: 14 stream tests, 4 reparse tests, 2 lock tests, `setsecurity_test`, 2 name-length tests (a format limit: 255 bytes), and 13 more, each of which also fails on one of Dokany's own sample file systems or, for `create_test`, on plain NTFS (the per-test table is in `spikes/r6-dokany/README.md`). One of the stream tests, `stream_dirnotify_test`, doesn't finish within its 120 s bound.
- **What passed.** On the Windows test machine (Windows 11 build 26200, Dokany 2.3.1.1000, run over SSH), 5 runs in a row of: the gated `posix`, `e2e` and `mount` suites of the CLI (15, 2 and 16 tests; `e2e` includes `fsx.exe` and a `cargo build` and `cargo test` inside the volume), and the adapter's smoke and stand-in tests (4 seeds of 10,000 `fsx.exe` operations and a 5,000-operation run, the 45-second rewrite loop that must keep the image under 14,680,064 bytes (it ended at 10.3 MB), and a decoy-DLL and requester probe); every image checked clean afterwards, on Windows and, for copies, on the Mac. The tests that need what the layer lacks (hard links, symbolic links, extended attributes, modes, `flock`, mmap through Python, Unix errnos) are not run there; `rg -n 'only-on:' crates` lists each with its reason.
- **Where chonkfs keeps its state.** `%LOCALAPPDATA%\chonkfs\mounts` and `%LOCALAPPDATA%\chonkfs\logs`. `LOCALAPPDATA` must be set to an absolute path, otherwise the command fails and names the variable (there is no fallback). `HOME` is not used.
- **`import` on Windows** copies regular files and folders: file contents, the read-only attribute (a read-only file is stored as mode `0444`, any other as `0644`; folders `0755`), modified, access and creation times as Windows reports them, and hard links (two names of one file stay one file). Everything is stored as owner 0/0, which chonkfs never checks. **Symbolic links and junctions are skipped with a warning and never followed** (so nothing outside the folder is read; the command exits 1, like any import that skipped something). There are no extended attributes, alternate data streams or special files, and a name that isn't valid Unicode is refused with its path rather than altered.
- **Paths.** An image or mount point path that starts with `\\?\` and a drive letter (`\\?\C:\x`) is recorded in the registry and matched as `C:\x`; other `\\?\` forms (`\\?\UNC\…`, `\\?\Volume{…}`) are kept as typed.
- **Not covered:** other Windows versions, ARM, Dokany 3 (announced with a library named `dokan3.dll`; chonkfs accepts only a 2.x `dokan2.dll`, so `mount` would report Dokany unavailable), a directory as a mount point, and a desktop session beyond the one logon that measured `eject` across sessions: the tests ran over SSH. CI's Windows job (`windows-latest`) builds and tests the stub, without Dokany, and passes; it never mounts, so the claims above rest on the run on the Windows machine.

### Images from other people

A downloaded image carries macOS's quarantine (`com.apple.quarantine`). chonkfs passes it on: every file and folder in the mounted volume reports the image's quarantine, whatever quarantine the image itself stores for it (the image's author controls those), so Gatekeeper checks apps and scripts from the image just as it would for a quarantined disk image (checked on macOS 27: an unsigned app inside a quarantined image is blocked). A quarantine set on an item through the volume (Gatekeeper does this after "Open Anyway"; browsers and Archive Utility do it for downloads saved there) is what the item reports until the volume is ejected. It is also stored in the image, but ignored there while the image is quarantined; once you trust the image, its items show the quarantine they were given, as on APFS. Removing a quarantine through the volume only lasts until eject and doesn't change what the image stores. `xattr -d com.apple.quarantine` on an item inside can't remove the inherited value (with macFUSE 5.5.0 it fails with `ENOATTR`, and nothing is recorded); remove it from the image file itself (`xattr -d com.apple.quarantine work.chonk`) and remount if you trust the image. On Linux this does not apply: there is no quarantine, and an image's `com.apple.quarantine` attribute is ignored wherever the host file system can't store it (ext4 on Debian 13 checked); on one that stores any attribute name, chonkfs reads and passes it on as on macOS. On Windows the mark is the Mark-of-the-Web, and `mount` refuses a marked image until it is unblocked (see *Windows*). Damaged or hostile images make reads fail with an I/O error instead of hanging the volume: per read, chonkfs never loads much more stored data than was asked for.

### If a mount gets stuck

If the chonkfs process dies without unmounting (for example `kill -9`), macOS can keep listing the mount, and programs that touch it (`mount`, `df`, Finder, `ls`) may hang. The image is fine: run `chonkfs check work.chonk`. Always stop a mounted volume with `chonkfs eject` (or SIGTERM / Ctrl-C), never `kill -9`, and don't run `diskutil` on the mount path. `chonkfs eject` on a mount whose process is gone says so and clears its record, but it can't clear macOS's side; that has needed help from the user (see [`DECISIONS.md`](DECISIONS.md) → Milestone 3, P18). On Windows, stop a volume with `chonkfs eject X:` (add `--force` when it says the daemon can't be reached from this session), and don't end the serving `chonkfs.exe` from Task Manager or `taskkill`. In the one test where the serving process was ended abruptly (Dokany spike, `DECISIONS.md` P49) Windows removed the drive within half a second and the image was consistent at its last commit (`chonkfs check` shows its overwritten tail copy as a note, not a problem).

### Performance today

Compression, measured on that same tree after `chonkfs squeeze --compact` (0.3.0 build, median of 3): 325 MB of files become an **80 MB image, 4.06× smaller** (the files alone squeeze 5.2× and take 63 MB; the metadata, compressed 2.1× since 0.3.0, takes 14 MB; milestone 4 without metadata compression gave 97 MB, 3.3×), squeeze plus compaction took 9.4 s on 10 cores, and reads are as fast as from an unsqueezed volume. After `rm -rf` of the whole tree, `squeeze --compact` shrinks the image to 100 KiB. Unsqueezed, the image is 1.4× the data. Details: [`DECISIONS.md`](DECISIONS.md) → Milestone 4 — benchmark and Follow-ups — Phase B results.

First measurement against APFS (a 36,069-file React/Vite tree, 325 MB, copied in and then scanned, searched, type-checked and built; median of 3): `tsc` 2.3x slower, `vite build` 3.9x, `rg` 11.7x, `git status` 11.5x, copy-in 33x, `rm -rf` 30x, `find` 47x, `du` 95x. Every call crosses FSKit (about 145 µs per `stat` against 1.4 µs on APFS); the profile shows where the time goes (DECISIONS.md → Pre-M4 profile) and nothing has been tuned since. Details: [`DECISIONS.md`](DECISIONS.md) → Milestone 3 — benchmark vs APFS; method in [`bench/README.md`](bench/README.md).

## Docs

- [`DESIGN.md`](DESIGN.md): the full design (format, compression, safety, UX, risks).
- [`DECISIONS.md`](DECISIONS.md): every decision and spike finding, with reasons.
- [`FORMAT.md`](FORMAT.md): the on-disk format spec.
- [`packaging/README.md`](packaging/README.md): the installers and the release flow.
- [`licenses/dokany/`](licenses/dokany/): the licence texts and notice for the Dokany library the Windows mount uses.
- [`STATE.md`](STATE.md): where development is and what's next.
- [`spikes/`](spikes/): experiments behind the mount-layer choice.
- [`bench/`](bench/): the benchmark against APFS and its results.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT), at your option.

The binary bundles C code under other licences (libzstd, liblzma, BLAKE3); [`NOTICE`](NOTICE) reproduces the notices they require, and binary distributions must include it.

On Windows chonkfs uses the Dokany library (`dokan2.dll`), which is licensed under the GNU Lesser General Public License v3; see [`licenses/dokany/`](licenses/dokany/). chonkfs loads the copy installed on the machine and ships none of Dokany; that directory holds the LGPL v3 and GPL v3 texts, the library's copyright lines, and what chonkfs uses and where.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in this project, as defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.
