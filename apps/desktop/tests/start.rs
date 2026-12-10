//! The start-up step that needs the real single-instance service: becoming the
//! one running copy under a home that has no `~/Library/Application Support`
//! (a new account), which luneui alone can't do (F3).
//!
//! luneui wants its handler set on the main thread and reads the real home
//! through `NSHomeDirectory`. So this target has no libtest harness (`main` is
//! the process's main thread) and the service runs only in a child process of
//! this binary, with `CFFIXED_USER_HOME` pointing at a temp dir. The parent
//! never calls it.
//!
//! On Windows the lock is a mutex, a pipe and a volatile registry key under the
//! user, so nothing on disk is isolated: the child must be the first copy
//! (it fails closed when another copy of the App runs, rather than hand a test
//! path to it), and the parent hands over to it through the real
//! `chonkfs-app.exe`, which is the argv path of a file-type launch (plan M3 D6).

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

// only-on: macos, windows: the single-instance service tests are the OS's own; this target has nothing to run on Linux (no GUI)
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn main() {}

#[cfg(target_os = "windows")]
fn main() {
    // Set only by the parent; without it the binary is the parent.
    match std::env::var("CHONKFS_START_CHILD").as_deref() {
        Ok("primary") => windows::primary(),
        _ => windows::parent(),
    }
}

// only-on: macos: this module drives luneui's services on Windows (mutex, pipe, argv documents)
#[cfg(target_os = "windows")]
mod windows {
    use std::io::{BufRead, BufReader, Read};
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::sync::mpsc::{self, Receiver};
    use std::thread;
    use std::time::{Duration, Instant};

    use chonkfs_app::platform::services::{self, Instance};
    use chonkfs_app::ui::AppEvent;
    use chonkfs_app::{platform, state};
    use winit::application::ApplicationHandler;
    use winit::event::WindowEvent;
    use winit::event_loop::ActiveEventLoop;
    use winit::platform::pump_events::EventLoopExtPumpEvents;
    use winit::window::WindowId;

    /// The longest a hand-off run or the primary may take.
    const BOUND: Duration = Duration::from_secs(15);
    /// The longest the primary pumps its loop: past both bounded hand-offs plus
    /// a margin, so a slow first run never finds the primary gone (the second
    /// copy would then become a full App in session 0). It ends as soon as it
    /// sees the reopen.
    const PRIMARY_LIFE: Duration = Duration::from_secs(2 * BOUND.as_secs() + 15);

    /// What the primary prints for each event, one line each.
    struct Printer {
        reopens: usize,
        opens: usize,
    }

    impl ApplicationHandler<AppEvent> for Printer {
        fn resumed(&mut self, _: &ActiveEventLoop) {}

        fn window_event(&mut self, _: &ActiveEventLoop, _: WindowId, _: WindowEvent) {}

        fn user_event(&mut self, _: &ActiveEventLoop, event: AppEvent) {
            match event {
                AppEvent::Open(paths) => {
                    self.opens += 1;
                    let list: Vec<String> = paths.iter().map(|p| p.display().to_string()).collect();
                    println!("open {}", list.join("|"));
                }
                AppEvent::Reopen => {
                    self.reopens += 1;
                    println!("reopen");
                }
                other => println!("other {other:?}"),
            }
        }
    }

    /// The first copy: becomes the running copy and reports what a second
    /// launch hands over, until it has seen the reopen (or `PRIMARY_LIFE`, 45 s, passes).
    pub fn primary() {
        let mut event_loop = platform::event_loop::<AppEvent>().expect("build the event loop");
        services::install(event_loop.create_proxy()).expect("install the handler");
        // Fails closed: another copy running (a real App, an earlier test)
        // means this is not the first copy, and nothing is handed to it.
        match services::single_instance(Path::new(""), &[]) {
            Ok(Instance::Primary(guard)) => {
                println!("ready");
                let mut app = Printer {
                    reopens: 0,
                    opens: 0,
                };
                let deadline = Instant::now() + PRIMARY_LIFE;
                while Instant::now() < deadline && app.reopens == 0 {
                    let _ = event_loop.pump_app_events(Some(Duration::from_millis(100)), &mut app);
                }
                drop(guard);
                println!("done");
            }
            Ok(Instance::HandedOff) => panic!("another copy is running: this one was handed off"),
            Err(e) => panic!("can't become the running copy: {e}"),
        }
    }

    /// Lines of `child`'s stdout, as they come.
    fn lines(child: &mut Child) -> Receiver<String> {
        let stdout = child.stdout.take().expect("stdout");
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    return;
                }
            }
        });
        rx
    }

    fn next_line(rx: &Receiver<String>, what: &str) -> String {
        rx.recv_timeout(BOUND)
            .unwrap_or_else(|e| panic!("the primary printed no {what}: {e}"))
    }

    /// Runs the real `chonkfs-app.exe` with `args` in `cwd`, bounded; returns
    /// its exit status and stderr. A run past the bound is a hand-off that
    /// didn't finish, and the test fails (the process is left to end; it is a
    /// second copy that holds nothing).
    fn hand_off(cwd: &Path, root: &Path, args: &[&str]) -> (std::process::ExitStatus, String) {
        let mut child = Command::new(env!("CARGO_BIN_EXE_chonkfs-app"))
            .args(args)
            .current_dir(cwd)
            .env(platform::ROOT_VAR, root)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("run chonkfs-app");
        let mut stderr = child.stderr.take().expect("stderr");
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let mut text = String::new();
            let _ = stderr.read_to_string(&mut text);
            let _ = tx.send(text);
        });
        let deadline = Instant::now() + BOUND;
        loop {
            match child.try_wait().expect("try_wait") {
                Some(status) => {
                    let said = rx.recv_timeout(BOUND).unwrap_or_default();
                    return (status, said);
                }
                None if Instant::now() < deadline => thread::sleep(Duration::from_millis(50)),
                None => panic!(
                    "chonkfs-app {args:?} (pid {}) didn't finish in {BOUND:?}",
                    child.id()
                ),
            }
        }
    }

    pub fn parent() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root: PathBuf = tmp.path().to_owned();
        let mut primary = Command::new(std::env::current_exe().expect("current_exe"))
            .env("CHONKFS_START_CHILD", "primary")
            .env(platform::ROOT_VAR, &root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("run the primary");
        let said = lines(&mut primary);
        let ready = next_line(&said, "ready line");
        assert_eq!(ready, "ready", "the primary didn't become the first copy");

        let relative = root.join("rel").join("a.chonk");
        let absolute = "C:\\x\\b.chonk";
        let (status, stderr) = hand_off(&root, &root, &["rel\\a.chonk", absolute]);
        assert!(
            status.success(),
            "hand-off with documents: {status}\n{stderr}"
        );
        assert!(stderr.contains("already running"), "{stderr}");
        let (status, stderr) = hand_off(&root, &root, &[]);
        assert!(
            status.success(),
            "hand-off with no argument: {status}\n{stderr}"
        );
        assert!(stderr.contains("already running"), "{stderr}");

        let open = next_line(&said, "open line");
        let want = format!("open {}|{absolute}", relative.display());
        assert_eq!(open, want, "what the primary was handed");
        assert_eq!(next_line(&said, "reopen line"), "reopen");
        assert_eq!(next_line(&said, "done line"), "done");
        let status = wait(&mut primary);
        assert!(status.success(), "the primary: {status}");

        assert!(
            !state::state_dir(&root).exists(),
            "a second copy that only hands over writes nothing: {}",
            state::state_dir(&root).display()
        );
        println!("argv documents and a reopen reach the first copy: ok");
    }

    fn wait(child: &mut Child) -> std::process::ExitStatus {
        let deadline = Instant::now() + BOUND;
        loop {
            match child.try_wait().expect("try_wait") {
                Some(status) => return status,
                None if Instant::now() < deadline => thread::sleep(Duration::from_millis(50)),
                None => panic!("the primary didn't end within {BOUND:?}"),
            }
        }
    }
}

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
