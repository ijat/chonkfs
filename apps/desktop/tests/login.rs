//! Start at login. The flow (policy, refusals, refresh) runs over an in-memory
//! record, so it needs no OS and writes nothing. One golden test, macOS only,
//! checks the bytes of the real record luneui's login item service writes
//! against the plist the App wrote itself before it used luneui.
//!
//! luneui finds the home through `NSHomeDirectory`, which ignores `HOME`: any
//! in-process call of `LoginService` acts on the user's real home. So the real
//! service runs only in a child process started with `CFFIXED_USER_HOME` set to
//! a temp dir, and the child refuses to do anything unless `NSHomeDirectory`
//! says it is there.

// only-on: windows: the flow is tested over macOS bundle paths (/Applications/*.app) and Unix modes; Windows has no login bundle until M4 (plan M3 D7)
#![cfg(unix)]
#![allow(missing_docs)]
// Test helpers (not `#[test]` functions) report failures with `expect` and `panic!`.
#![allow(clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};

use chonkfs_app::login::{self, Error, LoginItems, MemoryItems, Refusal, Rule, State};

fn home() -> &'static Path {
    Path::new("/Users/me")
}

const BUNDLE: &str = "/Applications/chonkfs.app";

#[test]
fn a_path_with_a_control_character_is_refused_and_nothing_is_written() {
    let items = MemoryItems::new();
    for bad in [
        "/Applications/a\nb.app",
        "/Applications/a\u{1}b.app",
        "/Applications/a\u{7f}.app",
    ] {
        let err = login::enable(&items, Rule::MacBundle, home(), Some(Path::new(bad)))
            .expect_err("must refuse");
        assert!(
            matches!(err, Error::Refused(Refusal::ControlCharacter(_))),
            "{err}"
        );
    }
    assert_eq!(items.registrations(), 0);
    assert_eq!(items.program(), None);
}

#[test]
fn a_build_outside_applications_is_unavailable_and_nothing_is_written() {
    let items = MemoryItems::new();
    let bundle = PathBuf::from("/Users/me/src/chonkfs/target/debug/chonkfs.app");
    let State::Unavailable(why) = login::state(&items, Rule::MacBundle, home(), Some(&bundle))
    else {
        unreachable!("a target/ build must be unavailable");
    };
    assert!(why.contains("/Applications"), "{why}");
    assert!(login::enable(&items, Rule::MacBundle, home(), Some(&bundle)).is_err());
    assert!(
        !login::refresh_on_start(&items, Rule::MacBundle, home(), Some(&bundle)).expect("refresh")
    );
    assert!(login::state(&items, Rule::MacBundle, home(), None) != State::On);
    assert_eq!(items.registrations(), 0);
}

#[test]
fn no_bundle_is_refused_with_its_words() {
    let items = MemoryItems::new();
    let err = login::enable(&items, Rule::MacBundle, home(), None).expect_err("no bundle");
    assert!(err.to_string().contains("app bundle"), "{err}");
    assert_eq!(items.registrations(), 0);
}

#[test]
fn the_state_follows_the_record() {
    let items = MemoryItems::new();
    let bundle = Path::new(BUNDLE);
    assert_eq!(
        login::state(&items, Rule::MacBundle, home(), Some(bundle)),
        State::Off
    );
    login::enable(&items, Rule::MacBundle, home(), Some(bundle)).expect("enable");
    assert_eq!(items.program().as_deref(), Some(bundle));
    assert_eq!(
        login::state(&items, Rule::MacBundle, home(), Some(bundle)),
        State::On
    );
    login::disable(&items).expect("disable");
    assert_eq!(
        login::state(&items, Rule::MacBundle, home(), Some(bundle)),
        State::Off
    );
    login::disable(&items).expect("a missing record is fine");
}

#[test]
fn a_bundle_under_the_homes_applications_folder_may_write() {
    let items = MemoryItems::new();
    let bundle = home().join("Applications/chonkfs.app");
    login::enable(&items, Rule::MacBundle, home(), Some(&bundle)).expect("enable");
    assert_eq!(
        login::state(&items, Rule::MacBundle, home(), Some(&bundle)),
        State::On
    );
}

#[test]
fn refresh_rewrites_only_for_an_installed_path_that_differs() {
    let items = MemoryItems::new();
    let old = Path::new("/Applications/old.app");
    let new = Path::new("/Applications/new.app");
    login::enable(&items, Rule::MacBundle, home(), Some(old)).expect("enable");
    assert_eq!(items.registrations(), 1);
    // The same path: left alone.
    assert!(!login::refresh_on_start(&items, Rule::MacBundle, home(), Some(old)).expect("refresh"));
    assert_eq!(items.registrations(), 1);
    // A moved App: rewritten.
    assert!(login::refresh_on_start(&items, Rule::MacBundle, home(), Some(new)).expect("refresh"));
    assert_eq!(items.program().as_deref(), Some(new));
    // A build that may not write leaves the installed one's record as it is.
    let dev = Path::new("/Users/me/src/target/debug/chonkfs.app");
    assert!(!login::refresh_on_start(&items, Rule::MacBundle, home(), Some(dev)).expect("refresh"));
    assert_eq!(items.program().as_deref(), Some(new));
    // Toggle off: nothing is created by a refresh.
    login::disable(&items).expect("disable");
    assert!(!login::refresh_on_start(&items, Rule::MacBundle, home(), Some(new)).expect("refresh"));
    assert_eq!(items.program(), None);
}

#[test]
fn a_record_that_cant_be_read_back_counts_as_on_and_is_rewritten() {
    let items = MemoryItems::new();
    items.set_unreadable();
    assert!(items.registered().is_err());
    let bundle = Path::new(BUNDLE);
    assert_eq!(
        login::state(&items, Rule::MacBundle, home(), Some(bundle)),
        State::On
    );
    assert!(
        login::refresh_on_start(&items, Rule::MacBundle, home(), Some(bundle)).expect("refresh")
    );
    assert_eq!(items.program().as_deref(), Some(bundle));
}

#[test]
fn the_os_words_of_a_failed_change_reach_the_caller() {
    #[derive(Debug)]
    struct Failing;
    impl LoginItems for Failing {
        fn registered(&self) -> Result<Option<PathBuf>, String> {
            Ok(None)
        }
        fn register(&self, _: &Path) -> Result<(), String> {
            Err("cannot write /x".to_owned())
        }
        fn unregister(&self) -> Result<(), String> {
            Err("cannot remove /x".to_owned())
        }
    }
    let err = login::enable(&Failing, Rule::MacBundle, home(), Some(Path::new(BUNDLE)))
        .expect_err("fails");
    assert_eq!(err.to_string(), "cannot write /x");
    let err = login::disable(&Failing).expect_err("fails");
    assert_eq!(err.to_string(), "cannot remove /x");
}

// The golden test: macOS's real login item service in a child process.

// only-on: macos: luneui's login item service writes a LaunchAgent, and the test reads it with plutil
#[cfg(target_os = "macos")]
mod golden {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use chonkfs_app::login::{self, LoginItems, Rule, State};
    use chonkfs_app::platform::services::LoginService;

    /// Set only by the parent test; the child does nothing without it.
    const CHILD: &str = "CHONKFS_LOGIN_CHILD";
    /// What the child does: write, read, refresh or remove.
    const STAGE: &str = "CHONKFS_LOGIN_STAGE";
    /// The bundle's name: it holds a `&` and a `<` and `>`, which the plist escapes.
    const BUNDLE_NAME: &str = "chonkfs & <co>.app";

    /// The plist the App wrote before it used luneui, kept as it was: the
    /// reference the real writer's bytes must equal.
    fn reference(bundle: &Path) -> String {
        let escape = |text: &str| {
            text.replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;")
        };
        let path = escape(bundle.to_str().expect("utf-8"));
        let (label, bundle_id) = (login::LABEL, login::BUNDLE_ID);
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
<plist version=\"1.0\">\n\
<dict>\n\
\t<key>Label</key>\n\
\t<string>{label}</string>\n\
\t<key>ProgramArguments</key>\n\
\t<array>\n\
\t\t<string>/usr/bin/open</string>\n\
\t\t<string>-a</string>\n\
\t\t<string>{path}</string>\n\
\t\t<string>--args</string>\n\
\t\t<string>--login</string>\n\
\t</array>\n\
\t<key>RunAtLoad</key>\n\
\t<true/>\n\
\t<key>LimitLoadToSessionType</key>\n\
\t<string>Aqua</string>\n\
\t<key>ProcessType</key>\n\
\t<string>Interactive</string>\n\
\t<key>AssociatedBundleIdentifiers</key>\n\
\t<array>\n\
\t\t<string>{bundle_id}</string>\n\
\t</array>\n\
</dict>\n\
</plist>\n"
        )
    }

    fn bundle_in(home: &Path) -> PathBuf {
        home.join("Applications").join(BUNDLE_NAME)
    }

    fn make_bundle(home: &Path) {
        let contents = bundle_in(home).join("Contents");
        fs::create_dir_all(&contents).expect("bundle dir");
        let info = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\">\n<dict>\n\
\t<key>CFBundleIdentifier</key>\n\t<string>{}</string>\n</dict>\n</plist>\n",
            login::BUNDLE_ID
        );
        fs::write(contents.join("Info.plist"), info).expect("Info.plist");
    }

    fn agents(home: &Path) -> PathBuf {
        home.join("Library/LaunchAgents")
    }

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).expect("metadata").permissions().mode() & 0o777
    }

    fn real_plist() -> Option<Vec<u8>> {
        let home = std::env::var_os("HOME").expect("HOME is set");
        let file = agents(Path::new(&home)).join(login::FILE_NAME);
        match fs::read(file) {
            Ok(bytes) => Some(bytes),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => panic!("the real plist can't be read: {e}"),
        }
    }

    /// Runs this test binary's `login_child` with the temp dir as the home and
    /// returns what it printed. It must have said it ran.
    fn child(home: &Path, stage: &str) -> String {
        let exe = std::env::current_exe().expect("current_exe");
        let out = Command::new(exe)
            .args(["--exact", "golden::login_child", "--ignored", "--nocapture"])
            .env("CFFIXED_USER_HOME", home)
            .env(CHILD, "1")
            .env(STAGE, stage)
            .output()
            .expect("run the child");
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        println!("login child ({stage}): {}", out.status);
        assert!(
            out.status.success(),
            "the child failed at {stage}: {}\n{stdout}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            stdout.contains(&format!("login-child-ran: {stage}")),
            "the child didn't run {stage}:\n{stdout}"
        );
        stdout
    }

    /// The child: the only place the real `LoginService` is called. It fails
    /// closed: no home from the parent, or a home `NSHomeDirectory` doesn't
    /// agree with, and it panics before touching anything.
    #[test]
    #[ignore = "run by the golden parent in a child process with CFFIXED_USER_HOME set"]
    fn login_child() {
        if std::env::var_os(CHILD).is_none_or(|v| v != "1") {
            return;
        }
        let home = PathBuf::from(
            std::env::var_os("CFFIXED_USER_HOME").expect("CFFIXED_USER_HOME is set by the parent"),
        );
        let stage = std::env::var(STAGE).expect("a stage");
        let seen = objc2_foundation::NSHomeDirectory().to_string();
        assert_eq!(
            Path::new(&seen),
            home,
            "NSHomeDirectory is not the temp home: refusing to touch it"
        );
        assert!(
            home.starts_with(std::env::temp_dir().canonicalize().expect("temp dir"))
                || home.starts_with(std::env::temp_dir()),
            "the home isn't under the temp dir: {}",
            home.display()
        );
        let bundle = bundle_in(&home);
        let service = LoginService;
        match stage.as_str() {
            "write" => {
                login::enable(&service, Rule::MacBundle, &home, Some(&bundle)).expect("enable")
            }
            "read" => {
                assert_eq!(service.registered().expect("read back"), Some(bundle));
            }
            "refresh" => {
                assert!(service.registered().is_err(), "the garbage must not read");
                assert_eq!(
                    login::state(&service, Rule::MacBundle, &home, Some(&bundle)),
                    State::On
                );
                assert!(
                    login::refresh_on_start(&service, Rule::MacBundle, &home, Some(&bundle))
                        .expect("refresh")
                );
            }
            "remove" => {
                login::disable(&service).expect("disable");
                assert_eq!(service.registered().expect("read"), None);
                login::disable(&service).expect("a missing record is fine");
            }
            other => panic!("unknown stage {other}"),
        }
        println!("login-child-ran: {stage}");
    }

    fn plutil_lint(file: &Path) {
        let out = Command::new("/usr/bin/plutil")
            .arg("-lint")
            .arg(file)
            .output()
            .expect("run plutil");
        assert!(
            out.status.success(),
            "plutil -lint failed: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn the_real_service_writes_the_bytes_the_app_always_wrote() {
        let before = real_plist();
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().to_owned();
        make_bundle(&home);
        let bundle = bundle_in(&home);
        let dir = agents(&home);
        let file = dir.join(login::FILE_NAME);

        child(&home, "write");
        assert_eq!(
            fs::read_to_string(&file).expect("the plist"),
            reference(&bundle),
            "the real writer's bytes differ from the App's own plist"
        );
        plutil_lint(&file);
        assert_eq!(mode(&file), 0o644);
        assert_eq!(mode(&dir), 0o755);
        let names: Vec<_> = fs::read_dir(&dir)
            .expect("ls")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, [login::FILE_NAME], "no temp file is left");

        child(&home, "read");

        // A record that can't be read back is rewritten by the refresh.
        fs::write(&file, [0xff, 0xfe]).expect("garbage");
        child(&home, "refresh");
        assert_eq!(
            fs::read_to_string(&file).expect("the plist"),
            reference(&bundle)
        );

        child(&home, "remove");
        assert!(!file.exists());

        assert_eq!(
            real_plist(),
            before,
            "the real login plist changed: the test touched the real home"
        );
    }
}
