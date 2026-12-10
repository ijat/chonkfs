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

/// Builds the event loop, becomes the one running copy, opens the log and runs
/// the event loop.
///
/// The order matters. The loop and the services handler come first (luneui
/// refuses `single_instance` without the handler, and the launch's open
/// request comes during the run). Only the running copy then prepares the state
/// folder and opens the log: a second copy that wrote either would empty an
/// over-long log or change the folder under the first one.
#[cfg(target_os = "macos")]
fn start() -> anyhow::Result<std::process::ExitCode> {
    use anyhow::Context as _;
    use chonkfs_app::config::{Launch, Paths};
    use chonkfs_app::platform::services::{self, Instance, ServiceError};
    use chonkfs_app::{logging, state, ui};

    let launch = Launch::parse(std::env::args_os().skip(1));
    let paths = Paths::from_home(std::env::var_os("HOME"))?;
    let prepared = ui::host::prepare().context("the App could not start")?;
    // Held until `run` has returned: dropping it ends the hand-off.
    let _instance = match services::single_instance(&paths.support_dir) {
        Ok(Instance::Primary(guard)) => guard,
        Ok(Instance::HandedOff) => {
            eprintln!("chonkfs is already running");
            return Ok(std::process::ExitCode::SUCCESS);
        }
        // A copy holds the lock but can't be reached: still "already running".
        Err(ServiceError::HandOff(why)) => {
            eprintln!("chonkfs is already running: {why}");
            return Ok(std::process::ExitCode::SUCCESS);
        }
        Err(e) => return Err(e).context("can't become the one running copy"),
    };
    state::prepare_dir(&paths.state_dir)?;
    // Without a log the App still runs.
    if let Err(e) = logging::init(&paths) {
        eprintln!("chonkfs-app: {e}");
    }
    tracing::info!(login = launch.login, ignored = ?launch.ignored, "starting");
    ui::host::run(prepared, &launch).context("the App stopped")?;
    tracing::info!("stopped");
    Ok(std::process::ExitCode::SUCCESS)
}

#[cfg(not(target_os = "macos"))]
fn main() -> std::process::ExitCode {
    eprintln!("chonkfs-app runs on macOS only");
    std::process::ExitCode::from(1)
}
