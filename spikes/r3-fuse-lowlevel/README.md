# Spike r3: libfuse3 low-level API under macFUSE's FSKit backend

Question: does the libfuse3 **low-level** (inode-based) API work with `-o backend=fskit`, and how does
FSKit actually behave (threads, request context, permissions, locks, mmap, fsync, unmount)? This
gates the design of `chonkfs-mount-fuse` (plan m3-vfs-fuse, step 0).

Environment: macOS 27.0.1 (Darwin 27.0.0), Apple Silicon, macFUSE 5.4.0, libfuse3 3.18.2
(`/usr/local`), `FUSE_USE_VERSION 318`, Darwin extensions on (`struct fuse_darwin_attr`). Probed
2026-10-12/13 (UTC).

## Run

```sh
./build.sh                                   # -> build/probe
mkdir -p /tmp/mnt
PROBE_CAPS_OFF=reply_buf build/probe -f -o backend=fskit /tmp/mnt 2> probe.log &
...                                          # exercise /tmp/mnt
umount /tmp/mnt                              # always unmount
```

`probe.c` is an in-memory file system that logs every callback to stderr: thread id, in-flight
count, op, ino, `fuse_req_ctx` uid/gid/pid/umask, `fh`, offsets, sizes, flags. On exit it prints
peak concurrency and per-op counts (`SUMMARY`). Knobs are environment variables, listed at the top
of `probe.c` (`PROBE_CAPS`, `PROBE_CAPS_OFF`, `PROBE_TIMEOUT`, `PROBE_PRELOAD[_SIZE]`,
`PROBE_READ_SLEEP_MS`, `PROBE_WRITE_SLEEP_MS`, `PROBE_ACCESS_*`, `PROBE_NO_ACCESS`, `PROBE_QUIET`, …).
`-s` selects the single-threaded loop, `-d` libfuse's debug trace.

## Headline findings (the ones that change the design)

1. **The low-level API works** (P1). `fuse_session_new` + `fuse_session_mount` +
   `fuse_session_loop_mt` with `-o backend=fskit` mounts and serves everything tried.
2. **Clear `FUSE_DARWIN_CAP_REPLY_BUF`** in `init` (on by default). With it on, every READ reply
   larger than **65,024 bytes** fails with EIO in FSKit (`FSVolumeConnector readFrom… error:5` in the
   unified log), even when the payload is copied into `fuse_darwin_req_get_reply_buf()`; the kernel
   then retries with ever smaller reads. With it off, 1 MiB reads work.
3. **fsync never reaches the file system.** `fsync(2)`, `F_FULLFSYNC`, `F_BARRIERFSYNC`, directory
   fsync and `sync(1)` produce no FSYNC/FSYNCDIR (and FLUSH never arrives either). The only effect
   is that dirty pages are written (WRITE). `write(2)` itself is synchronous: it returns only after
   the WRITE reply.
4. **`removexattr` arrives as SETXATTR with `size == 0`** (value non-NULL, flags 0); REMOVEXATTR is
   never sent. An empty-value `setxattr` looks identical.
5. **`RENAME_SWAP` arrives as a plain rename (flags 0)**: the target is replaced and the call returns
   success (4/4 runs). On APFS the same call swaps. The FS can't detect it.
6. **Every `stat` costs one ACCESS round trip, ~145 µs** (vs 1.4 µs on APFS), even when `access`
   is unimplemented (libfuse then answers ENOSYS, and FSKit keeps asking). GETATTR results are
   cached regardless of the returned timeout.
7. **`kill -9` of the daemon wedges the mount**: `umount -f` and even `mount(8)` hang in
   uninterruptible wait (see P18).
8. FSKit does **not** enforce mode bits and **ignores ACCESS denials**; the volume is mounted
   `noowners`. Writes/reads arrive with uid=gid=0, pid is always 0.

## Probe table

| # | Question | Answer | Evidence |
|---|---|---|---|
| P1 | Low-level session + `backend=fskit` mounts and serves ls/stat/cat/create/write/read/unlink/mkdir/rename? | **Yes.** Also symlink/readlink, rmdir, xattrs, statfs, mmap. | `echo hello > a.txt; cat; stat; mkdir d; mv a.txt d/b.txt; ls -la d; echo more >> d/b.txt; cat; rm; rmdir; ln -s; readlink` all succeeded; log shows CREATE, OPEN/WRITE/RELEASE, MKDIR, RENAME, READDIR, UNLINK, RMDIR, SYMLINK, READLINK. `mount`: `macfuse://<UUID> on …/mnt1 (macfuse, nodev, nosuid, noowners, noatime, fskit, mounted by ijat)`. `INIT … proto=7.19 capable_darwin=0xef want_darwin=0xcd max_write=4194304`. |
| P2 | Mount point in a temp dir outside `/Volumes`? `/Volumes/<name>` as a normal user? | **Both work.** Temp dir under `/private/tmp/…/scratchpad/mnt1` mounts. `/Volumes/chonkfs-probe-r3` (absent beforehand, `/Volumes` is root-owned 755) was created by macFUSE, owned by the user, and removed again on unmount. | `ls -ld /Volumes/chonkfs-probe-r3` before: "No such file"; during: `drwxr-xr-x ijat staff`; after `diskutil unmount`: "No such file". |
| P3 | Callbacks concurrent with `fuse_session_loop_mt`? With/without `FUSE_DARWIN_CAP_THREAD_SAFE`? | **Concurrent, including on the same inode; the cap makes no observable difference.** THREAD_SAFE is on by default (`want_darwin` 0xcd). | 32 files, `READ` sleeps 200 ms, `ls p* \| xargs -P8 -n1 cat`: loop_mt with cap → wall 0.94–0.97 s, `max_inflight=9`, 10 threads (3/3 runs); cap cleared (`want_darwin=0x4c`) → 0.93–0.96 s, `max_inflight=9` (3/3); `-s` → 6.73 s, `max_inflight=1` (3/3). Same file, 8 parallel `dd skip=k`: `max_inflight` 6 (cap on) / 9 (cap off), 1 run each. |
| P4 | What does `fuse_req_ctx` contain? | **uid/gid = caller's euid/egid for namespace ops; 0/0 for READ/WRITE (and some GETATTR/LOOKUP/ACCESS from system daemons); pid always 0; umask always 0** (modes arrive with the umask already applied: CREATE `mode=100644`, MKDIR `40755` under umask 022). | Over all logs: `5796 pid=0 umask=000` (no other value). CREATE 6× uid=501 gid=20; WRITE 21× uid=0 gid=0; READ 927× uid=0 gid=0; GETATTR 337× 0/0, 38× 501/20. |
| P5 | `chmod 000 f; cat f` as owner → EACCES or success? | **Success.** FSKit enforces no mode bits for the owner, and ACCESS replies are ignored: with ACCESS answering EACCES for mode-000 nodes, `cat` still read the file and `access(2)` returned true. Writing into a mode-000 dir and appending to a 000 file also succeed. `-o default_permissions` changes nothing. `noowners` can't be turned off (`-o owners` → "unknown option"). Other users: not testable (one account). | `PROBE_ACCESS_DENY000=1`: log `ACCESS ino=2 mask=0x204 -> err=13` then `OPEN ino=2 flags=0x0`, `cat` printed `secret`, `os.access(R_OK)` → `True` (2/2 runs). |
| P6 | Do READDIR/READ/WRITE arrive without OPENDIR/OPEN; with what `fi`/`fh`? | **Not observed.** Every READ/WRITE/READDIR (≈ 1,000 across all runs, incl. mmap and writeback) carried `fi` with an `fh` from a still-open OPEN/OPENDIR. GETATTR/SETATTR usually come with `fi=NULL`. Note: CREATE's handle is released immediately and the file is reopened (`CREATE` → `SETATTR` → `RELEASE fh=101` → `OPEN flags=0x1 fh=102` → `WRITE fh=102`). | `fhcheck.py`-style scan of all logs: 0 READ/WRITE/READDIR without a live matching handle. |
| P7 | `FUSE_DARWIN_CAP_CASE_INSENSITIVE` accepted? After `stat foo`, does `stat FOO` reach the fs? | **Accepted, and yes: FSKit sends `LOOKUP name=FOO`; the FS must match case-insensitively itself.** `pathconf(_PC_CASE_SENSITIVE)` turns 0 (case preserving stays 1). Without the cap: `stat FOO` → ENOENT after one LOOKUP (negative entry cached for the next stat). | `INIT set_darwin_flag case_insensitive -> accepted`, `want_darwin=0x4f`; LOOKUPs after `stat foo`: `2 name=FOO`; `echo y > Foo` then `ls` → only `foo`. |
| P8 | Max write/read sizes for `dd bs=1m`? | **WRITE ≤ 1 MiB** (also with `bs=4m`; `max_write` 4 MiB offered). **READ ≤ 1 MiB** with REPLY_BUF off (finding 2); reads are sequentially ramped (16 K, 32 K, 64 K, 128 K, … 1 MiB). | 8 MiB `dd bs=1m` / `bs=4m` → `8 × size=1048576`. 8 MiB read, REPLY_BUF off: `14 × size=1048576` + ramp. REPLY_BUF on: `dd` reads 0 bytes (EIO), threshold bisected to 65,024 OK / 65,025 EIO. |
| P9 | Do setxattr/getxattr (size-0 probes, `position`) reach the fs? Does fsync/F_FULLFSYNC arrive as FSYNC? | **xattrs: yes**, with size-0 size probes for get/list and `XATTR_CREATE`/`XATTR_REPLACE` flags passed through; `position` always 0 (also for `com.apple.ResourceFork`). **removexattr arrives as SETXATTR size 0** (finding 4). **fsync: no** (finding 3), 3/3 reps. | `xattr -d user.k f` → `SETXATTR name=user.k size=0 value=non-NULL flags=0x0`; `removexattr` of a missing name also → SETXATTR size 0 (and returned 0). Python `os.fsync`, `fcntl(fd, F_FULLFSYNC=51)`, `F_BARRIERFSYNC=85`, dir `fsync`, `sync`: ops seen = WRITE, ACCESS, GETATTR, STATFS only; FSYNC/FSYNCDIR/FLUSH count = 0 across all logs. |
| P10 | `umount` and `diskutil unmount`: does DESTROY arrive and the loop return? | **Yes, both.** `umount` returns in ~17 ms; DESTROY, then `fuse_session_loop_mt` returns 0. | Logs: `DESTROY tid=…` / `MAIN loop returned 0` / `MAIN exit 0` for `umount` (mnt1) and `diskutil unmount` (`/Volumes/chonkfs-probe-r3`, "Unmount successful"). |
| P11 | Unmount with a file open: EBUSY? `umount -f`? DESTROY in both? | **`umount` → EBUSY** ("Resource busy -- try 'diskutil unmount'"), `diskutil unmount` also fails; **`umount -f` succeeds**, DESTROY arrives, loop returns 0. **No RELEASE for the still-open handle**: the FS must treat DESTROY as "close everything". Writes already returned to the app had already arrived (write(2) is synchronous, P17 row). The holder process survives (its later reads would fail). | Held `os.open(f)`: `umount rc=1`, `diskutil rc=1`, `umount -f rc=0`; log ends `OPEN ino=2 … fh=102`, `DESTROY`, `loop returned 0` (no `RELEASE fh=102`). With dirty data (`write` then `umount -f` 1.5 s later): `WRITE size=10 off=0` before DESTROY, 2/2 runs. |
| P12 | `flock(LOCK_EX)` and `fcntl(F_SETLK)` on the mount? | **Local-only, same as APFS.** Both succeed and exclude other processes (EAGAIN for them); GETLK/SETLK/FLOCK never reach the FS. | Python: holder `flock` ok; second process `flock`/`lockf` → `[Errno 35]`; identical results on an APFS file; daemon saw only ACCESS/OPEN/RELEASE/STATFS. |
| P13 | mmap write + msync, read back; mmap read of written data? | **Both work.** `msync` produces a WRITE (16 KiB page) with the mmap's handle; data reads back through `read(2)`; mmap read of a file written via `write(2)` sees the data. | 2/2 runs: `READ size=32768 off=0`, `READ size=32768 off=32768`, `WRITE size=16384 off=0`; read back `b'MMAPWRITE!'`. |
| P14 | `renamex_np` `RENAME_SWAP`/`RENAME_EXCL` with `FUSE_DARWIN_CAP_RENAME_EXT`? | **SWAP: broken** — arrives as `flags=0x0`, target replaced, call returns 0, with or without the cap (4/4; finding 5). **EXCL**: existing target → EEXIST from the kernel without reaching the FS; missing target → arrives as `flags=0x4` with the cap (default on), `flags=0x0` without it. `mv` sends `flags=0x4`. | `SWAP a<->b rc 0 … a=ENOENT b=A`; APFS control: `a=B b=A`. `RENAME name=c newname=d flags=0x4`. |
| P15 | Does `fsname=` show in `mount` / `f_mntfromname`? | **No.** `mount` and `df` show `macfuse://<UUID>` whatever `fsname=` says. `-o volname=X` does set the volume name (`getattrlist ATTR_VOL_NAME` = `ChonkProbe`; default `macFUSE Volume`). | `mount`: `macfuse://3BA4E105-… on …/mnt15 (macfuse, …)` with `fsname=chonkfs-probe`. |
| P16 | Attr/entry timeouts honoured (GETATTR/LOOKUP counts, timeout 0 vs 60)? | **No for attributes**: 100 `stat`s of an untouched file → 2 LOOKUP, 0 GETATTR with timeout 0 *and* 60, and again 0 GETATTR 3 s later. Instead each `stat` sends one ACCESS (mask 0x88004). | Counts per 100 stats: `timeout=0: 102 ACCESS 2 LOOKUP`, after 3 s `101 ACCESS`; `timeout=60` same. |
| P17 | O_APPEND writes: which offset arrives? | **Absolute, page-granular offsets; O_APPEND is never visible.** OPEN flags lose `O_APPEND` (`0x9` → `0x1`); the kernel reopens O_RDWR, READs the tail page, and WRITEs from the page start to the new EOF. Writes generally re-send whole cached ranges (`echo more >> f` → `WRITE size=11 off=0`). `write(2)` blocks until the WRITE reply (500 ms sleep in WRITE → 10-byte write took 0.506 s). | 100,000-byte file + 5-byte append: `OPEN flags=0x1`, `OPEN flags=0x2`, `READ size=2048 off=98304`, `WRITE size=1701 off=98304`; result size 100005, tail `aaaaaAPPND`. |
| P18 | After `kill -9` of the daemon, does `umount -f` recover the mount point? | **No (so far).** After `kill -9`, `mount(8)` hangs in state `U`, and `umount -f` hangs in `UN` after printing "pthread_cond_timeout failed; continuing with unmount: Operation timed out". The macFUSE FSKit module process stays up; unified log shows its connection to the dead daemon invalidated. See "P18 status" below. | `ps`: `mount` (U, 6+ min), `umount -f …/mnt18` (UN, 2+ min). |
| P19 | µs/op for 10,000 `stat` on the probe mount vs APFS? | **≈ 142–158 µs/stat on FSKit vs 1.4 µs on APFS (~100×).** Same with timeout 0 or 60, with ACCESS_EXT cleared, and with `access` unimplemented (libfuse's `-d` trace still shows `opcode: ACCESS` per stat). This is the per-round-trip floor. | `stat10k.py` (Python `os.stat` loop, `time.perf_counter`, 3 × 10,000): APFS `1.4 1.4 1.4`; probe `144.6 142.0 144.8`, `144.7 145.0 142.3`, ACCESS_EXT off `149.6 141.5 141.4`, no access op `157.7 155.6 150.3` / `151.8 148.2 147.5`. Python overhead is inside the 1.4 µs APFS figure. |

## Other observations

- Default Darwin caps: `capable_darwin=0xef` (all but FALLOCATE), `want_darwin=0xcd` (THREAD_SAFE,
  ACCESS_EXT, RENAME_EXT, PAYLOAD_BUF, REPLY_BUF). CASE_INSENSITIVE and SETVOLNAME are opt-in.
- After CREATE/MKDIR/SYMLINK, FSKit immediately sends SETATTR `to_set=0x90000006`
  (uid, gid, BTIME, FLAGS); for symlinks also MODE.
- `st_ino` seen by apps is not the FUSE ino: root (ino 1) shows as 2, other inodes as ino + 2
  (ino 5, 6, 7 → st_ino 7, 8, 9). Stable for a given ino.
- macOS probes many names (`.DS_Store`, `._<name>`, `.Spotlight-V100`, `.metadata_never_index`,
  `DCIM`, `.hidden`) via LOOKUP right after mount and after creates; STATFS is called very often
  (≈ 30–60 per short session).
- Directory enumeration is followed by FORGET_MULTI (BATCH_FORGET), matching the 5.3.1 notes.

## P18 status (unresolved when the spike stopped)

Sequence (2026-10-12 ~18:01Z): mounted `…/scratchpad/mnt18`, wrote a file, `kill -9 <probe pid>`.
Then:

- `mount` (no arguments) hung in state `U` — two instances, still stuck after 8 minutes.
- `umount -f <mnt>` printed `pthread_cond_timeout failed; continuing with unmount: Operation timed
  out` and hung in `UN` (still stuck after 4 minutes).
- `diskutil unmount force <mnt>` did **not** target the FUSE mount: it resolved the path to the
  containing volume and tried to force-unmount `Data on disk3s5` (the system data volume), which
  failed. **Never point `diskutil unmount force` at a dead FUSE mount point.**
- The macFUSE FSKit module process (`io.macfuse.app.fsmodule.macfuse`) stayed up; the unified log
  shows its connection to the dead daemon invalidated
  (`/usr/bin/log show --predicate 'process CONTAINS "macfuse" OR process == "fskitd"'`).

The spike stopped here (plan: a wedged FSKit mount is stop-and-report; no reboot, no killing
processes the spike didn't start). Consequence for the design: the daemon must never die without
unmounting (signal handlers that unmount, panic = abort only after unmount is impossible), and the
CLI must not run bare `mount`/`diskutil … force` to inspect or clean up.
