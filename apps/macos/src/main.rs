//! The `chonkfs-app` executable: the process `chonkfs.app` runs.

#![deny(unsafe_code)]

#[cfg(target_os = "macos")]
fn main() -> std::process::ExitCode {
    match start() {
        Ok(code) => code,
        Err(e) => {
            eprintln!("chonkfs-app: {e:#}");
            std::process::ExitCode::from(1)
        }
    }
}

/// Takes the single-instance lock, opens the log and runs the event loop.
#[cfg(target_os = "macos")]
fn start() -> anyhow::Result<std::process::ExitCode> {
    use anyhow::Context as _;
    use chonkfs_app::config::{Launch, Paths};
    use chonkfs_app::state::lock::{self, Acquired};
    use chonkfs_app::{logging, ui};

    let launch = Launch::parse(std::env::args_os().skip(1));
    let paths = Paths::from_home(std::env::var_os("HOME"))?;
    let _instance = match lock::acquire(&paths.state_dir, &paths.lock_file)? {
        Acquired::Held(lock) => lock,
        Acquired::AlreadyRunning => {
            eprintln!("chonkfs is already running");
            return Ok(std::process::ExitCode::SUCCESS);
        }
    };
    // Without a log the App still runs.
    if let Err(e) = logging::init(&paths) {
        eprintln!("chonkfs-app: {e}");
    }
    tracing::info!(login = launch.login, ignored = ?launch.ignored, "starting");
    ui::host::run(&launch).context("the App stopped")?;
    tracing::info!("stopped");
    Ok(std::process::ExitCode::SUCCESS)
}

#[cfg(not(target_os = "macos"))]
fn main() -> std::process::ExitCode {
    eprintln!("chonkfs-app runs on macOS only");
    std::process::ExitCode::from(1)
}
