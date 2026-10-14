# DRAFT (local only, not posted): macfuse-local never replies to `setOtherAttributeOf`; fsync/ftruncate hang in `lifs_wait_req_completion`

Status: a local draft. The user decides whether to report it; don't post it anywhere.

## Environment

- macOS 27.0.1 (26A434), Apple Silicon (MacBookPro18,1), kernel `kernel.release.t6000` 27.0.0, lifs kext `com.apple.filesystems.lifs (1)`.
- macFUSE 5.4.0, FSKit backend (`-o backend=fskit`), module `io.macfuse.app.fsmodule.macfuse-local` 2.0 (11); libfuse 3.18.2 low-level API, `fuse_session_loop_mt`.
- Mount options: `backend=fskit`, `volname=…`, `local`. Without `local` the same workload never hangs (28 runs).

## Summary

On a `-o local` (block-resource) FSKit volume, a process calling `fsync`/`F_FULLFSYNC` or `ftruncate` on a file can hang forever in state U. lifs waits for a reply to a setfsattr request that it sends at the end of `lifs_fsync_internal`. On the module side that request is an FSKit `setOtherAttributeOf:named:value:…` call, and the module never calls its reply handler. The FUSE file system answered every request it received, and no FUSE request was sent for the hung call.

## Repro

1. Mount a FUSE file system with `-o backend=fskit -o local` on a scratch directory.
2. Run fsx 0.3.2 (`cargo install fsx --version =0.3.2`) on one file in it: `fsx -v -N 10000 -S <seed> -f fsx.toml <mp>/f.dat`, with this `fsx.toml`:
   ```toml
   flen = 1048576
   nomsyncafterwrite = false

   [opsize]
   max = 131072

   [weights]
   close_open = 2
   fsync = 1
   fdatasync = 1
   truncate = 3
   ```
   (mapread, mapwrite, read and write keep their default weights.)
3. Run seeds 101, 202, 303, 404 one after another on the same mount.

Observed: 2 hangs in 6 seeds (seed 404 after 3 clean seeds; seed 202 after 1 clean seed). The hang is intermittent: each seed makes hundreds of fsync and truncate calls. fsx's own log ends with the op in progress (`9165 fsync`), and its process stays in state U with its CPU time frozen.

## Stacks (spindump)

Hang 1, entered through `ftruncate`:
```
fsx  ftruncate
  vnode_setattr
    lifs_vnop_setattr + 340
      lifs_fsync_internal + 1360
        lifs_setfsattr_request + 508
          lifs_wait_req_completion + 120
            lck_mtx_sleep            (no "blocked by" owner)
```
Later callers on the same vnode block behind it:
```
ls          fstatat → vnode_getattr → lifs_vnop_getattr + 168 → IORWLockRead   (blocked by krwlock for reading owned by fsx thread …)
umount -f   fsctl → lifs_sync + 440 → vnode_iterate → lifs_sync_callback → VNOP_FSYNC → lifs_fsync_internal + 204 → IORWLockWrite (blocked by krwlock for writing owned by fsx thread …)
fseventsd   thread "com.apple.fseventsd.client.<Finder pid>.Finder": lstat → lifs_vnop_getattr → IORWLockRead (blocked by krwlock owned by fsx thread …)
```

Hang 2, entered through `F_FULLFSYNC` (Rust `File::sync_all`):
```
fsx  __fcntl
  VNOP_IOCTL + 256
    lifs_vnop_ioctl + 924
      lifs_fsync_internal + 1360
        lifs_setfsattr_request + 508
          lifs_wait_req_completion + 120
            lck_mtx_sleep            (no owner)
```
In both hangs the module process has only its main run-loop thread (`mach_msg2_trap`) plus one idle workqueue thread, and holds nothing visible. The FUSE server's worker threads wait in `MFChannelCopyNextMessage` with nothing in flight. The mount's `lifs_req_callback`, `lifs_io_strategy` and `lifs_buffer_pool_copy` threads are idle.

## Module log

After one SIGTERM to the module instance serving the hung volume:
```
-[FSModuleExtension handleSignal:]: bundleID (<private>) received signal (15) - initiating kernel unmount
-[FSModuleExtension kernelForceUnmount]: triggering kernel force unmount for 1 volume(s)
(lifs) methodKernelUnmount: triggering vfs_unmountbyfsid for mount_ref 5 (mount <private>)
Remaining transactions after SIGTERM: 2 (1 os_transaction + 1 xpc_transaction_begin), list follows
os_transaction: 'setOtherAttributeOf:named:value:auditToken:requestID:replyHandler:', created 621 sec ago
```
The last two lines repeat every 0.5 s. The transaction was created at the second the fsx log stopped.

## FUSE side

With `-o debug`, every request is paired with a reply by unique id, and no error reply is near the hang. The last requests before and after the hang are `FSYNC` on the file's nodeid, each answered `success`. A few more `FSYNC` + `STATFS` requests keep arriving every 30–60 s after the hang and are answered too. There is no `SETATTR` or other request corresponding to the hung call. Under the FSKit transport every request shows `pid: 0`.

## After SIGTERM to the module

The volume leaves the mount table within 5 s, but the hung caller stays in U and the module process itself then stays in U. The FUSE server receives no `DESTROY`. Recovery needs a reboot.

## Not determined

- Whether mmap is needed. The workload mixes mmap reads/writes with truncate and fsync; a run without mmap wasn't done.
- What the "other attribute" being set is.
