//! What differs between the operating systems the suites run on, in one place
//! (plan D10): a test asks here instead of testing `cfg` itself. Each system
//! has its own arm (macOS, Linux, Windows); none is "everything else", so a
//! new target fails to compile here instead of silently taking another's.
//! What only the xattr, link and mode tests ask (`NO_ATTRIBUTE`,
//! `EMPTY_PLAIN_SETXATTR_STORES`, `LINK_XATTR`) has no Windows arm: those
//! tests don't run there (Dokany has no xattr, symlink or mode operation in
//! this mapping), and each says so with an `only-on:` line.

/// The owner `chonkfs create` gives the root of a new volume: the caller's
/// own ids on macOS and Linux, 0/0 on Windows (D10), which has no ids and
/// where chonkfs checks no permissions.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn expected_owner() -> (u32, u32) {
    (
        rustix::process::getuid().as_raw(),
        rustix::process::getgid().as_raw(),
    )
}

/// The owner `chonkfs create` gives the root of a new volume (see above).
#[cfg(windows)]
pub fn expected_owner() -> (u32, u32) {
    (0, 0)
}

/// Whether this build can serve a mount (a build without libfuse3 is a stub
/// that can't); the error says why not.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn mount_layer() -> Result<(), String> {
    chonkfs_vfs::ServingBackend::check_available(&chonkfs_mount_fuse::FuseBackend)
        .map_err(|e| e.to_string())
}

/// Whether this build can serve a mount (a build without Dokany's headers is
/// a stub that can't; so is a machine without Dokany 2.x installed); the
/// error says why not. A stub build's reason contains "built without Dokany".
#[cfg(windows)]
pub fn mount_layer() -> Result<(), String> {
    chonkfs_vfs::ServingBackend::check_available(&chonkfs_mount_dokany::DokanyBackend)
        .map_err(|e| e.to_string())
}

/// The spelling a case-only or normalization-only rename leaves on a
/// case-insensitive volume (`from` renamed to `to`, which look up to the same
/// name). macOS applies the rename, so the new spelling is stored. On Linux
/// the kernel sees one inode behind both names and skips the rename without
/// asking the file system (`vfs_rename`: `source == target` returns 0), so the
/// old spelling stays (plan D12). Renaming through a temporary name changes
/// the spelling on both.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn case_only_rename_result<'a>(from: &'a str, to: &'a str) -> &'a str {
    if cfg!(target_os = "linux") { from } else { to }
}

/// The spelling a case-only or normalization-only rename leaves (see above):
/// Windows asks the file system, which applies the rename (r6 DK-N2:
/// `ren Foo fOO` lists `fOO`), so the new spelling is stored.
#[cfg(windows)]
pub fn case_only_rename_result<'a>(_from: &'a str, to: &'a str) -> &'a str {
    to
}

/// Whether the mount table names `needle`, a mount point's unique directory
/// name, read with a bounded wait (T3): macOS lists it with `/sbin/mount`.
#[cfg(target_os = "macos")]
pub fn mount_table_mentions(needle: &str) -> bool {
    let o = super::run_bounded(&mut std::process::Command::new("/sbin/mount"));
    assert!(o.status.success(), "mount: {o:?}");
    super::text(&o.stdout).contains(needle)
}

/// Whether the mount table names `needle`: Linux reads `/proc/self/mounts`
/// (no tool to run), on a thread with a bounded wait.
#[cfg(target_os = "linux")]
pub fn mount_table_mentions(needle: &str) -> bool {
    let needle = needle.to_owned();
    super::within("read the mount table", move || {
        std::fs::read_to_string("/proc/self/mounts")
            .expect("/proc/self/mounts")
            .contains(&needle)
    })
}

/// What [`mount_table_mentions`] and [`process_mentions`] look for to find
/// the mount at `mp`: its unique directory name on macOS and Linux.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn mount_needle(mp: &std::path::Path) -> String {
    mp.file_name().unwrap().to_string_lossy().into_owned()
}

/// What [`mount_table_mentions`] and [`process_mentions`] look for to find
/// the mount at `mp`: the drive letter (upper case, no colon) on Windows.
#[cfg(windows)]
pub fn mount_needle(mp: &std::path::Path) -> String {
    let text = mp.to_string_lossy();
    let letter = text.chars().next().expect("a drive letter");
    assert!(
        letter.is_ascii_alphabetic() && text[1..].starts_with(':'),
        "{mp:?} is not a drive letter"
    );
    letter.to_ascii_uppercase().to_string()
}

/// Whether the mount table names `needle` (see [`mount_needle`]): Windows has
/// no mount table to read, the letter is either in use or free, which the
/// object manager answers without reaching any volume (no wait to bound).
#[cfg(windows)]
pub fn mount_table_mentions(needle: &str) -> bool {
    let &[letter] = needle.as_bytes() else {
        panic!("{needle:?} is not a drive letter");
    };
    chonkfs_win32::drive_letter_in_use(letter)
}

/// A new, unique, empty mount point for `env`, never one of `taken` (the
/// env's own): a unique directory under `$TMPDIR` on macOS and Linux.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn new_mountpoint(_taken: &[std::path::PathBuf]) -> std::path::PathBuf {
    let mp = std::env::temp_dir().join(super::unique_name());
    std::fs::create_dir(&mp).unwrap();
    mp
}

/// A new mount point for `env`: the highest free drive letter from `Z:`
/// down that is not one of `taken` (the env's own), as `Z:\`, the form that
/// joins into an absolute path. Nothing is created; the mount takes the letter.
#[cfg(windows)]
pub fn new_mountpoint(taken: &[std::path::PathBuf]) -> std::path::PathBuf {
    let own = |letter: u8| taken.iter().any(|t| mount_needle(t).as_bytes() == [letter]);
    let letter = (b'D'..=b'Z')
        .rev()
        .find(|&l| !chonkfs_win32::drive_letter_in_use(l) && !own(l))
        .expect("no free drive letter");
    std::path::PathBuf::from(format!("{}:\\", letter as char))
}

/// A mount point for a test that is refused before anything mounts, next to
/// `dir`'s other files: an empty directory `dir/mnt` on macOS and Linux.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn mountpoint_in(dir: &std::path::Path) -> std::path::PathBuf {
    let mp = dir.join("mnt");
    std::fs::create_dir(&mp).unwrap();
    mp
}

/// A mount point for a test that is refused before anything mounts: a free
/// drive letter on Windows, which nothing is mounted on or created for.
#[cfg(windows)]
pub fn mountpoint_in(_dir: &std::path::Path) -> std::path::PathBuf {
    new_mountpoint(&[])
}

/// After an eject, nothing is left of the mount at `mp`: the mount point is
/// an empty directory again (bounded) on macOS and Linux.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn assert_unmounted(mp: &std::path::Path) {
    let mp = mp.to_owned();
    assert!(
        super::within("list", move || std::fs::read_dir(mp).map(|d| d.count())).unwrap() == 0,
        "unmounted mount point is empty"
    );
}

/// After an eject, nothing is left of the mount at `mp`: the drive letter is
/// free again on Windows.
#[cfg(windows)]
pub fn assert_unmounted(mp: &std::path::Path) {
    assert!(
        !mount_table_mentions(&mount_needle(mp)),
        "{} is still in use",
        mp.display()
    );
}

/// Whether any process's command line mentions the mount `needle` (see
/// [`mount_needle`]) and `chonkfs`: a bounded `pgrep` (T3) on macOS and Linux.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn process_mentions(needle: &std::path::Path) -> bool {
    let o = super::run_bounded(
        std::process::Command::new("/usr/bin/pgrep")
            .arg("-f")
            .arg(needle),
    );
    o.status.success()
}

/// Whether any process's command line mentions `chonkfs` and the mount point
/// `needle` (`Z:\`), from the CIM process table through PowerShell, bounded
/// (T3). The query's own command line never holds the text: it goes in
/// through the environment, and the query's pid is left out.
#[cfg(windows)]
pub fn process_mentions(needle: &std::path::Path) -> bool {
    let o = super::run_bounded(
        std::process::Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command"])
            .arg(
                "$n = $env:CHONKFS_NEEDLE; \
                 $hits = @(Get-CimInstance Win32_Process | Where-Object { \
                   $_.ProcessId -ne $PID -and $_.CommandLine -and \
                   $_.CommandLine.Contains('chonkfs') -and $_.CommandLine.Contains($n) }); \
                 if ($hits.Count -gt 0) { exit 0 } else { exit 3 }",
            )
            .env(
                "CHONKFS_NEEDLE",
                needle.as_os_str().to_string_lossy().trim_end_matches('\\'),
            ),
    );
    match o.status.code() {
        Some(0) => true,
        Some(3) => false,
        _ => panic!("process listing failed: {o:?}"),
    }
}

/// What another process can see of the process `pid`: its command line and,
/// through `ps eww`, its environment. Bounded (T3).
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn shown_process(pid: i32) -> String {
    let o = super::run_bounded(std::process::Command::new("ps").args([
        "eww",
        "-o",
        "command=",
        "-p",
        &pid.to_string(),
    ]));
    super::text(&o.stdout)
}

/// The command line of the process `pid`, from the CIM process table through
/// PowerShell. Bounded (T3).
#[cfg(windows)]
pub fn shown_process(pid: i32) -> String {
    let o = super::run_bounded(
        std::process::Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command"])
            .arg(
                "(Get-CimInstance Win32_Process \
                 -Filter \"ProcessId=$env:CHONKFS_PID\").CommandLine",
            )
            .env("CHONKFS_PID", pid.to_string()),
    );
    super::text(&o.stdout)
}

/// Ends what `env` mounted at `mp`, at the end of a test: `eject`, and
/// `eject --force` when that answers "can't" (exit 1). Reports a failure on
/// stderr; nothing is left to name on macOS and Linux (`None`).
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn release_mount(env: &super::Env, mp: &std::path::Path) -> Option<String> {
    // `eject` checks the daemon is alive before unmounting and says "no
    // chonkfs mount registered" if it's gone already.
    let o = env.eject(mp);
    if o.status.code() == Some(1) {
        let o = env.chonkfs(&[
            std::path::Path::new("eject"),
            std::path::Path::new("--force"),
            mp,
        ]);
        if !o.status.success() {
            eprintln!("cleanup: forced eject of {} failed: {o:?}", mp.display());
        }
    }
    None
}

/// Ends what `env` mounted at the drive `mp`, at the end of a test: when the
/// letter is still in use, `chonkfs eject`, then `eject --force`, each
/// bounded to 10 s; never a kill (T1). Returns what is left, naming the
/// letter, or the pid of the command that didn't answer.
#[cfg(windows)]
pub fn release_mount(env: &super::Env, mp: &std::path::Path) -> Option<String> {
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    const STEP: Duration = Duration::from_secs(10);
    let letter = mount_needle(mp);
    let free_within = |limit: Duration| {
        let deadline = Instant::now() + limit;
        while mount_table_mentions(&letter) {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(super::POLL);
        }
        true
    };
    if free_within(Duration::ZERO) {
        return None;
    }
    for force in [false, true] {
        let mut cmd = env.command();
        cmd.arg("eject");
        if force {
            cmd.arg("--force");
        }
        let mut child = cmd
            .arg(mp)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let (out, err) = (
            super::drain(child.stdout.take().unwrap()),
            super::drain(child.stderr.take().unwrap()),
        );
        let Some(status) = super::wait_child_for(&mut child, STEP) else {
            return Some(format!(
                "drive {letter}: `chonkfs eject{}` (pid {}) didn't finish within {STEP:?}; left alone",
                if force { " --force" } else { "" },
                child.id()
            ));
        };
        if !status.success() {
            let say = |h: std::thread::JoinHandle<Vec<u8>>| super::text(&h.join().unwrap());
            eprintln!(
                "cleanup: `eject{}` of {} exited {status}: {}{}",
                if force { " --force" } else { "" },
                mp.display(),
                say(out),
                say(err)
            );
        }
        if free_within(STEP) {
            return None;
        }
    }
    Some(format!(
        "drive {letter}: still in use after `eject` and `eject --force`; clear it by hand with `dokanctl /u {letter}:`"
    ))
}

/// A number that goes up when the image is committed (see
/// [`super::commit_marker`]): the commit sequence of the newest start header,
/// read from the file the daemon holds under its lock.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn try_commit_marker(image: &std::path::Path) -> Option<u64> {
    super::try_header_sequence(image)
}

/// A number that goes up when the image is committed: Windows' lock on an
/// open image is mandatory, so no other handle can read a byte of it and the
/// headers can't be read while a daemon serves it. Every commit writes the
/// image, which moves its last-write time (100 ns ticks since 1601, read
/// from an open handle: r6 DK-F1 saw it move at the flush), so that is the
/// marker; any other write to the image moves it too, which on these tests'
/// schedules only a commit does.
#[cfg(windows)]
pub fn try_commit_marker(image: &std::path::Path) -> Option<u64> {
    use std::os::windows::fs::MetadataExt;
    let file = std::fs::File::open(image).ok()?;
    Some(file.metadata().ok()?.last_write_time())
}

/// The Win32 error a 256-unit file name is refused with, measured on Dokany:
/// `ERROR_INVALID_NAME` (the mapping's `STATUS_OBJECT_NAME_INVALID`), not
/// `ERROR_FILENAME_EXCED_RANGE` (Windows only: on macOS and Linux the test
/// asks for `ENAMETOOLONG` itself).
#[cfg(windows)]
pub const NAME_TOO_LONG_CODE: i32 = 123;

/// The pid of a process that has run and been reaped: `/usr/bin/true` on
/// macOS and Linux.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn exited_pid() -> u32 {
    let mut child = std::process::Command::new("/usr/bin/true").spawn().unwrap();
    let pid = child.id();
    child.wait().unwrap();
    pid
}

/// The pid of a process that has run and been reaped: `cmd /c exit 0` on
/// Windows.
#[cfg(windows)]
pub fn exited_pid() -> u32 {
    let mut child = std::process::Command::new("cmd")
        .args(["/c", "exit", "0"])
        .spawn()
        .unwrap();
    let pid = child.id();
    child.wait().unwrap();
    pid
}

/// The error a write to a read-only mount fails with: `EROFS` on macOS and
/// Linux (the one-to-one `ReadOnlyFilesystem`, D14).
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[track_caller]
pub fn assert_read_only_error(err: &std::io::Error) {
    assert_eq!(err.kind(), std::io::ErrorKind::ReadOnlyFilesystem, "{err}");
}

/// The error a write to a read-only mount fails with: Dokany's
/// `WRITE_PROTECT` volume gives `ERROR_WRITE_PROTECT` (19).
#[cfg(windows)]
#[track_caller]
pub fn assert_read_only_error(err: &std::io::Error) {
    assert_eq!(err.raw_os_error(), Some(19), "{err}");
}

/// Whether `eject` refuses (exit 1, "busy") while a file on the volume is
/// open: macOS and Linux do. Windows never reports busy (D7): the stop event
/// ends the volume and the holder's next call fails.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub const EJECT_REFUSES_BUSY: bool = true;
/// Whether `eject` refuses while a file is open (see above).
#[cfg(windows)]
pub const EJECT_REFUSES_BUSY: bool = false;

/// The program that runs a Python 3 snippet (`python -I -c`): the system
/// Python on macOS and Linux, the one on `PATH` on Windows.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub const PYTHON: &str = "/usr/bin/python3";
/// The program that runs a Python 3 snippet (see above).
#[cfg(windows)]
pub const PYTHON: &str = "python";

/// "No such attribute".
#[cfg(target_os = "macos")]
pub const NO_ATTRIBUTE: rustix::io::Errno = rustix::io::Errno::NOATTR;
/// "No such attribute".
#[cfg(target_os = "linux")]
pub const NO_ATTRIBUTE: rustix::io::Errno = rustix::io::Errno::NODATA;

/// Whether an empty value set without flags is stored (Linux, D7) rather than
/// read as a removal (macOS, D18).
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub const EMPTY_PLAIN_SETXATTR_STORES: bool = cfg!(target_os = "linux");

/// An attribute name a symlink can carry: Linux refuses `user.*` on anything
/// but regular files and directories (`xattr_permission`), but takes a name
/// outside the kernel's namespaces.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub const LINK_XATTR: &str = if cfg!(target_os = "linux") {
    "chonkfs.link"
} else {
    "user.link"
};

/// Whether a forced unmount ends the daemon while a file on the volume is
/// still open: macOS's FSKit ends the volume at once; Linux's forced unmount
/// is a lazy detach (D6) and the daemon exits once the file is closed.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub const FORCED_UNMOUNT_ENDS_OPEN_FILES: bool = cfg!(target_os = "macos");
/// Whether a forced unmount ends the daemon while a file is still open:
/// Dokany ends the volume at every stop (r6 K5), open files or not.
#[cfg(windows)]
pub const FORCED_UNMOUNT_ENDS_OPEN_FILES: bool = true;

/// Whether a file on the volume reports a birth time (`created()`): macOS
/// does; Linux's FUSE interface has no field for it.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub const HAS_BIRTH_TIME: bool = cfg!(target_os = "macos");
/// Whether a file on the volume reports a birth time: Dokany's
/// `ftCreationTime` is the core's birth time.
#[cfg(windows)]
pub const HAS_BIRTH_TIME: bool = true;

/// Takes the lock a serving daemon holds for as long as it lives, so a
/// registry entry written by hand reads as `Alive`: on macOS and Linux the
/// entry file's own lock (`flock`), which must exist already.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn hold_alive(entry: &std::path::Path) -> std::fs::File {
    let file = std::fs::File::open(entry).expect("open the entry");
    file.try_lock().expect("lock the entry");
    file
}

/// Takes the lock a serving daemon holds for as long as it lives, so a
/// registry entry written by hand reads as `Alive`: on Windows the entry
/// itself is never locked, its sidecar `<id>.lock` is (registry plan D2); the
/// sidecar is created here.
#[cfg(windows)]
pub fn hold_alive(entry: &std::path::Path) -> std::fs::File {
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(entry.with_extension("lock"))
        .expect("create the sidecar");
    file.try_lock().expect("lock the sidecar");
    file
}

/// What `mount --backend fskit` is refused with: macOS lists the backend and
/// says why it can't run; Linux and Windows don't know the name.
#[cfg(target_os = "macos")]
pub const FSKIT_REFUSAL: &str = "paid Apple Developer Program";
/// What `mount --backend fskit` is refused with (see above).
#[cfg(target_os = "linux")]
pub const FSKIT_REFUSAL: &str = "unknown mount backend 'fskit' (known: fuse)";
/// What `mount --backend fskit` is refused with (see above); the only backend
/// there is Dokany.
#[cfg(windows)]
pub const FSKIT_REFUSAL: &str = "unknown mount backend 'fskit' (known: dokany)";

/// The positioned reads and writes the suites use (`pread`/`pwrite`), under
/// the names of `std::os::unix::fs::FileExt`, which Windows' std has as
/// `seek_read`/`seek_write` (they move the file's cursor, which no test
/// relies on after calling them).
#[cfg(windows)]
pub trait FileExt {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<usize>;
    fn write_at(&self, buf: &[u8], offset: u64) -> std::io::Result<usize>;

    fn read_exact_at(&self, mut buf: &mut [u8], mut offset: u64) -> std::io::Result<()> {
        while !buf.is_empty() {
            match self.read_at(buf, offset) {
                Ok(0) => return Err(std::io::ErrorKind::UnexpectedEof.into()),
                Ok(n) => {
                    buf = &mut buf[n..];
                    offset += n as u64;
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    fn write_all_at(&self, mut buf: &[u8], mut offset: u64) -> std::io::Result<()> {
        while !buf.is_empty() {
            match self.write_at(buf, offset) {
                Ok(0) => return Err(std::io::ErrorKind::WriteZero.into()),
                Ok(n) => {
                    buf = &buf[n..];
                    offset += n as u64;
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

#[cfg(windows)]
impl FileExt for std::fs::File {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
        std::os::windows::fs::FileExt::seek_read(self, buf, offset)
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> std::io::Result<usize> {
        std::os::windows::fs::FileExt::seek_write(self, buf, offset)
    }
}

/// One `fsx` run of the end-to-end suite.
pub struct FsxRun {
    /// What the run is called in the log.
    pub label: String,
    /// The command, not yet run.
    pub command: std::process::Command,
    /// A file in the volume the run leaves behind, whose size is checked
    /// after a remount.
    pub kept: Option<std::path::PathBuf>,
    /// Files in the volume the run leaves and the next must not find.
    pub remove_after: Vec<std::path::PathBuf>,
    /// Whether `-v` logs one line per operation, so the suite can count the
    /// mmap and truncate operations that really ran.
    pub logs_operations: bool,
    /// The line a successful run ends with.
    pub ok_text: &'static str,
}

/// Checks the `fsx` the suite was given: the Rust `fsx` 0.3.2 on macOS and
/// Linux (its `--version`).
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn check_fsx(fsx: &std::path::Path) {
    use std::time::Duration;
    let version = super::run_for(
        std::process::Command::new(fsx).arg("--version"),
        Duration::from_secs(20),
    );
    assert_eq!(
        super::text(&version.stdout).trim(),
        "fsx 0.3.2",
        "unexpected fsx: {version:?}"
    );
}

/// Checks the `fsx` the suite was given: `fsx.exe` of the secfs.test tools
/// (the r6 stand-in) has no `--version`, so only that the file is there.
#[cfg(windows)]
pub fn check_fsx(fsx: &std::path::Path) {
    assert!(fsx.is_file(), "CHONKFS_FSX {} is not a file", fsx.display());
}

/// The `fsx` runs of the suite on the volume at `mp`: one per seed, with
/// mmap read/write, close/reopen, fsync and truncate, artifacts in `work`
/// (macOS and Linux, the Rust `fsx` 0.3.2).
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn fsx_runs(
    fsx: &std::path::Path,
    mp: &std::path::Path,
    work: &std::path::Path,
    config: &std::path::Path,
    seeds: &[u64],
    ops: u64,
) -> Vec<FsxRun> {
    seeds
        .iter()
        .map(|seed| {
            let file = mp.join(format!("fsx-{seed}.dat"));
            let mut command = std::process::Command::new(fsx);
            command
                .args(["-v", "-N", &ops.to_string(), "-S", &seed.to_string(), "-P"])
                .arg(work)
                .arg("-f")
                .arg(config)
                .arg(&file);
            FsxRun {
                label: format!("seed {seed}"),
                command,
                kept: Some(file),
                remove_after: Vec::new(),
                logs_operations: true,
                ok_text: "All operations completed A-OK!",
            }
        })
        .collect()
}

/// The `fsx` runs of the suite on the volume at `mp` (Windows, `fsx.exe`):
/// r6's four seeds of `ops` operations on the files `test` and `xxxxxx` in
/// the volume's root as the working directory, and its `-N 5000` run. The
/// stream run (`-f foo`) is left out: the volume has no alternate streams
/// (r6 DK-ST1). Each run removes its two files afterwards; `fsx.exe` has no
/// config file, no artifacts directory and no operation log.
#[cfg(windows)]
pub fn fsx_runs(
    fsx: &std::path::Path,
    mp: &std::path::Path,
    _work: &std::path::Path,
    _config: &std::path::Path,
    seeds: &[u64],
    ops: u64,
) -> Vec<FsxRun> {
    let run = |label: String, args: Vec<String>| {
        let mut command = std::process::Command::new(fsx);
        command.args(args).args(["test", "xxxxxx"]).current_dir(mp);
        FsxRun {
            label,
            command,
            kept: None,
            remove_after: vec![mp.join("test"), mp.join("xxxxxx")],
            logs_operations: false,
            ok_text: "completed A-OK",
        }
    };
    let mut runs: Vec<FsxRun> = seeds
        .iter()
        .map(|seed| {
            run(
                format!("seed {seed}"),
                vec!["-S".into(), seed.to_string(), "-N".into(), ops.to_string()],
            )
        })
        .collect();
    runs.push(run("-N 5000".into(), vec!["-N".into(), "5000".into()]));
    runs
}

/// `path` without Windows' verbatim prefix (`\\?\C:\...`), which tools such
/// as git don't take: unchanged on macOS and Linux.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn plain_path(path: std::path::PathBuf) -> std::path::PathBuf {
    path
}

/// `path` without Windows' verbatim prefix (`\\?\C:\...`), which tools such
/// as git don't take.
#[cfg(windows)]
pub fn plain_path(path: std::path::PathBuf) -> std::path::PathBuf {
    match path.to_str().and_then(|p| p.strip_prefix(r"\\?\")) {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => rest.into(),
        _ => path,
    }
}
