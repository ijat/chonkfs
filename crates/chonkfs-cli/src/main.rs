//! `chonkfs`: create, check, scrub, roll back, upgrade, import into, squeeze,
//! encrypt, decrypt, mount and eject chonkfs images.

mod backend;
mod check;
mod convert;
mod create;
mod eject;
mod import;
mod info;
mod key;
mod mount;
mod platform;
mod preflight;
mod profile;
mod rollback;
mod saved;
mod scrub;
mod squeeze;
mod status;
mod ui;
mod unlock;
mod upgrade;

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::{Parser, Subcommand, ValueEnum};
use tracing_subscriber::Layer;
use tracing_subscriber::filter::Targets;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use unlock::UnlockArgs;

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
        /// Encrypt the volume: it then opens only with a key file or its
        /// recovery code.
        #[arg(long, requires = "new_key_file")]
        encrypt: bool,
        /// Make the volume's key file here (the path must not exist). Keep it
        /// apart from the image: without it and the recovery code the data is
        /// lost.
        #[arg(long, value_name = "PATH", requires = "encrypt")]
        new_key_file: Option<PathBuf>,
        /// Make no recovery code: the key file is then the only way in.
        #[arg(long, requires = "encrypt")]
        no_recovery_code: bool,
        /// Also keep a key for this volume on this computer (macOS Keychain,
        /// Windows Credential Manager); it asks before using it
        #[arg(long, requires = "encrypt")]
        save_key: bool,
    },
    /// Verify an image: header copies, every metadata copy, allocator, redb, and
    /// the file system (directory tree, link counts, file data and space).
    Check {
        /// Image to check (opened read-only; never modified).
        path: PathBuf,
        /// Check the root this many commits back instead of the latest.
        #[arg(long, default_value_t = 0)]
        rollback: usize,
        #[command(flatten)]
        unlock: UnlockArgs,
        /// Internal: the check itself, in the child `check` supervises.
        #[arg(long, hide = true)]
        supervised_child: bool,
    },
    /// Find damaged copies and packs in an image and restore them in place.
    ///
    /// Restores a damaged copy of the metadata from its mirror copy, a damaged
    /// pack from its recovery data, damaged recovery data from the pack, and
    /// the header and tail copies from the current header. It writes only
    /// bytes that equal their recorded checksum, over space the image already
    /// uses; it makes no commit of its own, so names, contents and older
    /// commits stay as they are. Damage with no right bytes left anywhere
    /// (file data of an image without recovery data, a pack with more bad
    /// blocks than its recovery data covers) is named with the files it
    /// breaks and left as it is.
    ///
    /// The image must not be mounted. Exit status: 0 nothing `check` would
    /// flag is left (none found, or all repaired and read back); 1 damage or
    /// another problem is left; 2 couldn't scrub (image in use, not an image,
    /// its metadata unreadable, or it changed while being scrubbed). With
    /// `--dry-run` nothing is written: 0 clean, 1 damage found, 2 couldn't
    /// scrub.
    Scrub {
        /// Image to scrub.
        path: PathBuf,
        /// Say what would be repaired and what is left; write nothing.
        #[arg(long)]
        dry_run: bool,
        #[command(flatten)]
        unlock: UnlockArgs,
        /// Internal: the scrub itself, in the child `scrub` supervises.
        #[arg(long, hide = true)]
        supervised_child: bool,
    },
    /// List an image's older commits, or make one of them the newest.
    ///
    /// Without N it lists the commits the image keeps (the last 8, newest
    /// first) and changes nothing. With N it drops the N newest commits, so
    /// the one that was N back becomes the image as it is: everything written
    /// since is gone, and the space those commits used is reused by the next
    /// writes, so they can't be got back. Use it when the newest commits are
    /// damaged beyond `chonkfs scrub`; to just look at an older state, mount
    /// with `--rollback N` instead, which changes nothing.
    ///
    /// The image must not be mounted. Exit status: 0 done (or listed, or
    /// nothing to do); 2 refused or couldn't (image in use, no such commit,
    /// the older state's metadata is damaged or crashed the preflight).
    Rollback {
        /// Image to roll back.
        image: PathBuf,
        /// How many of the newest commits to drop (default: list the commits).
        n: Option<usize>,
        /// Say which commits would be dropped; write nothing.
        #[arg(long, requires = "n")]
        dry_run: bool,
        #[command(flatten)]
        unlock: UnlockArgs,
    },
    /// Enable the features of this chonkfs version on an existing image (only
    /// `create` and this command ever set feature bits; mounting never does).
    /// After it, older chonkfs can no longer open the image (it says which,
    /// per feature: `packed` needs 0.2.0, `compressed-meta` 0.3.0), except
    /// that `recovery` needs 0.4.0 to write: older builds can only read it.
    /// There is no downgrade: keep a copy first. The image must not be mounted.
    Upgrade {
        /// Image to upgrade.
        path: PathBuf,
        /// Say what would change; write nothing.
        #[arg(long)]
        dry_run: bool,
        #[command(flatten)]
        unlock: UnlockArgs,
    },
    /// Copy a file or folder into an image, much faster than copying it
    /// into the mounted volume. The image must not be mounted.
    ///
    /// SOURCE lands as DEST/<its name> in the image, like `cp -R`, with its
    /// permissions, owner, times, flags, extended attributes, symlinks and
    /// hard links. The name must not exist yet. Sockets are skipped. Exit
    /// status 1 means some items were skipped (warnings say which). If it
    /// stops on an error, what was copied so far stays in the image.
    Import {
        /// Image to import into.
        image: PathBuf,
        /// File or folder on this computer to copy (symlinks are copied as
        /// links, not followed).
        source: PathBuf,
        /// Existing folder in the image, from its root.
        #[arg(default_value = "/")]
        dest: String,
        #[command(flatten)]
        unlock: UnlockArgs,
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
        #[command(flatten)]
        unlock: UnlockArgs,
    },
    /// Mount an image as a folder. Runs in the background unless
    /// `--foreground` is given.
    #[command(long_about = mount_long_about())]
    Mount {
        /// Image to mount.
        image: PathBuf,
        #[arg(help = platform::MOUNTPOINT_HELP)]
        mountpoint: Option<PathBuf>,
        /// Refuse all changes.
        #[arg(long)]
        readonly: bool,
        /// Show the image as it was this many commits ago, read-only: nothing
        /// is written, and `chonkfs rollback` can make it permanent (see
        /// `chonkfs rollback IMAGE` for the commits there are).
        #[arg(long, value_name = "N", default_value_t = 0, conflicts_with = "sync")]
        rollback: usize,
        /// Serve in this process until unmounted (Ctrl-C unmounts), logging to
        /// stderr.
        #[arg(long)]
        foreground: bool,
        #[arg(long, conflicts_with = "foreground", help = platform::LOG_FILE_HELP)]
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
        /// Internal: the serving child of a background mount.
        #[arg(long, hide = true, requires = "foreground")]
        detached_child: bool,
        #[command(flatten)]
        unlock: UnlockArgs,
    },
    /// Show what an image is: its identity, features and versions, and how
    /// much it holds against how big it is.
    ///
    /// An unmounted image is opened read-only in a child process (the check's
    /// crash screen first), so a damaged or crafted one can't take this
    /// process down; if it does crash the child, a PROBLEM line says so and
    /// the exit status is 1. A mounted image is never opened and its mount
    /// point never touched: the figures come from the serving process's
    /// status file. Exit status: 0 shown; 1 the image crashed the preflight;
    /// 2 couldn't (not an image, in use, no such file).
    Info {
        /// Image to describe.
        image: PathBuf,
        #[command(flatten)]
        unlock: UnlockArgs,
        /// Internal: the read-only open itself, in the child `info` supervises.
        #[arg(long, hide = true)]
        supervised_child: bool,
    },
    /// The ways into an encrypted image: list them, add one, remove one.
    ///
    /// Adding or removing changes only the header: the data is not rewritten.
    /// The image must not be mounted.
    Key {
        #[command(subcommand)]
        action: KeyAction,
    },
    /// Encrypt a volume that isn't: afterwards it opens only with its key file
    /// or its recovery code.
    ///
    /// Makes a complete encrypted copy beside the image, checks it in full and
    /// then puts it in the image's place. Until that last step the image is
    /// not touched, and Ctrl-C leaves it as it was; interrupted at any point,
    /// it is still there and opens. It needs free space for the whole copy.
    /// Older commits (`chonkfs rollback`) are not kept.
    ///
    /// Only this file is encrypted: backups, snapshots, other copies and freed
    /// disk blocks still hold the old, readable data. The image must not be
    /// mounted.
    Encrypt {
        /// Image to encrypt.
        image: PathBuf,
        #[command(flatten)]
        key: convert::KeyArgs,
        /// Make no recovery code: the key file is then the only way in.
        #[arg(long)]
        no_recovery_code: bool,
        /// Also keep a key for this volume on this computer (macOS Keychain,
        /// Windows Credential Manager); it asks before using it
        #[arg(long)]
        save_key: bool,
        /// Internal: talk to an app on standard input and output.
        #[arg(long, hide = true)]
        machine: bool,
    },
    /// Turn an encrypted volume into one that opens without a key.
    ///
    /// Works like `encrypt`: a complete copy is made beside the image, checked
    /// and put in its place, so the image is never half converted and free
    /// space for the whole copy is needed. All ways in are dropped. The image
    /// must not be mounted.
    Decrypt {
        /// Image to decrypt.
        image: PathBuf,
        #[command(flatten)]
        unlock: UnlockArgs,
        /// Internal: talk to an app on standard input and output.
        #[arg(long, hide = true)]
        machine: bool,
    },
    /// Internal: what opening an image takes, as `key=value` lines, read from
    /// its header alone.
    #[command(hide = true)]
    UnlockInfo {
        /// Image to describe.
        image: PathBuf,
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
        #[arg(long, help = platform::EJECT_FORCE_HELP)]
        force: bool,
        /// Seconds to wait for the image to be closed after unmounting.
        #[arg(long, default_value_t = eject::DEFAULT_WAIT_SECS)]
        timeout: u64,
    },
    /// Internal: the preflight child (see `preflight`). Exit status 0
    /// passed, 10 damaged, 11 refused; anything else is a crash.
    #[command(name = preflight::child::SUBCOMMAND, hide = true)]
    Preflight {
        /// Image to screen (opened read-only; never modified).
        image: PathBuf,
        /// Also rehearse a writable open, one write and a commit in memory.
        #[arg(long, conflicts_with = "rollback")]
        rehearse: bool,
        /// Screen the root this many commits back instead of the newest.
        #[arg(long, default_value_t = 0)]
        rollback: usize,
        /// Only write the header copies to standard output.
        #[arg(long, conflicts_with_all = ["rehearse", "rollback", "unlock_stdin"])]
        headers: bool,
        /// The key is on standard input.
        #[arg(long)]
        unlock_stdin: bool,
    },
}

#[derive(Debug, Subcommand)]
enum KeyAction {
    /// Show the ways in: their kinds; with a key, their ids, dates and labels.
    List {
        /// Image to look at.
        image: PathBuf,
        #[command(flatten)]
        unlock: UnlockArgs,
    },
    /// Add a key file or a recovery code.
    Add {
        /// Image to change.
        image: PathBuf,
        #[command(flatten)]
        new: key::NewWayArgs,
        #[command(flatten)]
        unlock: UnlockArgs,
    },
    /// Keep a key for this volume on this computer (macOS Keychain, Windows
    /// Credential Manager), as one more way in. It asks before it is used
    Save {
        /// Image to change.
        image: PathBuf,
        #[command(flatten)]
        unlock: UnlockArgs,
    },
    /// Forget the key saved on this computer, and take it out of the volume.
    Forget {
        /// Image to change.
        image: PathBuf,
        #[command(flatten)]
        unlock: UnlockArgs,
    },
    /// Remove a way in. A key file or recovery code must remain.
    Remove {
        /// Image to change.
        image: PathBuf,
        /// A slot id from `key list`, or the key file to remove (write
        /// `./NAME` for a file named like an id).
        which: PathBuf,
        #[command(flatten)]
        unlock: UnlockArgs,
    },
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

/// The long help of `chonkfs mount`: shared text around what depends on the
/// operating system (what `fsync` does).
fn mount_long_about() -> String {
    format!(
        "Mount an image as a folder. Runs in the background unless `--foreground` is given.\n\n\
         Changes are committed about 1 s after activity stops, at least every 5 s while busy, \
         and on eject. A crash or power loss rolls the volume back to its last commit: \
         consistent and in order, but later changes are lost. {fsync}\n\n\
         Files unchanged for 5 minutes are squeezed (compressed, packed, deduplicated) in the \
         background once the volume has been idle for 30 s; each such pass is one commit.\n\n\
         Exit status: 0 mounted; 2 refused or failed; 3 not confirmed: the mount may still be \
         starting or stuck, so don't retry it (see the log file the message names).",
        fsync = platform::MOUNT_FSYNC_HELP
    )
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

    let res = run(cli.command, profile);
    match res {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            eprintln!("chonkfs: {e:#}");
            ExitCode::from(failure_code(&e))
        }
    }
}

/// Runs one command and returns its exit status. A command that opens an
/// image gets its key first ([`unlock::require`]); a supervised child gets the
/// one its parent hands it.
fn run(command: Command, profile: Option<profile::Profile>) -> anyhow::Result<u8> {
    match command {
        Command::Create {
            path,
            level,
            case_sensitive,
            recovery,
            encrypt: _,
            new_key_file,
            no_recovery_code,
            save_key,
        } => {
            // `--encrypt` and `--new-key-file` come together (clap).
            let encrypt = new_key_file.map(|new_key_file| create::Encrypt {
                new_key_file,
                recovery_code: !no_recovery_code,
                save_key,
            });
            let settings = chonkfs_format::Settings {
                level: level.into(),
                case_sensitive,
                recovery_percent: recovery,
                max_size: None,
            };
            create::run(&path, settings, encrypt.as_ref()).map(|()| 0)
        }
        Command::Check {
            path,
            rollback,
            unlock,
            supervised_child: true,
        } => {
            let way = unlock::from_stdin(&unlock)?;
            check::run(&path, rollback, way.as_ref()).map(|ok| u8::from(!ok))
        }
        Command::Check {
            path,
            rollback,
            unlock,
            supervised_child: false,
        } => {
            let way = unlock::require(&unlock, &path)?;
            check::supervise(&path, rollback, way.as_ref())
        }
        Command::Scrub {
            path,
            dry_run,
            unlock,
            supervised_child: true,
        } => {
            let way = unlock::from_stdin(&unlock)?;
            scrub::run(&path, dry_run, way.as_ref())
        }
        Command::Scrub {
            path,
            dry_run,
            unlock,
            supervised_child: false,
        } => {
            let way = unlock::require(&unlock, &path)?;
            scrub::supervise(&path, dry_run, way.as_ref())
        }
        Command::Rollback {
            image,
            n,
            dry_run,
            unlock,
        } => {
            let way = unlock::require(&unlock, &image)?;
            rollback::run(&image, n, dry_run, way.as_ref())
        }
        Command::Upgrade {
            path,
            dry_run,
            unlock,
        } => {
            let way = unlock::require(&unlock, &path)?;
            upgrade::run(&path, dry_run, way.as_ref())
        }
        Command::Import {
            image,
            source,
            dest,
            unlock,
        } => {
            let way = unlock::require(&unlock, &image)?;
            import::run(&image, &source, &dest, way.as_ref())
        }
        Command::Squeeze {
            path,
            threads,
            compact,
            unlock,
        } => {
            let way = unlock::require(&unlock, &path)?;
            squeeze::run(&path, threads.map(usize::from), compact, way.as_ref())
        }
        Command::Mount {
            image,
            mountpoint,
            readonly,
            rollback,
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
            detached_child,
            unlock,
        } => mount::run(&mount::Args {
            image,
            mountpoint,
            // An older root is only ever served read-only.
            read_only: readonly || rollback > 0,
            rollback,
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
            unlock,
        }),
        Command::Info {
            image,
            unlock,
            supervised_child: true,
        } => {
            let way = unlock::from_stdin(&unlock)?;
            info::run_child(&image, way.as_ref())
        }
        Command::Info {
            image,
            unlock,
            supervised_child: false,
        } => info::run(&image, &unlock),
        Command::Key { action } => match action {
            KeyAction::List { image, unlock } => key::list(&image, &unlock),
            KeyAction::Add { image, new, unlock } => key::add(&image, &new, &unlock),
            KeyAction::Save { image, unlock } => key::save(&image, &unlock),
            KeyAction::Forget { image, unlock } => key::forget(&image, &unlock),
            KeyAction::Remove {
                image,
                which,
                unlock,
            } => key::remove(&image, &which, &unlock),
        },
        Command::Encrypt {
            image,
            key,
            no_recovery_code,
            save_key,
            machine,
        } => convert::encrypt(&image, &key, !no_recovery_code, save_key, machine),
        Command::Decrypt {
            image,
            unlock,
            machine,
        } => convert::decrypt(&image, &unlock, machine),
        Command::UnlockInfo { image } => key::unlock_info(&image),
        Command::Status { target } => status::run(target.as_deref()),
        Command::Eject {
            target,
            force,
            timeout,
        } => eject::run(&target, force, Duration::from_secs(timeout)),
        Command::Preflight {
            image,
            headers: true,
            ..
        } => Ok(preflight::child::headers(&image)),
        Command::Preflight {
            image,
            rehearse,
            rollback,
            headers: false,
            unlock_stdin,
        } => {
            let way = unlock::from_stdin(&UnlockArgs {
                unlock_stdin,
                ..UnlockArgs::default()
            })?;
            Ok(preflight::child::run(
                &image,
                rehearse,
                rollback,
                way.as_ref(),
            ))
        }
    }
}

/// The exit status of a command that failed: 2, 3 for a background mount
/// whose outcome couldn't be confirmed ([`mount::Unconfirmed`]), or the code of
/// what kept it from a key ([`unlock::UnlockError`]).
fn failure_code(e: &anyhow::Error) -> u8 {
    if let Some(unlock) = e.downcast_ref::<unlock::UnlockError>() {
        unlock.code
    } else if e.downcast_ref::<mount::Unconfirmed>().is_some() {
        chonkfs_registry::MOUNT_EXIT_UNCONFIRMED
    } else {
        2
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::{Context, anyhow};

    #[test]
    fn only_an_unconfirmed_mount_exits_3() {
        assert_eq!(failure_code(&anyhow!("can't open x")), 2);
        let unconfirmed = anyhow::Error::from(mount::Unconfirmed("not confirmed".into()));
        assert_eq!(failure_code(&unconfirmed), 3);
        // Context added on the way up doesn't change the code.
        assert_eq!(failure_code(&unconfirmed.context("while mounting")), 3);
        let refused = Err::<(), _>(anyhow!("refused")).context("while mounting");
        assert_eq!(failure_code(&refused.unwrap_err()), 2);
    }
}
