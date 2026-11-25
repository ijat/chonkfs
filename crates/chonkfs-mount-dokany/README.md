# chonkfs-mount-dokany

Serves a chonkfs volume on Windows x86_64 through [Dokany](https://dokan-dev.github.io/) 2.x. It is the Windows `ServingBackend`: `chonkfs mount IMAGE X:` runs it, `chonkfs eject X:` ends it. Decisions and measurements: `DECISIONS.md` → "OS ports M6" (D93-D107, P65-P78); design: `DESIGN.md` §3 → Windows.

**On Windows chonkfs uses the Dokany library (`dokan2.dll`), which is licensed under the GNU Lesser General Public License v3; see [`licenses/dokany/`](../../licenses/dokany/).** chonkfs loads the copy Dokany's installer put in System32 and ships none of Dokany.

## Layout

| Path | What |
|---|---|
| `src/mapping/` | Names, DOS attributes, NTSTATUS values, the `ZwCreateFile` disposition table, a handle table and the operations over `Arc<dyn chonkfs_vfs::Filesystem>`. Sees only `chonkfs-vfs` and std, forbids `unsafe`, compiles and is tested on every OS, and is what another Windows layer would reuse. |
| `csrc/dokany_shim.{c,h}` | Our own C shim over `dokan.h`: loads `dokan2.dll`, fills Dokany's operation table, checks the requester, mounts, waits. Compiled with warnings as errors. |
| `src/ffi.rs`, `src/glue.rs`, `src/session.rs` | The Rust side of the shim: the plain-typed interface, the callbacks (each under `catch_unwind`), and the mount's lifecycle (stop event, init, serve, close, destroy). Every `unsafe` block of the crate is here, each with a `// SAFETY:` comment. |
| `src/stub.rs` | The backend when Dokany's headers were absent at build time or the OS isn't Windows: `check_available` says why, `serve` fails with the same `MountError::Unavailable`. |
| `build.rs` | Finds the headers, compiles the shim, or selects the stub. |
| `tests/smoke.rs`, `tests/standins.rs` | Gated Windows tests: an in-process mount on a free letter, and the stand-ins of the milestone's hard stop. |

## Building

Needs Dokany's development files (the Dokany MSI run with `INSTALLDEVFILES=1`), but links no Dokany library.

- `build.rs` reads `CHONKFS_DOKANY_DIR`, else the `DokanLibrary2` variable the installer sets; `<dir>\include\dokan\dokan.h` must exist.
- Headers missing: a `cargo` warning and the stub (so a host without Dokany, such as CI's `windows-latest`, still builds). `CHONKFS_REQUIRE_DOKANY=1` makes that a build error; the Windows gate sets it. `CHONKFS_DOKANY_DIR=C:\nonexistent` builds the stub on purpose.
- Any other OS builds `mapping` and the stub; `CHONKFS_REQUIRE_DOKANY=1` there is a build error.

## What it does at run time

- Loads `dokan2.dll` with `LoadLibraryExW(L"dokan2.dll", NULL, LOAD_LIBRARY_SEARCH_SYSTEM32)`, requires its path to be `<System32>\dokan2.dll` and exactly one `dokan2.dll` module in the process, resolves every function with `GetProcAddress`, and accepts `DokanVersion()` 200 to 299 with a driver that answers; anything else is `MountError::Unavailable`.
- Mount points are drive letters (`X:`); only the letter reaches Dokany's options.
- In `ZwCreateFile` only the mounting user and `SYSTEM` are let in (requester token's user SID); anything else, or a token it can't read, is `STATUS_ACCESS_DENIED`. The token must also be unconfined: integrity below medium, an AppContainer, a restricted or write-restricted token, or an impersonation level below `SecurityImpersonation` is refused even for the mounting user (stricter than NTFS). Measured: a low-integrity `cmd` was refused `type`, `echo >` and `dir`; the other token forms are unit-tested on tokens built from the process's own, and the AppContainer test is in the code but was not exercised.
- `readdir` omits stored names no Windows path can name (names holding `\` or `:`; `names::listable`; other characters Windows refuses in a name, such as `*?<>|"`, are still listed): they stay in the image, aren't listed or openable on Windows, and a folder holding only such names can't be deleted there.
- `serve` creates the process's stop event (`Local\chonkfs-stop-<pid>`) before mounting and ends on the event, a console Ctrl-C/Ctrl-Break/close, or the volume removed from outside; then it closes Dokany's handle, releases the files Dokany never closed, runs `Filesystem::destroy` once, and returns.
- `unmount(mountpoint, force)` is `DokanRemoveMountPoint`, bounded by `UNMOUNT_TIMEOUT`; it never kills anything.
- One serving mount per process.

## Tests

- Everywhere: `cargo test -p chonkfs-mount-dokany` runs the `mapping` unit and property tests (and, on Windows, the C shim's own checks, such as the requester decision for a list of SIDs).
- Windows, gated (`#[ignore]`, `CHONKFS_MOUNT_TESTS=1`, `--ignored --test-threads=1`; one mount per process; every wait bounded; nothing is ever killed):
  - `cargo test -p chonkfs-mount-dokany --test smoke`: write and read 1 MiB through a mount, stop by event, stop by `DokanRemoveMountPoint` from another thread, a handle left open at the stop, a second serve and a directory mount point refused.
  - `cargo test -p chonkfs-mount-dokany --test standins`: `winfsp-tests` one process per test (`CHONKFS_WINFSP_TESTS` names `winfsp-tests-x64.exe`; every name in `tests/winfsp-tests-pass.txt` must pass), `fsx.exe` (`CHONKFS_FSX`), the 45-second rewrite loop that keeps the image under 14,680,064 bytes, a decoy-`dokan2.dll` probe (beside the executable, in the current directory, on `PATH`) and the requester probe (scheduled tasks as `SYSTEM` and `LOCAL SERVICE`, created and deleted by the test). `CHONKFS_CLI` names the `chonkfs.exe` that `check`s each closed image, `CHONKFS_ROUND` numbers the round, `CHONKFS_KEEP_IMAGES=<dir>` keeps the images. Needs `winfsp-tests` and `fsx.exe`, which are not in this repository; exclusive use of the machine (nothing else may mount).
- The CLI's gated suites (`posix`, `e2e`, `mount`) run on Windows too, through this backend: see `CLAUDE.md` for the commands.

## Not done

Directory mount points; alternate data streams, reparse points, hard links, extended attributes, stored security descriptors, byte-range locks that conflict across handles (36 of the 78 `winfsp-tests` fail on those and on Dokany's own limits: `DESIGN.md`); Dokany 3 (`dokan3.dll`).
