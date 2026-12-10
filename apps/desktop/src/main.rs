//! The `chonkfs-app` executable: the process `chonkfs.app` runs.

// A GUI program: on Windows it gets no console window of its own.
#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]
#![deny(unsafe_code)]

#[cfg(any(target_os = "macos", target_os = "windows"))]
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
/// The order matters. The process is named for the OS first (the taskbar's
/// AppUserModelID on Windows) so every window and the tray icon belong to it.
/// lunepack's start-up call comes second: a rollback ends the process before
/// it opens anything. The loop and the services handler come next (luneui refuses
/// `single_instance` without the handler, and the launch's open request comes
/// during the run). Only the running copy then prepares the state folder and
/// opens the log: a second copy that wrote either would empty an over-long log
/// or change the folder under the first one.
#[cfg(any(target_os = "macos", target_os = "windows"))]
fn start() -> anyhow::Result<std::process::ExitCode> {
    use anyhow::Context as _;
    use chonkfs_app::config::{Launch, Paths};
    use chonkfs_app::lifecycle::{self, Next};
    use chonkfs_app::platform::services::{self, Instance, ServiceError};
    use chonkfs_app::{logging, platform, state, ui};

    platform::startup();
    // An installed copy that was just rolled back to the previous version has
    // already started it: nothing more to do here, no window, no lock.
    let started = lifecycle::startup();
    if started.next == Next::Exit {
        return Ok(std::process::ExitCode::SUCCESS);
    }
    let launch = Launch::parse(std::env::args_os().skip(1));
    let paths = Paths::from_home(std::env::var_os(platform::ROOT_VAR))?;
    let prepared = ui::host::prepare().context("the App could not start")?;
    for dropped in &launch.dropped {
        eprintln!("chonkfs-app: not a document I can open (not valid text): {dropped}");
    }
    // A second copy hands its documents to the running one, which may then
    // come to the front.
    platform::allow_hand_off();
    // Held until `run` has returned: dropping it ends the hand-off.
    let _instance = match services::single_instance(&paths.support_dir, &launch.documents) {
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
    started.log();
    tracing::info!(
        login = launch.login,
        documents = launch.documents.len(),
        dropped = ?launch.dropped,
        ignored = ?launch.ignored,
        "starting"
    );
    ui::host::run(prepared, &launch).context("the App stopped")?;
    tracing::info!("stopped");
    Ok(std::process::ExitCode::SUCCESS)
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn main() -> std::process::ExitCode {
    eprintln!("chonkfs-app runs on macOS and Windows only");
    std::process::ExitCode::from(1)
}
