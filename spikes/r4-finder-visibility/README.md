# Spike r4: why Finder doesn't list chonkfs volumes

Question: why don't chonkfs mounts (macFUSE, FSKit backend) appear in Finder's sidebar or on the desktop,
and what makes them appear? Findings and decisions: DECISIONS.md → "Why Finder doesn't list chonkfs
mounts: root cause". Environment: macOS 27.0.1, Apple Silicon, macFUSE 5.4.0. Probed 2026-10-14.

Answer: Finder lists only volumes that DiskArbitration (DA) registers as local. A default chonkfs mount
is registered as a network volume (left out). With `-o local`, macFUSE mounts on a 4 KiB placeholder
disk that no file system claims (macFUSE's `macfuse-local` module declares no `FSMediaTypes`), so DA
never links the volume to it. A probe bundle that claims the placeholder (`chonkprobe.fs`) fixes it:
sidebar, desktop and Finder's eject all work. Building that into chonkfs is deferred (user, 2026-10-14).

## Files

- `probe.swift`: prints what DA publishes (every disk, volume-only ones included), the sidebar's
  source list (`LSSharedFileList` FavoriteVolumes, read-only; the API is deprecated but works), and
  the NSURL volume keys of each path given. Build: `swiftc -O -o build/probe probe.swift`.
- `run.sh dmg|chonk|chonklocal`: mounts a control DMG / a default chonkfs volume / a `-o local` one,
  runs the probe at +3 s and +10 s, unmounts. Every mount-touching command is bounded (bench/lib.sh).
  `dmg` and `chonk` were re-run from this folder; `chonklocal` ran only as an earlier scratch copy.
- `chonkprobe.fs`: the throwaway DA probe bundle (test only, not product code). `FSMediaTypes` matches
  the placeholder's IOMedia (`Size` 4096, `Whole`, `Leaf`, `Content Hint` ""), `autodiskmount` false,
  and `chonkprobe.util` answers `-p` with exit 255 (`FSUR_RECOGNIZED`) without reading the disk.

## `-o local` needs a temporary code switch

chonkfs never passes `local`. For a test, add this to `mount_args` in
`crates/chonkfs-mount-fuse/src/abi.rs` (after the `volname` option), build with
`CHONKFS_REQUIRE_FUSE=1 cargo build -p chonkfs-cli`, test with `CHONKFS_EXPERIMENT_LOCAL=1`, then revert
with `git checkout crates/chonkfs-mount-fuse/src/abi.rs` (never commit it). A binary built from the
switched source keeps the switch until the next build.

```rust
    if std::env::var_os("CHONKFS_EXPERIMENT_LOCAL").is_some() {
        args.push("-o".to_owned());
        args.push("local".to_owned());
    }
```

## Testing the bundle (needs the user's sudo)

```sh
sudo cp -R spikes/r4-finder-visibility/chonkprobe.fs /Library/Filesystems/ \
  && sudo chown -R root:wheel /Library/Filesystems/chonkprobe.fs
# DA rescans /Library/Filesystems when its mtime changes; no restart needed.
CHONKFS_EXPERIMENT_LOCAL=1 target/debug/chonkfs mount x.chonk   # -> /Volumes/x
# probe: VolumePath set on the placeholder, VolumeKind chonkprobe; x in FavoriteVolumes; ask the user
# to look at the sidebar/desktop. Eject with `chonkfs eject` (Finder's eject also works, tested once).
sudo rm -rf /Library/Filesystems/chonkprobe.fs                  # remove after the test
```

While installed, DA runs `chonkprobe.util` as root on every 4 KiB whole disk with no content hint.
Remove it after testing.

## Gotchas

- A `-o local` mount **without** the bundle leaves an empty `/Volumes/<name>` folder after eject;
  `/Volumes` is root-owned, so it takes `sudo rmdir`. With the bundle, DA removes the folder.
- macFUSE creates `/Volumes/<name>` itself; a plain `mkdir` there is denied.
- Finder's AppleScript `every disk` / `computer container` include hidden system volumes: useless as
  a visibility check. Visibility needs the user's eyes (or the FavoriteVolumes list from the probe).
- Finder's desktop "Connected servers" setting (`ShowMountedServersOnDesktop`) shows a default mount
  on the desktop; change it only with the user's OK and restore it (`tell application "Finder" to set
  desktop shows connected servers of Finder preferences to false`).
- Don't report this upstream: the user wants testing kept local.
