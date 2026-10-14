//! `chonkfs`: create, check, upgrade, squeeze, mount and eject chonkfs images.

mod backend;
mod check;
mod create;
mod eject;
mod finder;
mod mount;
mod preflight;
mod profile;
mod registry;
mod squeeze;
mod status;
mod ui;
mod upgrade;

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::{Parser, Subcommand, ValueEnum};
use tracing_subscriber::Layer;
use tracing_subscriber::filter::Targets;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

#[derive(Debug, Parser)]
#[command(
    version,
    about = "A folder that takes up half the space and still works like a folder"
)]
struct Cli {
    /// More detail: -v logs what chonkfs does, -vv and -vvv much more.
    #[arg(short, long, global = true, action = clap::ArgAction::Count)]
    verbose: u8,
    /// Print errors only: no progress, no results.
    #[arg(short, long, global = true, conflicts_with = "verbose")]
    quiet: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Create a new, empty image.
    Create {
        /// Path of the new `.chonk` file; must not exist.
        path: PathBuf,
        /// Compression preset.
        #[arg(long, value_enum, default_value_t = Level::Balanced)]
        level: Level,
        /// Compare names case-sensitively (default: case-insensitive, like APFS).
        #[arg(long)]
        case_sensitive: bool,
        /// Reed-Solomon recovery data per pack, in percent (0 disables).
        #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(u8).range(0..=50))]
        recovery: u8,
    },
    /// Verify an image: header copies, every metadata copy, allocator, redb, and
    /// the file system (directory tree, link counts, file data and space).
    Check {
        /// Image to check (opened read-only; never modified).
        path: PathBuf,
        /// Check the root this many commits back instead of the latest.
        #[arg(long, default_value_t = 0)]
        rollback: usize,
    },
    /// Enable the features of this chonkfs version on an existing image (only
    /// `create` and this command ever set feature bits; mounting never does).
    /// After it, chonkfs older than 0.2.0 can no longer open the image. The
    /// image must not be mounted.
    Upgrade {
        /// Image to upgrade.
        path: PathBuf,
        /// Say what would change; write nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Compress, pack and deduplicate the file data of an image, now. The
    /// image must not be mounted. Nothing visible changes: names, sizes,
    /// times, attributes and contents stay as they are.
    Squeeze {
        /// Image to squeeze.
        path: PathBuf,
        /// Compression threads (default: one per core).
        #[arg(long, value_parser = clap::value_parser!(u16).range(1..=256))]
        threads: Option<u16>,
        /// Then shrink the file to its live data at once. Discards the
        /// rollback history: only the newest commit is kept.
        #[arg(long)]
        compact: bool,
    },
    /// Mount an image as a folder. Runs in the background unless
    /// `--foreground` is given.
    ///
    /// Changes are committed about 1 s after activity stops, at least every
    /// 5 s while busy, and on eject. A crash or power loss rolls the volume
    /// back to its last commit: consistent and in order, but later changes are
    /// lost. `fsync` doesn't force a commit (macOS's FSKit backend doesn't
    /// pass it on); use `chonkfs eject`, or mount with `--sync`, when data
    /// must be on disk now.
    ///
    /// Files unchanged for 5 minutes are squeezed (compressed, packed,
    /// deduplicated) in the background once the volume has been idle for
    /// 30 s; each such pass is one commit.
    Mount {
        /// Image to mount.
        image: PathBuf,
        /// Existing directory to mount on (default: /Volumes/<image name>).
        mountpoint: Option<PathBuf>,
        /// Refuse all changes.
        #[arg(long)]
        readonly: bool,
        /// Serve in this process until unmounted (Ctrl-C unmounts), logging to
        /// stderr.
        #[arg(long)]
        foreground: bool,
        /// Log file of a background mount (default:
        /// ~/Library/Logs/chonkfs/<image name>.log).
        #[arg(long, conflicts_with = "foreground")]
        log_file: Option<PathBuf>,
        /// Commit before every change returns: durable when the call returns,
        /// but much slower.
        #[arg(long, conflicts_with = "readonly")]
        sync: bool,
        /// Quiet time after a change before committing, in milliseconds.
        #[arg(long, hide = true)]
        settle_ms: Option<u64>,
        /// Longest time between commits while busy, in milliseconds.
        #[arg(long, hide = true)]
        commit_interval_ms: Option<u64>,
        /// Don't squeeze in the background (`chonkfs squeeze` still works
        /// on the unmounted image).
        #[arg(long)]
        no_squeeze: bool,
        /// Idle time before a background squeeze pass, in milliseconds.
        #[arg(long, hide = true, conflicts_with = "no_squeeze")]
        squeeze_idle_ms: Option<u64>,
        /// Age (since the last change) a file needs before background
        /// squeeze takes it, in milliseconds.
        #[arg(long, hide = true, conflicts_with = "no_squeeze")]
        squeeze_cold_ms: Option<u64>,
        /// Compression threads of background squeeze.
        #[arg(long, hide = true, conflicts_with = "no_squeeze")]
        squeeze_threads: Option<u16>,
        /// Time every request and write a latency table to this file when
        /// the mount ends (for performance work; adds overhead).
        #[arg(long, value_name = "FILE")]
        profile: Option<PathBuf>,
        /// Mount backend (`fuse`; `fskit` once chonkfs has its own FSKit
        /// extension).
        #[arg(long, hide = true, default_value = backend::DEFAULT)]
        backend: String,
        /// Don't ask Finder to list the volume (sidebar, desktop); Go →
        /// Computer still shows it. Without it, chonkfs asks whenever Finder
        /// support is installed (`chonkfs finder status`).
        #[arg(long)]
        no_finder: bool,
        /// Internal: the serving child of a background mount.
        #[arg(long, hide = true, requires = "foreground")]
        detached_child: bool,
    },
    /// Show the mounted chonkfs volumes: where, since when, how big, and
    /// what background squeeze is doing.
    Status {
        /// Mount point or image file of one mount (default: all mounts).
        target: Option<PathBuf>,
    },
    /// Unmount a mounted image and wait until the image is closed. Exit
    /// status 1 means files on it are still open.
    Eject {
        /// Mount point or image file of the mount.
        target: PathBuf,
        /// Unmount even if files are open (their programs lose access).
        #[arg(long)]
        force: bool,
        /// Seconds to wait for the image to be closed after unmounting.
        #[arg(long, default_value_t = 60)]
        timeout: u64,
    },
    /// Finder support: install, remove or check the small file system
    /// bundle that lets Finder list mounted chonkfs volumes (sidebar,
    /// desktop, eject). Installing and removing need `sudo`.
    Finder {
        #[command(subcommand)]
        command: FinderCommand,
    },
}

#[derive(Debug, Subcommand)]
enum FinderCommand {
    /// Install the bundle into /Library/Filesystems (run with sudo).
    /// macOS runs its probe as root for blank 4 KiB disks; the probe reads
    /// no disk data and only checks the mount list.
    Install,
    /// Remove the bundle (run with sudo).
    Uninstall,
    /// Say whether the bundle is installed and current. Exit status 0 if
    /// it is, 1 otherwise.
    Status,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum Level {
    None,
    Balanced,
    Max,
}

impl From<Level> for chonkfs_format::Level {
    fn from(l: Level) -> Self {
        match l {
            Level::None => Self::None,
            Level::Balanced => Self::Balanced,
            Level::Max => Self::Max,
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let verbosity = ui::Verbosity::from_flags(cli.verbose, cli.quiet);
    ui::init(verbosity);
    // A serving process logs mounts, unmounts and background squeeze passes
    // at its normal verbosity; other commands show warnings, plus what `-v`
    // asks for.
    let default_filter = match (&cli.command, verbosity) {
        (
            Command::Mount {
                foreground: true, ..
            },
            ui::Verbosity::Normal,
        ) => "info",
        _ => verbosity.log_filter(),
    };
    // Only the serving process profiles; a background mount's parent passes
    // `--profile` on to its child.
    let profile = match &cli.command {
        Command::Mount {
            profile: Some(_),
            foreground: true,
            ..
        } => Some(profile::Profile::new()),
        _ => None,
    };
    let log = tracing_subscriber::fmt::layer()
        .with_writer(ui::LogWriter)
        .with_filter(
            tracing_subscriber::EnvFilter::try_from_env("CHONKFS_LOG")
                .unwrap_or_else(|_| default_filter.into()),
        );
    let timing = profile.as_ref().map(|p| {
        let crates = [
            "chonkfs_mount_fuse",
            "chonkfs_core",
            "chonkfs_meta",
            "chonkfs_store",
        ];
        p.layer()
            .with_filter(Targets::new().with_targets(crates.map(|c| (c, tracing::Level::TRACE))))
    });
    tracing_subscriber::registry().with(log).with(timing).init();

    let res = match cli.command {
        Command::Create {
            path,
            level,
            case_sensitive,
            recovery,
        } => create::run(
            &path,
            chonkfs_format::Settings {
                level: level.into(),
                case_sensitive,
                recovery_percent: recovery,
                max_size: None,
            },
        )
        .map(|()| 0),
        Command::Check { path, rollback } => check::run(&path, rollback).map(|ok| u8::from(!ok)),
        Command::Upgrade { path, dry_run } => upgrade::run(&path, dry_run),
        Command::Squeeze {
            path,
            threads,
            compact,
        } => squeeze::run(&path, threads.map(usize::from), compact),
        Command::Mount {
            image,
            mountpoint,
            readonly,
            foreground,
            log_file,
            sync,
            settle_ms,
            commit_interval_ms,
            no_squeeze,
            squeeze_idle_ms,
            squeeze_cold_ms,
            squeeze_threads,
            profile: profile_path,
            backend,
            no_finder,
            detached_child,
        } => mount::run(&mount::Args {
            image,
            mountpoint,
            read_only: readonly,
            foreground,
            log_file,
            sync,
            settle_ms,
            commit_interval_ms,
            squeeze: (!no_squeeze).then_some(mount::SqueezeArgs {
                idle_ms: squeeze_idle_ms,
                cold_ms: squeeze_cold_ms,
                threads: squeeze_threads,
            }),
            profile_file: profile_path,
            profile,
            detached_child,
            backend,
            no_finder,
        }),
        Command::Status { target } => status::run(target.as_deref()),
        Command::Eject {
            target,
            force,
            timeout,
        } => eject::run(&target, force, Duration::from_secs(timeout)),
        Command::Finder { command } => match command {
            FinderCommand::Install => finder::install(),
            FinderCommand::Uninstall => finder::uninstall(),
            FinderCommand::Status => finder::status(),
        },
    };
    match res {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            eprintln!("chonkfs: {e:#}");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod test_support {
    use std::sync::{Mutex, MutexGuard, PoisonError};

    /// Held while a unit test spawns a child process, and for the whole of a
    /// test that releases a lock and then checks for it. Tests run in
    /// parallel threads, and a spawned child briefly holds copies of every
    /// descriptor open at that moment, `flock`s included, until it execs: a
    /// lock released in that window still looks held. One guard for the whole
    /// test binary, so every spawning test serialises with every lock test.
    static SPAWN: Mutex<()> = Mutex::new(());

    pub(crate) fn spawn_guard() -> MutexGuard<'static, ()> {
        SPAWN.lock().unwrap_or_else(PoisonError::into_inner)
    }
}
