//! `chonkfs mount`: serve an image through the FUSE backend.
//!
//! Background mounts (the default) never fork (plan D11, I-NOFORK): this
//! process re-executes itself as `chonkfs mount --foreground --detached-child`
//! with stdout piped and stderr going to a log file. The child detaches with
//! `setsid`, opens and mounts the image, and reports exactly one line on
//! stdout: `READY` once the mount is live and registered, or `ERROR: <why>`,
//! and before either any number of `WARN: <what>` lines (a read-only mount of
//! an image that failed the preflight's integrity check). The parent turns
//! that into `mounted …` (exit 0) or the error (exit 2), and prints each
//! warning, since the child's own stderr goes to the log file. When it can't
//! tell how the mount ended (no verdict in time, the child gone without one,
//! or a child that reported an error and kept running) the exit is 3
//! ([`Unconfirmed`]): the mount may exist or still be starting.
//!
//! The serving process exits only after the kernel unmounted the volume
//! (I-EXIT): the backend handles SIGINT/SIGTERM/SIGHUP by unmounting, so this
//! module installs no signal handlers of its own.

use std::fs::{self, OpenOptions as FileOptions};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use chonkfs_core::{BackgroundSqueeze, InheritedXattrs, Volume, VolumeOptions};
use chonkfs_meta::Meta;
use chonkfs_registry::entry::{self as registry, Entry, Liveness, Registration};
use chonkfs_registry::names;
use chonkfs_store::{FileBacking, OpenOptions, Store};
use chonkfs_vfs::{Filesystem, MountBackend, MountOptions, ServingBackend, SystemBackend};
use rustix::process::{Pid, Signal, kill_process};
use tracing::{error, info, warn};

use crate::backend;
use crate::preflight;
use crate::profile::Profile;
use crate::status::StatusWriter;

/// How long a background parent waits for its child's `READY`, on top of
/// the longest its preflight may take.
const READY_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a parent waits for a child to exit after an error or SIGTERM.
const EXIT_TIMEOUT: Duration = Duration::from_secs(10);
/// How often the serving process checks whether its mount has appeared.
const POLL: Duration = Duration::from_millis(20);
/// The child's success line on its stdout.
const READY: &str = "READY";
/// Prefix of the child's failure line.
const ERROR_PREFIX: &str = "ERROR: ";
/// Prefix of a child's warning line: the mount goes ahead, but the user
/// should hear about it. A parent that doesn't know it ignores the line.
const WARN_PREFIX: &str = "WARN: ";

/// A background mount whose outcome the parent can't confirm: the mount may
/// exist, or the serving process may still be starting or stuck. `main` maps
/// it to [`chonkfs_registry::MOUNT_EXIT_UNCONFIRMED`] (exit 3), which a caller
/// must not retry; a refusal or clean failure stays a plain error (exit 2).
/// Displays as its message alone, so stderr reads as it always did.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct Unconfirmed(pub(crate) String);

/// Parsed `chonkfs mount` arguments.
#[derive(Debug, Clone)]
pub(crate) struct Args {
    pub image: PathBuf,
    pub mountpoint: Option<PathBuf>,
    /// Always set when `rollback` is nonzero.
    pub read_only: bool,
    /// Serve the root this many commits back (`--rollback N`), read-only; 0 =
    /// the newest root.
    pub rollback: usize,
    pub foreground: bool,
    pub log_file: Option<PathBuf>,
    pub sync: bool,
    pub settle_ms: Option<u64>,
    pub commit_interval_ms: Option<u64>,
    /// Background squeeze settings; `None` with `--no-squeeze`.
    pub squeeze: Option<SqueezeArgs>,
    /// Where `--profile` writes its report.
    pub profile_file: Option<PathBuf>,
    /// The profile being collected; set only in the serving process.
    pub profile: Option<Profile>,
    pub detached_child: bool,
    /// Name of the mount backend (`backend::by_name`).
    pub backend: String,
}

/// `chonkfs mount`'s background squeeze settings; `None` fields take the
/// defaults of [`BackgroundSqueeze`].
#[derive(Debug, Clone, Copy)]
pub(crate) struct SqueezeArgs {
    pub idle_ms: Option<u64>,
    pub cold_ms: Option<u64>,
    pub threads: Option<u16>,
}

impl SqueezeArgs {
    fn options(self) -> BackgroundSqueeze {
        let d = BackgroundSqueeze::default();
        BackgroundSqueeze {
            idle: self.idle_ms.map_or(d.idle, Duration::from_millis),
            cold_age: self.cold_ms.map_or(d.cold_age, Duration::from_millis),
            threads: self.threads.map_or(d.threads, |t| usize::from(t).max(1)),
            ..d
        }
    }
}

pub(crate) fn run(args: &Args) -> Result<u8> {
    let backend = match backend::by_name(&args.backend) {
        Ok(b) => b,
        Err(e) if args.detached_child => return Err(report_child_error(e)),
        Err(e) => return Err(e),
    };
    let serving = match backend {
        MountBackend::Serving(b) => b,
        MountBackend::System(b) => return mount_by_system(b, args),
    };
    if args.detached_child {
        // Our own session: the terminal's SIGINT/SIGHUP no longer reach us.
        if let Err(e) = rustix::process::setsid() {
            return Err(report_child_error(anyhow!("setsid failed: {e}")));
        }
        serve(serving, args, true).map_err(report_child_error)
    } else if args.foreground {
        serve(serving, args, false)
    } else {
        background(args)
    }
}

/// Mounts through a backend whose file system the system runs: no process of
/// ours serves the volume, so there is nothing to detach or register.
fn mount_by_system(b: &dyn SystemBackend, args: &Args) -> Result<u8> {
    b.check_available()?;
    let target = resolve(args)?;
    b.mount(&target.image, &mount_options(&target, args))?;
    announce(
        &target.image,
        &target.mountpoint,
        &Report::Describe(Vec::new()),
    );
    Ok(0)
}

/// The backend-neutral mount options for `target`.
fn mount_options(target: &Target, args: &Args) -> MountOptions {
    MountOptions {
        mountpoint: target.mountpoint.clone(),
        volume_name: target.stem.clone(),
        read_only: args.read_only,
        attr_timeout: Duration::from_secs(1),
        entry_timeout: Duration::from_secs(1),
    }
}

/// Set once the serving process has written its one status line (`READY`,
/// `ERROR: …` or `mounted …`); nothing is written to stdout after that.
static REPORTED: AtomicBool = AtomicBool::new(false);

/// Tells the parent of a background mount about `warning`, on its own stdout
/// line.
fn report_child_warning(warning: &str) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{}", warn_line(warning));
    let _ = out.flush();
}

/// The protocol line for `warning` (one line, whatever the warning holds).
fn warn_line(warning: &str) -> String {
    format!("{WARN_PREFIX}{}", warning.replace('\n', " "))
}

/// The child's `ERROR:` line, unless it already reported (an error after
/// `READY` goes only to the log).
fn report_child_error(e: anyhow::Error) -> anyhow::Error {
    if !REPORTED.swap(true, Ordering::SeqCst) {
        let line = format!("{e:#}").replace('\n', " ");
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "{ERROR_PREFIX}{line}");
        let _ = out.flush();
    }
    e
}

/// Resolved paths of a mount request.
struct Target {
    image: PathBuf,
    mountpoint: PathBuf,
    /// Image file name without extension: volume name and default names.
    stem: String,
}

fn resolve(args: &Args) -> Result<Target> {
    let image = registry::normalize(&args.image)?;
    let no_name = || anyhow!("can't derive a name from {}", image.display());
    let stem = names::mount_name(&image).ok_or_else(no_name)?;
    let mountpoint = match &args.mountpoint {
        Some(mp) => registry::normalize(mp)?,
        None => names::default_mountpoint(&image).ok_or_else(no_name)?,
    };
    // The registry entry stores both paths as text; one it can't store is
    // refused here, before anything is started or mounted.
    registry::check_storable(&image)?;
    registry::check_storable(&mountpoint)?;
    Ok(Target {
        image,
        mountpoint,
        stem,
    })
}

/// Starts the serving child and waits for its verdict.
fn background(args: &Args) -> Result<u8> {
    let target = resolve(args)?;
    // The child screens the image before it mounts (`serve`): its
    // preflight must be able to time out and report that before this wait
    // gives up on the child, or the refusal would be lost.
    let ready_within = READY_TIMEOUT + preflight::longest_wait(preflight::timeout()?);
    let log = match &args.log_file {
        Some(path) => std::path::absolute(path)?,
        None => registry::logs_dir()?.join(format!("{}.log", target.stem)),
    };
    if let Some(dir) = log.parent() {
        fs::create_dir_all(dir).with_context(|| format!("can't create {}", dir.display()))?;
    }
    let log_file = FileOptions::new()
        .create(true)
        .append(true)
        .open(&log)
        .with_context(|| format!("can't open log file {}", log.display()))?;

    let mut cmd = Command::new(std::env::current_exe().context("can't find own executable")?);
    match crate::ui::ui().verbosity() {
        crate::ui::Verbosity::Quiet => {
            cmd.arg("-q");
        }
        crate::ui::Verbosity::Normal => {}
        crate::ui::Verbosity::Verbose(n) => {
            cmd.arg(format!("-{}", "v".repeat(usize::from(n))));
        }
    }
    cmd.arg("mount")
        .arg(&target.image)
        .arg(&target.mountpoint)
        .args(["--foreground", "--detached-child"])
        .arg(format!("--backend={}", args.backend));
    if args.read_only {
        cmd.arg("--readonly");
    }
    if args.rollback > 0 {
        cmd.arg(format!("--rollback={}", args.rollback));
    }
    if args.sync {
        cmd.arg("--sync");
    }
    if let Some(ms) = args.settle_ms {
        cmd.arg(format!("--settle-ms={ms}"));
    }
    if let Some(path) = &args.profile_file {
        cmd.arg("--profile").arg(std::path::absolute(path)?);
    }
    if let Some(ms) = args.commit_interval_ms {
        cmd.arg(format!("--commit-interval-ms={ms}"));
    }
    match args.squeeze {
        None => {
            cmd.arg("--no-squeeze");
        }
        Some(s) => {
            if let Some(ms) = s.idle_ms {
                cmd.arg(format!("--squeeze-idle-ms={ms}"));
            }
            if let Some(ms) = s.cold_ms {
                cmd.arg(format!("--squeeze-cold-ms={ms}"));
            }
            if let Some(n) = s.threads {
                cmd.arg(format!("--squeeze-threads={n}"));
            }
        }
    }
    crate::step!(
        "mounting {} at {} (serving process logs to {})",
        target.image.display(),
        target.mountpoint.display(),
        log.display()
    );
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(log_file)
        .spawn()
        .context("can't start the mount process")?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("mount process has no stdout"))?;
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            if tx.send(line).is_err() {
                break;
            }
        }
    });

    let deadline = Instant::now() + ready_within;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(Ok(line)) if line == READY => {
                crate::out!(
                    "mounted {} at {}",
                    target.image.display(),
                    target.mountpoint.display()
                );
                for line in description(args, &target.mountpoint, Some(&log)) {
                    crate::out!("{line}");
                }
                // The child keeps serving on its own; dropping `child`
                // neither waits for nor signals it.
                return Ok(0);
            }
            Ok(Ok(line)) => {
                if let Some(msg) = line.strip_prefix(ERROR_PREFIX) {
                    // A child that reported an error but is still running may
                    // yet be mounted or mounting: that is not a clean failure.
                    return Err(if reap(&mut child) {
                        anyhow!("{msg}")
                    } else {
                        Unconfirmed(msg.to_owned()).into()
                    });
                }
                if let Some(msg) = line.strip_prefix(WARN_PREFIX) {
                    crate::ui::ui().warning(format_args!("{msg}"));
                    continue;
                }
                // Anything else (e.g. from the system's mount helper, which
                // inherits stdout) isn't part of the protocol.
            }
            Ok(Err(_)) | Err(RecvTimeoutError::Disconnected) => {
                reap(&mut child);
                return Err(Unconfirmed(format!("mount failed, see {}", log.display())).into());
            }
            Err(RecvTimeoutError::Timeout) => {
                let note = terminate(&mut child);
                return Err(Unconfirmed(format!(
                    "the volume wasn't ready within {} s{note}; see {}",
                    ready_within.as_secs(),
                    log.display()
                ))
                .into());
            }
        }
    }
}

/// Waits (bounded) for a child that reported failure to exit; `false` if it
/// is still running.
fn reap(child: &mut Child) -> bool {
    let exited = wait_exit(child, EXIT_TIMEOUT);
    if !exited {
        warn!(
            pid = child.id(),
            "mount process still running after an error"
        );
    }
    exited
}

/// SIGTERM, never SIGKILL (plan D11 rev1, T1): if the child mounted in the
/// meantime, SIGTERM makes it unmount first. A child that outlives the wait is
/// left alone. Returns a note for the error message.
fn terminate(child: &mut Child) -> String {
    let pid = i32::try_from(child.id()).ok().and_then(Pid::from_raw);
    if let Some(pid) = pid {
        let _ = kill_process(pid, Signal::TERM);
    }
    if wait_exit(child, EXIT_TIMEOUT) {
        String::new()
    } else {
        format!(
            " (the mount process, pid {}, is still running and was left alone)",
            child.id()
        )
    }
}

fn wait_exit(child: &mut Child, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return true,
            Ok(None) if Instant::now() < deadline => thread::sleep(POLL),
            _ => return false,
        }
    }
}

/// Where the serving process is in its life; guards the `READY` line against
/// racing the end of the mount.
enum Phase {
    /// Mounting; not reported yet.
    Mounting,
    /// Reported live; the registry entry exists and is locked.
    Ready(Registration),
    /// `mount()` returned.
    Done,
}

/// Opens the image and serves it in this process until it's unmounted.
/// `detached`: report on stdout with `READY` (D11's child) instead of
/// `mounted …`.
fn serve(backend: &'static dyn ServingBackend, args: &Args, detached: bool) -> Result<u8> {
    backend.check_available()?;
    let target = resolve(args)?;
    refuse_registered(&target.mountpoint)?;

    let parent_dev = check_mountpoint(&target.mountpoint)?;
    let inherited = inherited_xattrs(&target.image)?;
    // An older root is screened as itself: the newest root passing says
    // nothing about it. Either way a failed integrity check still allows a
    // read-only mount, with the warning (R1-D4).
    let screened = if args.rollback > 0 {
        preflight::screen_root(&target.image, args.rollback, false)?
    } else {
        preflight::screen(&target.image, !args.read_only)?
    };
    if let Some(warning) = screened
        && detached
    {
        report_child_warning(&warning);
    }
    let (volume, uuid) = open_volume(&target.image, args)?;
    let volume = Arc::new(volume);
    let entry = Entry::new(
        target.image.clone(),
        target.mountpoint.clone(),
        uuid,
        args.read_only,
        args.rollback,
    );
    let status = StatusWriter::start(volume.clone(), &entry);
    let phase = Arc::new(Mutex::new(Phase::Mounting));
    // A background mount's parent describes the mount; in the foreground the
    // serving process does.
    let report = if detached {
        Report::Ready
    } else {
        Report::Describe(description(args, &target.mountpoint, None))
    };
    let watcher = {
        let phase = phase.clone();
        let mountpoint = target.mountpoint.clone();
        let image = target.image.clone();
        thread::spawn(move || {
            announce_when_mounted(
                backend,
                &mountpoint,
                parent_dev,
                &image,
                entry,
                &phase,
                &report,
            )
        })
    };

    let opts = mount_options(&target, args);
    info!(image = %target.image.display(), mountpoint = %target.mountpoint.display(), backend = backend.name(), "mounting");
    // Mount-wide policy wraps the volume here, so backends carry none.
    let fs: Arc<dyn Filesystem> = Arc::new(InheritedXattrs::new(
        volume.clone(),
        inherited,
        args.read_only,
    ));
    let served = backend.serve(fs, &opts);
    let ended = std::mem::replace(
        &mut *phase.lock().unwrap_or_else(PoisonError::into_inner),
        Phase::Done,
    );
    let _ = watcher.join();
    // It holds a reference to the volume: stop it before closing.
    if let Some(status) = status {
        status.stop();
    }

    // The mount is gone (or never was); close even if serving failed, so the
    // image is marked clean whenever its last commit succeeds.
    let closed = match Arc::try_unwrap(volume) {
        Ok(volume) => volume.close().context("closing the image failed"),
        Err(_) => Err(anyhow!("the volume is still in use after unmounting")),
    };
    match &closed {
        Ok(()) => info!(image = %target.image.display(), "closed cleanly"),
        Err(e) => error!(
            image = %target.image.display(),
            "{e:#}; the image is consistent as of its last commit"
        ),
    }
    // Removing the entry tells `eject` the image closed cleanly, so it's
    // removed only then; otherwise it stays (unlocked once this process
    // exits) and `eject` reports the close as unconfirmed.
    let was_ready = match ended {
        Phase::Ready(registration) => {
            if closed.is_ok() {
                if let Err(e) = registration.remove() {
                    warn!("{e:#}");
                }
            } else {
                warn!(
                    entry = ?registration.entry().id,
                    "leaving the mount's registry entry: the image wasn't closed cleanly"
                );
            }
            true
        }
        Phase::Mounting | Phase::Done => false,
    };

    write_profile(args);

    match served {
        Err(e) if was_ready => {
            error!("{e}");
            Err(e.into())
        }
        Err(e) => Err(e.into()),
        Ok(()) if !was_ready => Err(anyhow!("the volume was unmounted before it was ready")),
        Ok(()) => closed.map(|()| 0),
    }
}

/// Writes the `--profile` report, if one was asked for. A failure is logged:
/// it must not turn a clean unmount into an error.
fn write_profile(args: &Args) {
    if let (Some(path), Some(profile)) = (&args.profile_file, &args.profile) {
        match fs::write(path, profile.report()) {
            Ok(()) => info!(file = %path.display(), "wrote the profile"),
            Err(e) => warn!(file = %path.display(), "can't write the profile: {e}"),
        }
    }
}

/// The extended attribute macOS puts on downloaded files; Gatekeeper checks
/// only items that carry it.
const QUARANTINE: &str = "com.apple.quarantine";

/// Largest quarantine value read from an image (real ones are well under
/// 1 KiB).
const MAX_QUARANTINE_LEN: usize = 64 * 1024;

/// "No such attribute": `ENOATTR` on the BSDs, `ENODATA` on Linux.
#[cfg(target_vendor = "apple")]
pub(crate) const NO_ATTRIBUTE: rustix::io::Errno = rustix::io::Errno::NOATTR;
/// "No such attribute": `ENOATTR` on the BSDs, `ENODATA` on Linux.
#[cfg(not(target_vendor = "apple"))]
pub(crate) const NO_ATTRIBUTE: rustix::io::Errno = rustix::io::Errno::NODATA;

/// The extended attributes every item of `image` reports wherever its
/// volume is served or written to (mount, import): its quarantine, if any.
pub(crate) fn inherited_xattrs(image: &Path) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    Ok(quarantine_of(image)?
        .map(|value| {
            info!(
                image = %image.display(),
                "the image is quarantined; its contents report the same quarantine"
            );
            vec![(QUARANTINE.as_bytes().to_vec(), value)]
        })
        .unwrap_or_default())
}

/// The image file's own `com.apple.quarantine` value, if it has one.
///
/// A downloaded image is quarantined, but the attacker controls every
/// attribute inside it; without this, its contents would come out
/// unquarantined and skip Gatekeeper (security review S2). The volume reports
/// this value on every item in place of any quarantine stored in the image
/// (S4; probed: FSKit passes it to Gatekeeper, DECISIONS.md → S2). Fails closed: if the image's
/// attributes can't be read, nothing is mounted.
fn quarantine_of(image: &Path) -> Result<Option<Vec<u8>>> {
    let mut value = Vec::with_capacity(MAX_QUARANTINE_LEN);
    match rustix::fs::getxattr(
        image,
        QUARANTINE,
        rustix::buffer::spare_capacity(&mut value),
    ) {
        Ok(_) => Ok(Some(value)),
        // No attribute, or a file system without attributes: not quarantined.
        Err(e) if e == NO_ATTRIBUTE || e == rustix::io::Errno::NOTSUP => Ok(None),
        Err(e) => Err(anyhow!(
            "can't check whether {} is quarantined: {e}",
            image.display()
        )),
    }
}

/// Opens image → store → metadata → volume, before anything is mounted.
/// Returns the volume and the image uuid (hex).
///
/// The caller has already had the preflight child screen the image
/// ([`preflight::screen`], rehearsing the writes of a writable mount), so
/// metadata that would crash redb is refused before this process, which is
/// about to serve it, opens it.
///
/// A writable store marks the image open as soon as it opens, so a writable
/// mount then reads the image through [`preflight::probe`]: an image that
/// can't be mounted is refused without a byte written. A failure after the
/// writable open (what only writing can hit) closes the store again, so the
/// refusal doesn't leave the image looking crashed.
fn open_volume(image: &Path, args: &Args) -> Result<(Volume, String)> {
    let writable = !args.read_only;
    if writable {
        preflight::probe(image)?;
    }
    let backing = FileBacking::open(image, writable)
        .with_context(|| format!("can't open {}", image.display()))?;
    let (store, _) = Store::open(
        backing,
        OpenOptions {
            writable,
            rollback: args.rollback,
        },
    )
    .with_context(|| format!("can't open {}", image.display()))?;
    let store = Arc::new(store);
    let opened = (|| {
        let uuid = hex(&store.header()?.image_uuid);
        let meta = Meta::open(store.clone())?;
        let defaults = VolumeOptions::default();
        let volume = Volume::open(
            meta,
            VolumeOptions {
                settle: args
                    .settle_ms
                    .map_or(defaults.settle, Duration::from_millis),
                sync: args.sync,
                commit_interval: args
                    .commit_interval_ms
                    .map_or(defaults.commit_interval, Duration::from_millis),
                background_squeeze: args.squeeze.map(SqueezeArgs::options),
                ..defaults
            },
        )?;
        anyhow::Ok((volume, uuid))
    })();
    if opened.is_err() {
        // Nothing else holds the store now (meta and volume were dropped).
        if let Some(store) = Arc::into_inner(store) {
            let _ = store.close();
        }
    }
    opened
}

/// Refuses a mount point that already has a registered mount, live or not,
/// without touching the path (plan D22).
fn refuse_registered(mountpoint: &Path) -> Result<()> {
    for (entry, liveness) in registry::list()? {
        if entry.mountpoint != mountpoint {
            continue;
        }
        match liveness {
            Liveness::Alive => bail!(
                "{} already has a chonkfs mount ({}); eject it first",
                mountpoint.display(),
                entry.image.display()
            ),
            Liveness::Gone => bail!(
                "a previous chonkfs mount at {} ended abnormally and may be stuck; \
                 run `chonkfs eject {}` or pick another mount point",
                mountpoint.display(),
                mountpoint.display()
            ),
        }
    }
    Ok(())
}

/// Checks the mount point before mounting and returns its parent's device,
/// against which [`announce_when_mounted`] detects the mount.
///
/// Any existing directory works; a missing one only directly under
/// `/Volumes`, where macFUSE creates it (plan D14 rev1).
fn check_mountpoint(mountpoint: &Path) -> Result<u64> {
    let parent = mountpoint
        .parent()
        .ok_or_else(|| anyhow!("can't mount on {}", mountpoint.display()))?;
    let parent_dev = fs::metadata(parent)
        .with_context(|| format!("can't use {}", parent.display()))?
        .dev();
    match fs::metadata(mountpoint) {
        Ok(m) if !m.is_dir() => bail!("{} is not a directory", mountpoint.display()),
        Ok(m) if m.dev() != parent_dev => {
            bail!("{} is already a mount point", mountpoint.display())
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && parent == Path::new("/Volumes") => {}
        Err(e) => return Err(e).with_context(|| format!("can't use {}", mountpoint.display())),
    }
    Ok(parent_dev)
}

/// Waits until the mount point is on its own device (the kernel finished
/// mounting, which happens only after FUSE `init` was answered), then
/// registers the mount and reports it. Stops once `mount()` has returned.
fn announce_when_mounted(
    backend: &dyn ServingBackend,
    mountpoint: &Path,
    parent_dev: u64,
    image: &Path,
    entry: Entry,
    phase: &Mutex<Phase>,
    report: &Report,
) {
    loop {
        let mounted = fs::metadata(mountpoint).is_ok_and(|m| m.dev() != parent_dev);
        let mut phase = phase.lock().unwrap_or_else(PoisonError::into_inner);
        if !matches!(*phase, Phase::Mounting) {
            return;
        }
        if mounted {
            let registration = match entry.register().map_err(anyhow::Error::from) {
                Ok(registration) => registration,
                Err(e) => {
                    // Without an entry `eject` can't find this mount: unmount
                    // again instead of serving it.
                    error!("{e:#}; unmounting");
                    if matches!(report, Report::Ready) {
                        let _ = report_child_error(e);
                    }
                    drop(phase);
                    unmount_self(backend);
                    return;
                }
            };
            announce(image, mountpoint, report);
            *phase = Phase::Ready(registration);
            return;
        }
        drop(phase);
        thread::sleep(POLL);
    }
}

/// What a new mount does besides serving, for the user who mounted it: one
/// line each.
fn description(args: &Args, mountpoint: &Path, log: Option<&Path>) -> Vec<String> {
    let mut lines = Vec::new();
    let commits = if args.sync {
        "before every change returns (--sync)".to_owned()
    } else {
        "about 1 s after activity stops, at least every 5 s while busy, and on eject".to_owned()
    };
    if args.rollback > 0 {
        lines.push(format!(
            "rollback  read-only view of the root {} commit{} back; the image is not changed",
            args.rollback,
            if args.rollback == 1 { "" } else { "s" }
        ));
    } else {
        lines.push(format!("commits   {commits}"));
    }
    let squeeze = if args.read_only {
        "off (read-only)".to_owned()
    } else {
        match args.squeeze {
            None => "off (--no-squeeze)".to_owned(),
            Some(s) => {
                let o = s.options();
                format!(
                    "on: {} once the volume has been idle for {}",
                    crate::status::files_after(o.cold_age),
                    crate::ui::duration(o.idle)
                )
            }
        }
    };
    lines.push(format!("squeeze   {squeeze}"));
    if let Some(log) = log {
        lines.push(format!("log       {}", log.display()));
    }
    lines.push(format!(
        "see       chonkfs status {m}; eject with: chonkfs eject {m}",
        m = mountpoint.display()
    ));
    lines
}

/// How the serving process reports that the volume is mounted.
enum Report {
    /// `READY` on stdout, for the parent of a background mount (D11).
    Ready,
    /// "mounted … at …" and these description lines, for the user.
    Describe(Vec<String>),
}

fn announce(image: &Path, mountpoint: &Path, report: &Report) {
    info!(image = %image.display(), mountpoint = %mountpoint.display(), "mounted");
    if REPORTED.swap(true, Ordering::SeqCst) {
        return;
    }
    match report {
        Report::Ready => {
            let mut out = std::io::stdout().lock();
            let _ = writeln!(out, "{READY}");
            let _ = out.flush();
        }
        Report::Describe(lines) => {
            // Unconditional, like READY: tests and scripts wait for it.
            let mut out = std::io::stdout().lock();
            let _ = writeln!(
                out,
                "mounted {} at {}",
                image.display(),
                mountpoint.display()
            );
            let _ = out.flush();
            drop(out);
            for line in lines {
                crate::out!("{line}");
            }
        }
    }
}

/// Asks the backend to unmount what this process serves. If it can't, the
/// process keeps serving: stopping it another way would leave the mount
/// wedged (plan D21 T1).
fn unmount_self(backend: &dyn ServingBackend) {
    if !backend.request_unmount() {
        error!(
            backend = backend.name(),
            "can't unmount: the backend refused the request"
        );
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chonkfs_registry::CLI_MOUNT_LONGEST;

    #[test]
    fn a_warning_is_one_prefixed_line_the_parent_can_read_back() {
        let line = warn_line("metadata damaged;\nmounting read-only anyway");
        assert!(!line.contains('\n'), "{line:?}");
        assert_eq!(
            line.strip_prefix(WARN_PREFIX),
            Some("metadata damaged; mounting read-only anyway")
        );
        assert!(!line.starts_with(ERROR_PREFIX) && line != READY);
    }

    #[test]
    fn the_longest_mount_fits_the_bound_the_apps_wait_for() {
        let longest =
            READY_TIMEOUT + preflight::longest_wait(preflight::DEFAULT_TIMEOUT) + EXIT_TIMEOUT;
        assert!(
            longest <= CLI_MOUNT_LONGEST,
            "a background mount can take {longest:?}, more than CLI_MOUNT_LONGEST {CLI_MOUNT_LONGEST:?}"
        );
    }

    #[test]
    fn an_unconfirmed_mount_reads_as_its_message_alone() {
        let e = anyhow::Error::from(Unconfirmed("mount failed, see x.log".into()));
        assert_eq!(format!("{e:#}"), "mount failed, see x.log");
    }
}
