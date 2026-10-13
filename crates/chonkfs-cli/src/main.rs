//! `chonkfs`: create, inspect and (later) mount chonkfs images.

mod check;
mod create;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};

#[derive(Debug, Parser)]
#[command(
    version,
    about = "A folder that takes up half the space and still works like a folder"
)]
struct Cli {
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
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("CHONKFS_LOG")
                .unwrap_or_else(|_| "warn".into()),
        )
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();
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
        .map(|()| true),
        Command::Check { path, rollback } => check::run(&path, rollback),
    };
    match res {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(e) => {
            eprintln!("chonkfs: {e:#}");
            ExitCode::from(2)
        }
    }
}
