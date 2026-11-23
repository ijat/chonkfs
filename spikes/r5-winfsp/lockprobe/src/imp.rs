//! Windows implementation of the lock-placement probe; see `main.rs`.

use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::time::{Duration, Instant};
use std::{env, mem, thread};

use windows_sys::Win32::Foundation::{ERROR_LOCK_VIOLATION, HANDLE};
use windows_sys::Win32::Storage::FileSystem::{
    LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx, UnlockFileEx,
};
use windows_sys::Win32::System::IO::OVERLAPPED;

/// What the holder writes into the entry file and probes compare against.
const PAYLOAD: &str = "chonkfs-entry-probe\npid=4242\nimage=C:\\x.chonk\nmountpoint=M:\n";
/// Option B's lock byte: past the end of any entry file.
const B_OFFSET: u64 = 1 << 62;
const WHOLE: u64 = u64::MAX;
const TRIALS: usize = 20;
const GONE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, PartialEq)]
enum Opt {
    A,
    B,
    C,
}

impl Opt {
    fn parse(s: &str) -> Option<Self> {
        match s {
            "A" => Some(Self::A),
            "B" => Some(Self::B),
            "C" => Some(Self::C),
            _ => None,
        }
    }
    fn name(self) -> &'static str {
        match self {
            Self::A => "A",
            Self::B => "B",
            Self::C => "C",
        }
    }
    /// The byte range this option locks.
    fn range(self) -> (u64, u64) {
        match self {
            Self::B => (B_OFFSET, 1),
            Self::A | Self::C => (0, WHOLE),
        }
    }
    /// The file the lock lives on.
    fn lock_path(self, entry: &Path) -> PathBuf {
        match self {
            Self::C => sidecar(entry),
            Self::A | Self::B => entry.to_path_buf(),
        }
    }
}

fn sidecar(entry: &Path) -> PathBuf {
    let mut s = entry.as_os_str().to_owned();
    s.push(".lock");
    PathBuf::from(s)
}

#[derive(Debug, PartialEq)]
enum Lock {
    Acquired,
    Blocked,
    Error(i32),
}

fn try_lock(file: &File, exclusive: bool, (offset, len): (u64, u64)) -> Lock {
    // SAFETY: OVERLAPPED is plain data; all-zero is a valid initial value.
    let mut ov: OVERLAPPED = unsafe { mem::zeroed() };
    ov.Anonymous.Anonymous.Offset = offset as u32;
    ov.Anonymous.Anonymous.OffsetHigh = (offset >> 32) as u32;
    let mut flags = LOCKFILE_FAIL_IMMEDIATELY;
    if exclusive {
        flags |= LOCKFILE_EXCLUSIVE_LOCK;
    }
    // SAFETY: the handle is open for the duration of the call; `ov` outlives it.
    let ok = unsafe {
        LockFileEx(
            file.as_raw_handle() as HANDLE,
            flags,
            0,
            len as u32,
            (len >> 32) as u32,
            &mut ov,
        )
    };
    if ok != 0 {
        return Lock::Acquired;
    }
    let code = std::io::Error::last_os_error().raw_os_error().unwrap_or(-1);
    if code == ERROR_LOCK_VIOLATION as i32 {
        Lock::Blocked
    } else {
        Lock::Error(code)
    }
}

fn unlock(file: &File, (offset, len): (u64, u64)) {
    // SAFETY: as in `try_lock`.
    let mut ov: OVERLAPPED = unsafe { mem::zeroed() };
    ov.Anonymous.Anonymous.Offset = offset as u32;
    ov.Anonymous.Anonymous.OffsetHigh = (offset >> 32) as u32;
    // SAFETY: as in `try_lock`.
    unsafe {
        UnlockFileEx(
            file.as_raw_handle() as HANDLE,
            0,
            len as u32,
            (len >> 32) as u32,
            &mut ov,
        );
    }
}

fn code(e: &std::io::Error) -> i32 {
    e.raw_os_error().unwrap_or(-1)
}

// ---------------------------------------------------------------- holder

/// Returns the open files that keep the lock alive.
fn take_lock(entry: &Path, opt: Opt, direct: bool) -> Result<Vec<File>, String> {
    let tmp = {
        let mut s = entry.as_os_str().to_owned();
        s.push(".tmp");
        PathBuf::from(s)
    };
    let write_entry = |to: &Path| -> std::io::Result<File> {
        let mut f = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(to)?;
        f.write_all(PAYLOAD.as_bytes())?;
        f.sync_all()?;
        Ok(f)
    };
    let err = |stage: &str, e: std::io::Error| format!("{stage} os error {}: {e}", code(&e));
    match opt {
        Opt::A | Opt::B => {
            // Written, locked, then (unless direct) renamed into its listed
            // name while locked: the registry's own order (entry.rs register_in).
            let at = if direct { entry } else { &tmp };
            let f = write_entry(at).map_err(|e| err("write", e))?;
            match try_lock(&f, true, opt.range()) {
                Lock::Acquired => {}
                other => return Err(format!("lock {other:?}")),
            }
            if !direct {
                fs::rename(&tmp, entry).map_err(|e| err("rename", e))?;
            }
            Ok(vec![f])
        }
        Opt::C => {
            let side = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(sidecar(entry))
                .map_err(|e| err("sidecar", e))?;
            match try_lock(&side, true, opt.range()) {
                Lock::Acquired => {}
                other => return Err(format!("lock {other:?}")),
            }
            if direct {
                let f = write_entry(entry).map_err(|e| err("write", e))?;
                Ok(vec![side, f])
            } else {
                let f = write_entry(&tmp).map_err(|e| err("write", e))?;
                fs::rename(&tmp, entry).map_err(|e| err("rename", e))?;
                Ok(vec![side, f])
            }
        }
    }
}

fn hold(args: &[String]) -> ExitCode {
    let (Some(entry), Some(opt)) = (args.first(), args.get(1).and_then(|s| Opt::parse(s))) else {
        return usage();
    };
    let direct = args.iter().any(|a| a == "--direct");
    let hold_ms: u64 = args
        .windows(2)
        .find(|w| w[0] == "--hold-ms")
        .and_then(|w| w[1].parse().ok())
        .unwrap_or(0);
    match take_lock(Path::new(entry), opt, direct) {
        Ok(files) => {
            println!("READY {}", std::process::id());
            let _ = std::io::stdout().flush();
            if hold_ms == 0 {
                loop {
                    thread::sleep(Duration::from_secs(3600));
                }
            }
            thread::sleep(Duration::from_millis(hold_ms));
            drop(files);
            ExitCode::SUCCESS
        }
        Err(msg) => {
            println!("HOLD-ERR {msg}");
            ExitCode::from(1)
        }
    }
}

// ---------------------------------------------------------------- probe

#[derive(Debug)]
struct Seen {
    /// `Alive`: lock blocked and the entry read back equal. `AliveUnreadable`:
    /// lock blocked, the entry could not be read. `Gone`: lock acquired, or the
    /// file the lock lives on is missing. `Error`: anything else.
    verdict: &'static str,
    read: String,
    lock: String,
}

impl Seen {
    fn line(&self) -> String {
        format!(
            "verdict={} read={} lock={}",
            self.verdict, self.read, self.lock
        )
    }
}

fn probe_once(entry: &Path, opt: Opt) -> Seen {
    // The reader: open the entry, read it (what `list_in` does first).
    let mut entry_missing = false;
    let read = match File::open(entry) {
        Ok(mut f) => {
            let mut text = String::new();
            match f.read_to_string(&mut text) {
                Ok(_) if text == PAYLOAD => "ok".to_owned(),
                Ok(_) => "mismatch".to_owned(),
                Err(e) => format!("err{}", code(&e)),
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            entry_missing = true;
            "missing".to_owned()
        }
        Err(e) => format!("open-err{}", code(&e)),
    };
    // The liveness probe: a shared, fail-immediately lock on the same range.
    let lock_file = if opt == Opt::C {
        File::open(opt.lock_path(entry))
    } else if entry_missing {
        return Seen {
            verdict: "Gone",
            read,
            lock: "entry-missing".to_owned(),
        };
    } else {
        File::open(entry)
    };
    let lock_file = match lock_file {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Seen {
                verdict: "Gone",
                read,
                lock: "lock-file-missing".to_owned(),
            };
        }
        Err(e) => {
            return Seen {
                verdict: "Error",
                read,
                lock: format!("open-err{}", code(&e)),
            };
        }
    };
    match try_lock(&lock_file, false, opt.range()) {
        Lock::Acquired => {
            unlock(&lock_file, opt.range());
            Seen {
                verdict: "Gone",
                read,
                lock: "acquired".to_owned(),
            }
        }
        Lock::Blocked => Seen {
            verdict: if read == "ok" {
                "Alive"
            } else {
                "AliveUnreadable"
            },
            read,
            lock: "blocked".to_owned(),
        },
        Lock::Error(c) => Seen {
            verdict: "Error",
            read,
            lock: format!("err{c}"),
        },
    }
}

fn probe(args: &[String]) -> ExitCode {
    let (Some(entry), Some(opt)) = (args.first(), args.get(1).and_then(|s| Opt::parse(s))) else {
        return usage();
    };
    println!("{}", probe_once(Path::new(entry), opt).line());
    ExitCode::SUCCESS
}

// ---------------------------------------------------------------- driver

fn spawn_holder(entry: &Path, opt: Opt, extra: &[&str]) -> Result<(Child, String), String> {
    let exe = env::current_exe().map_err(|e| e.to_string())?;
    let mut child = Command::new(exe)
        .arg("hold")
        .arg(entry)
        .arg(opt.name())
        .args(extra)
        .stdout(Stdio::piped())
        .stdin(Stdio::null())
        .spawn()
        .map_err(|e| format!("spawn: {e}"))?;
    let mut line = String::new();
    BufReader::new(child.stdout.take().ok_or("no stdout")?)
        .read_line(&mut line)
        .map_err(|e| e.to_string())?;
    let line = line.trim().to_owned();
    if line.starts_with("READY") {
        Ok((child, line))
    } else {
        let _ = child.wait();
        Err(line)
    }
}

/// A probe in a separate process, as a CLI would be.
fn probe_process(entry: &Path, opt: Opt) -> String {
    let Ok(exe) = env::current_exe() else {
        return "probe: no exe".to_owned();
    };
    match Command::new(exe)
        .arg("probe")
        .arg(entry)
        .arg(opt.name())
        .output()
    {
        Ok(out) => String::from_utf8_lossy(&out.stdout).trim().to_owned(),
        Err(e) => format!("probe spawn: {e}"),
    }
}

fn remove(path: &Path) -> String {
    match fs::remove_file(path) {
        Ok(()) => format!("remove ok, exists_after={}", path.exists()),
        Err(e) => format!("remove err{}: {e}", code(&e)),
    }
}

fn kill(child: &mut Child) {
    // Child::kill is TerminateProcess on Windows.
    let _ = child.kill();
    let _ = child.wait();
}

fn run(args: &[String]) -> ExitCode {
    let (Some(dir), Some(opt)) = (args.first(), args.get(1).and_then(|s| Opt::parse(s))) else {
        return usage();
    };
    let dir = PathBuf::from(dir);
    if fs::create_dir_all(&dir).is_err() {
        eprintln!("can't create {}", dir.display());
        return ExitCode::from(1);
    }
    let n = opt.name();
    let entry = |tag: &str| dir.join(format!("lp-{n}-{tag}.entry"));
    let mut made: Vec<PathBuf> = Vec::new();
    let mut track = |p: PathBuf| {
        made.push(sidecar(&p));
        made.push(p);
    };

    // Case 1: holder alive, a probe in another process.
    let e1 = entry("c1");
    track(e1.clone());
    match spawn_holder(&e1, opt, &["--direct"]) {
        Ok((mut h, ready)) => {
            println!("L-{n} case1 holder alive: {ready}");
            println!("L-{n} case1 probe(process): {}", probe_process(&e1, opt));
            println!(
                "L-{n} case1 probe(process, 2nd): {}",
                probe_process(&e1, opt)
            );
            kill(&mut h);
        }
        Err(e) => println!("L-{n} case1 holder failed: {e}"),
    }

    // Case 2: the holder exits normally.
    let e2 = entry("c2");
    track(e2.clone());
    match spawn_holder(&e2, opt, &["--direct", "--hold-ms", "300"]) {
        Ok((mut h, ready)) => {
            let status = h.wait();
            println!("L-{n} case2 holder {ready}, exit: {status:?}");
            println!("L-{n} case2 probe(process): {}", probe_process(&e2, opt));
        }
        Err(e) => println!("L-{n} case2 holder failed: {e}"),
    }

    // Case 3: holder killed with TerminateProcess, probe polled until Gone.
    let mut micros: Vec<u128> = Vec::new();
    let mut timeouts = 0;
    let mut not_alive_before = 0;
    for i in 0..TRIALS {
        let e3 = entry(&format!("c3-{i}"));
        track(e3.clone());
        let Ok((mut h, _)) = spawn_holder(&e3, opt, &["--direct"]) else {
            println!("L-{n} case3 trial {i}: holder failed");
            continue;
        };
        if !probe_once(&e3, opt).verdict.starts_with("Alive") {
            not_alive_before += 1;
        }
        let t0 = Instant::now();
        let _ = h.kill();
        let mut gone = None;
        while t0.elapsed() < GONE_TIMEOUT {
            if probe_once(&e3, opt).verdict == "Gone" {
                gone = Some(t0.elapsed());
                break;
            }
        }
        let _ = h.wait();
        match gone {
            Some(d) => {
                println!(
                    "L-{n} case3 trial {i}: Gone after {:.3} ms",
                    d.as_secs_f64() * 1e3
                );
                micros.push(d.as_micros());
            }
            None => {
                timeouts += 1;
                println!("L-{n} case3 trial {i}: still not Gone after {GONE_TIMEOUT:?}");
            }
        }
    }
    micros.sort_unstable();
    if let (Some(min), Some(max)) = (micros.first(), micros.last()) {
        let med = micros[micros.len() / 2];
        println!(
            "L-{n} case3 summary: trials={} gone={} timeouts={timeouts} not-alive-before-kill={not_alive_before} min={:.3} ms median={:.3} ms max={:.3} ms",
            TRIALS,
            micros.len(),
            *min as f64 / 1e3,
            med as f64 / 1e3,
            *max as f64 / 1e3
        );
    } else {
        println!("L-{n} case3 summary: no trial reached Gone (timeouts={timeouts})");
    }

    // Case 4: temp file written, locked, renamed into place while locked.
    let e4 = entry("c4");
    track(e4.clone());
    match spawn_holder(&e4, opt, &[]) {
        Ok((mut h, ready)) => {
            println!("L-{n} case4 holder (temp, lock, rename): {ready}");
            println!("L-{n} case4 probe(process): {}", probe_process(&e4, opt));
            kill(&mut h);
        }
        Err(e) => println!("L-{n} case4 holder failed: {e}"),
    }

    // Case 5a: a stale-entry cleaner deletes the entry while the holder lives.
    let e5 = entry("c5a");
    track(e5.clone());
    match spawn_holder(&e5, opt, &["--direct"]) {
        Ok((mut h, _)) => {
            println!("L-{n} case5a (holder alive) entry: {}", remove(&e5));
            if opt == Opt::C {
                println!(
                    "L-{n} case5a (holder alive) sidecar: {}",
                    remove(&sidecar(&e5))
                );
            }
            println!("L-{n} case5a probe after: {}", probe_once(&e5, opt).line());
            kill(&mut h);
        }
        Err(e) => println!("L-{n} case5a holder failed: {e}"),
    }

    // Case 5b: the same after the holder was killed.
    let e6 = entry("c5b");
    track(e6.clone());
    match spawn_holder(&e6, opt, &["--direct"]) {
        Ok((mut h, _)) => {
            kill(&mut h);
            println!("L-{n} case5b (holder dead) entry: {}", remove(&e6));
            if opt == Opt::C {
                println!(
                    "L-{n} case5b (holder dead) sidecar: {}",
                    remove(&sidecar(&e6))
                );
            }
        }
        Err(e) => println!("L-{n} case5b holder failed: {e}"),
    }

    // Only the files this run named are removed.
    for p in made {
        let _ = fs::remove_file(p);
    }
    ExitCode::SUCCESS
}

fn usage() -> ExitCode {
    eprintln!(
        "usage: lockprobe hold <entry> <A|B|C> [--direct] [--hold-ms N]\n       lockprobe probe <entry> <A|B|C>\n       lockprobe run <dir> <A|B|C>"
    );
    ExitCode::from(2)
}

pub fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("hold") => hold(&args[1..]),
        Some("probe") => probe(&args[1..]),
        Some("run") => run(&args[1..]),
        _ => usage(),
    }
}
