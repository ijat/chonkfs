//! The start-up step that needs the real single-instance service: becoming the
//! one running copy under a home that has no `~/Library/Application Support`
//! (a new account), which luneui alone can't do (F3).
//!
//! luneui wants its handler set on the main thread and reads the real home
//! through `NSHomeDirectory`. So this target has no libtest harness (`main` is
//! the process's main thread) and the service runs only in a child process of
//! this binary, with `CFFIXED_USER_HOME` pointing at a temp dir. The parent
//! never calls it.

// A test target without libtest: it reports failures with `expect` and `panic!`.
#![allow(clippy::expect_used, clippy::panic)]

#[cfg(target_os = "macos")]
fn main() {
    // Set only by the parent; without it the binary is the parent.
    if std::env::var_os("CHONKFS_START_CHILD").is_some_and(|v| v == "1") {
        child();
    } else {
        parent();
    }
}

// only-on: linux: the App's single-instance service is macOS only; this target has nothing to run elsewhere
#[cfg(not(target_os = "macos"))]
fn main() {}

#[cfg(target_os = "macos")]
fn child() {
    use std::path::{Path, PathBuf};

    use chonkfs_app::platform::services::{self, Instance};

    // Fails closed: no home from the parent, or a home `NSHomeDirectory`
    // doesn't agree with, and it panics before any write.
    let home = PathBuf::from(
        std::env::var_os("CFFIXED_USER_HOME").expect("CFFIXED_USER_HOME is set by the parent"),
    );
    let seen = objc2_foundation::NSHomeDirectory().to_string();
    assert_eq!(
        Path::new(&seen),
        home,
        "NSHomeDirectory is not the temp home: refusing to touch it"
    );
    assert!(
        home.starts_with("/tmp/"),
        "the home isn't under /tmp: {}",
        home.display()
    );
    // luneui refuses `single_instance` without a handler.
    lune_ui::services::set_event_handler(|_| {}).expect("set the handler");
    let support = chonkfs_app::state::support_dir(&home);
    match services::single_instance(&support, &[]) {
        Ok(Instance::Primary(guard)) => drop(guard),
        Ok(Instance::HandedOff) => panic!("handed off in an empty home"),
        Err(e) => panic!("can't become the running copy: {e}"),
    }
    println!("start-child-ran");
}

#[cfg(target_os = "macos")]
fn parent() {
    use std::process::Command;

    // Short: the socket path is the home plus 66 bytes and holds 103.
    let tmp = tempfile::Builder::new()
        .prefix("cf")
        .tempdir_in("/tmp")
        .expect("tempdir");
    let home = tmp.path();
    assert!(!home.join("Library").exists());
    let out = Command::new(std::env::current_exe().expect("current_exe"))
        .env("CFFIXED_USER_HOME", home)
        .env("CHONKFS_START_CHILD", "1")
        .output()
        .expect("run the child");
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    println!("start child: {}", out.status);
    assert!(
        out.status.success(),
        "the child failed: {}\n{stdout}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        stdout.contains("start-child-ran"),
        "the child didn't run:\n{stdout}"
    );
    let support = chonkfs_app::state::support_dir(home);
    assert!(support.is_dir(), "the support folder is made");
    assert!(
        support
            .join("dev.izzat.chonkfs.app.instance/lock")
            .is_file(),
        "luneui's lock is there"
    );
    assert!(
        !chonkfs_app::state::state_dir(home).exists(),
        "a start that only takes the lock writes nothing to the state dir"
    );
    println!("a home without Application Support still starts: ok");
}
