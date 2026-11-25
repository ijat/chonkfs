//! The login plist, written into a temp home and read back with macOS's own
//! `plutil` (never the real `~/Library/LaunchAgents`, never `launchctl`).

// only-on: macos: reads the plist with macOS's plutil
#![cfg(target_os = "macos")]
#![allow(missing_docs)]
// Test helpers (not `#[test]` functions) report failures with `expect`.
#![allow(clippy::expect_used)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use chonkfs_app::login::{self, Error, Refusal, State};

fn plutil(args: &[&str], file: &Path) -> String {
    let out = Command::new("/usr/bin/plutil")
        .args(args)
        .arg(file)
        .output()
        .expect("run plutil");
    assert!(
        out.status.success(),
        "plutil {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).expect("utf-8")
}

/// The top-level keys of the plist, as `plutil -p` lists them, sorted (the
/// order of `-convert json` isn't stable, so nothing here depends on it).
fn keys(file: &Path) -> Vec<String> {
    let mut keys: Vec<String> = plutil(&["-p"], file)
        .lines()
        .filter_map(|line| line.strip_prefix("  \""))
        .filter_map(|rest| rest.split_once("\" => "))
        .map(|(key, _)| key.to_owned())
        .collect();
    keys.sort();
    keys
}

/// One top-level value: scalars as plutil's `raw`, arrays as JSON (`/`
/// escaped as plutil does; JSON can't have a bare scalar at the top).
fn value(file: &Path, key: &str, kind: &str) -> String {
    plutil(&["-extract", key, kind, "-o", "-"], file)
        .trim_end_matches('\n')
        .to_owned()
}

/// Checks the whole plist of `bundle` the way plutil reads it: exactly these
/// keys and these values.
fn assert_plist(file: &Path, bundle: &str) {
    let slash = |s: &str| s.replace('/', "\\/");
    assert_eq!(
        keys(file),
        [
            "AssociatedBundleIdentifiers",
            "Label",
            "LimitLoadToSessionType",
            "ProcessType",
            "ProgramArguments",
            "RunAtLoad"
        ]
    );
    assert_eq!(value(file, "Label", "raw"), "dev.izzat.chonkfs.login");
    assert_eq!(value(file, "RunAtLoad", "raw"), "true");
    assert_eq!(value(file, "LimitLoadToSessionType", "raw"), "Aqua");
    assert_eq!(value(file, "ProcessType", "raw"), "Interactive");
    assert_eq!(
        value(file, "AssociatedBundleIdentifiers", "json"),
        "[\"dev.izzat.chonkfs.app\"]"
    );
    assert_eq!(
        value(file, "ProgramArguments", "json"),
        format!(
            "[\"{}\",\"-a\",\"{}\",\"--args\",\"--login\"]",
            slash("/usr/bin/open"),
            slash(bundle)
        )
    );
    // And the whole file converts to JSON with the argument in it.
    let json = plutil(&["-convert", "json", "-o", "-"], file);
    assert!(
        json.contains(&format!("\"-a\",\"{}\"", slash(bundle))),
        "{json}"
    );
    // The same argument as a raw string: no escaping left to hide a mistake.
    assert_eq!(
        plutil(&["-extract", "ProgramArguments.2", "raw", "-o", "-"], file).trim_end_matches('\n'),
        bundle
    );
}

fn home() -> tempfile::TempDir {
    tempfile::tempdir().expect("tempdir")
}

fn listing(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .expect("ls")
        .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).expect("metadata").permissions().mode() & 0o777
}

#[test]
fn the_written_plist_reads_back_with_the_exact_keys_and_arguments() {
    let h = home();
    let bundle = Path::new("/Applications/chonkfs.app");
    login::enable(h.path(), Some(bundle)).expect("enable");
    let file = login::plist_path(h.path());
    plutil(&["-lint"], &file);
    assert_plist(&file, "/Applications/chonkfs.app");
}

#[test]
fn a_path_with_xml_characters_round_trips_through_plutil() {
    let h = home();
    let bundle = "/Applications/a&b<c>.app";
    login::enable(h.path(), Some(Path::new(bundle))).expect("enable");
    let file = login::plist_path(h.path());
    plutil(&["-lint"], &file);
    assert_plist(&file, bundle);
}

#[test]
fn a_path_with_a_control_character_is_refused_and_nothing_is_written() {
    let h = home();
    for bad in [
        "/Applications/a\nb.app",
        "/Applications/a\u{1}b.app",
        "/Applications/a\u{7f}.app",
    ] {
        let err = login::enable(h.path(), Some(Path::new(bad))).expect_err("must refuse");
        assert!(
            matches!(err, Error::Refused(Refusal::ControlCharacter(_))),
            "{err}"
        );
    }
    assert!(!h.path().join("Library").exists(), "not even the directory");
}

#[test]
fn a_build_outside_applications_is_unavailable_and_nothing_is_written() {
    let h = home();
    let bundle = PathBuf::from("/Users/me/src/chonkfs/target/debug/chonkfs.app");
    let State::Unavailable(why) = login::state(h.path(), Some(&bundle)) else {
        unreachable!("a target/ build must be unavailable");
    };
    assert!(why.contains("/Applications"), "{why}");
    assert!(login::enable(h.path(), Some(&bundle)).is_err());
    assert!(!login::refresh_on_start(h.path(), Some(&bundle)).expect("refresh"));
    assert!(login::state(h.path(), None) != State::On);
    assert!(!h.path().join("Library").exists());
}

#[test]
fn the_state_follows_the_file() {
    let h = home();
    let bundle = Path::new("/Applications/chonkfs.app");
    assert_eq!(login::state(h.path(), Some(bundle)), State::Off);
    login::enable(h.path(), Some(bundle)).expect("enable");
    assert_eq!(login::state(h.path(), Some(bundle)), State::On);
    login::disable(h.path()).expect("disable");
    assert_eq!(login::state(h.path(), Some(bundle)), State::Off);
    login::disable(h.path()).expect("a missing file is fine");
}

#[test]
fn a_bundle_under_the_homes_applications_folder_may_write() {
    let h = home();
    let bundle = h.path().join("Applications/chonkfs.app");
    login::enable(h.path(), Some(&bundle)).expect("enable");
    assert_eq!(login::state(h.path(), Some(&bundle)), State::On);
}

#[test]
fn refresh_rewrites_only_for_an_installed_path_that_differs() {
    let h = home();
    let old = Path::new("/Applications/old.app");
    let new = Path::new("/Applications/new.app");
    login::enable(h.path(), Some(old)).expect("enable");
    let file = login::plist_path(h.path());
    // The same path: left alone (same file, same contents).
    let before = fs::read(&file).expect("read");
    assert!(!login::refresh_on_start(h.path(), Some(old)).expect("refresh"));
    assert_eq!(fs::read(&file).expect("read"), before);
    // A moved App: rewritten.
    assert!(login::refresh_on_start(h.path(), Some(new)).expect("refresh"));
    assert_plist(&file, "/Applications/new.app");
    // A build that may not write leaves the installed one's file as it is.
    let dev = Path::new("/Users/me/src/target/debug/chonkfs.app");
    assert!(!login::refresh_on_start(h.path(), Some(dev)).expect("refresh"));
    assert_plist(&file, "/Applications/new.app");
    // Toggle off: nothing is created by a refresh.
    login::disable(h.path()).expect("disable");
    assert!(!login::refresh_on_start(h.path(), Some(new)).expect("refresh"));
    assert!(!file.exists());
}

#[test]
fn the_plist_is_0644_the_directory_0755_and_no_temp_file_is_left() {
    let h = home();
    login::enable(h.path(), Some(Path::new("/Applications/chonkfs.app"))).expect("enable");
    login::enable(h.path(), Some(Path::new("/Applications/chonkfs.app"))).expect("again");
    let dir = login::agents_dir(h.path());
    assert_eq!(mode(&login::plist_path(h.path())), 0o644);
    assert_eq!(mode(&dir), 0o755);
    assert_eq!(listing(&dir), [login::FILE_NAME]);
}

#[test]
fn an_existing_launch_agents_directory_keeps_its_mode_and_its_other_files() {
    let h = home();
    let dir = login::agents_dir(h.path());
    fs::create_dir_all(&dir).expect("mkdir");
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).expect("chmod");
    fs::write(dir.join("other.plist"), "x").expect("write");
    login::enable(h.path(), Some(Path::new("/Applications/chonkfs.app"))).expect("enable");
    assert_eq!(mode(&dir), 0o700);
    assert_eq!(listing(&dir), [login::FILE_NAME, "other.plist"]);
}

#[test]
fn a_plist_that_cant_be_read_back_is_rewritten() {
    let h = home();
    let dir = login::agents_dir(h.path());
    fs::create_dir_all(&dir).expect("mkdir");
    fs::write(login::plist_path(h.path()), [0xff, 0xfe]).expect("write");
    let bundle = Path::new("/Applications/chonkfs.app");
    assert!(login::refresh_on_start(h.path(), Some(bundle)).expect("refresh"));
    plutil(&["-lint"], &login::plist_path(h.path()));
}
