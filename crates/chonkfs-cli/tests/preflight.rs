//! The preflight against every parked redb repro (`chonkfs-fuzz/parked/`).
//!
//! Each repro is sealed into an image and offered to the real binary only:
//! never opened in this process, so a regression to a hang or a crash costs
//! the preflight's deadline, not the test run. For each one the preflight
//! child must not pass it, and `check` and `squeeze` must refuse it and
//! exit normally with the image untouched.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::fs;
use std::process::Output;
use std::time::Duration;

use common::{Env, text};

/// Bound for one child command; the preflight's own deadline (set below) is
/// well inside it.
const LIMIT: Duration = Duration::from_secs(60);

/// The preflight deadline the replay runs under, in seconds. A repro that
/// hung would show as a timeout refusal after this long, not as a hung test.
const DEADLINE_SECS: &str = "20";

/// Where a repro stopped, by the preflight child's exit status and text.
fn stage(o: &Output) -> String {
    match o.status.code() {
        Some(10) => "integrity check false".into(),
        Some(11) => format!("open/walk error: {}", text(&o.stdout).trim()),
        Some(101) => "crash: panic (exit 101)".into(),
        Some(c) => format!("exit {c}"),
        None => "crash: signal".into(),
    }
}

/// Seals each parked `volume` repro into an image and runs `chonkfs
/// __preflight --rehearse`, `check` and `squeeze` on it. Prints one
/// `STAGE <file>: <stage>` line per repro (`--nocapture`).
#[test]
fn every_parked_volume_repro_is_refused_without_harming_the_caller() {
    let env = Env::new();
    let mut files: Vec<_> = fs::read_dir(common::parked_dir())
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.is_file())
        .collect();
    files.sort();
    assert_eq!(files.len(), 62, "the parked volume repros: {files:?}");

    for repro in files {
        let name = repro.file_name().unwrap().to_string_lossy().into_owned();
        let (img, bytes) = env.parked_image(&name);

        let run = |args: &[&str]| -> Output {
            let mut cmd = env.command();
            cmd.env("CHONKFS_PREFLIGHT_TIMEOUT", DEADLINE_SECS)
                .args(args)
                .arg(&img);
            common::run_for(&mut cmd, LIMIT)
        };

        let pre = run(&["__preflight", "--rehearse"]);
        assert_ne!(pre.status.code(), Some(0), "{name} passed the preflight");
        println!("STAGE {name}: {}", stage(&pre));
        let ro = run(&["__preflight"]);
        println!("STAGE-RO {name}: {}", stage(&ro));

        // `check` reports what its child found as a problem line (exit 1); an
        // image redb refuses to open at all gets the ordinary open error
        // (exit 2), as any image that can't be opened does.
        let check = run(&["check"]);
        let shown = format!("{name}: {check:?}");
        // The second child inherits stderr (plan R1-D5), so its own panic
        // message may appear there; the parent's exit code and stdout are
        // what must stay clean.
        let out = format!("{}{}", text(&check.stdout), text(&check.stderr));
        assert!(!text(&check.stdout).contains("panicked"), "{shown}");
        match check.status.code() {
            Some(1) => assert!(
                out.lines().any(|l| l.starts_with("PROBLEM")),
                "check printed no problem line: {shown}"
            ),
            Some(2) => assert!(out.contains("chonkfs: "), "{shown}"),
            _ => panic!("check ended abnormally: {shown}"),
        }
        println!("CHECK {name}: exit {}", check.status.code().unwrap());

        let squeeze = run(&["squeeze"]);
        let shown = format!("{name}: {squeeze:?}");
        assert_eq!(squeeze.status.code(), Some(2), "{shown}");
        let err = text(&squeeze.stderr);
        assert!(!err.contains("panicked"), "{shown}");
        assert!(
            err.contains("damaged") || err.contains("can't open") || err.contains("crafted"),
            "squeeze gave no refusal: {shown}"
        );

        assert!(
            fs::read(&img).unwrap() == bytes,
            "{name}: the replay changed the image"
        );
    }
}
