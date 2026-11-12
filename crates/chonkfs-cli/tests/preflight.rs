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

use chonkfs_core::testing::credit_chain;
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

/// S7 at the shape it was found in: an image of rows written in advance, each
/// cell's pack meant to pay for the next, offered to the real binary as a file.
/// The preflight passes it, as it counts unreadable units and refuses none
/// (they are what a damaged image has too), and `squeeze` went 6,897,664 ->
/// 289,316,864 B on 256 cells in 3 s. It may spend the real pack the chain
/// starts on, and no more.
#[test]
fn a_chain_of_packs_paying_for_each_other_stops_at_the_first_link() {
    let env = Env::new();
    let img = env.dir().join("chain.chonk");
    let cells = 32;
    fs::write(&img, credit_chain(cells).disk.image()).unwrap();
    let size = || fs::metadata(&img).unwrap().len();
    let before = size();

    let mut pre = env.command();
    pre.env("CHONKFS_PREFLIGHT_TIMEOUT", DEADLINE_SECS)
        .args(["__preflight", "--rehearse"])
        .arg(&img);
    let pre = common::run_for(&mut pre, LIMIT);
    assert_eq!(pre.status.code(), Some(0), "{}", stage(&pre));

    let squeezed = env.chonkfs_for(&["squeeze".as_ref(), img.as_os_str()], LIMIT);
    assert!(squeezed.status.success(), "{squeezed:?}");
    let out = text(&squeezed.stdout);
    assert!(out.contains(" in 1 packs "), "{out}");
    assert!(out.contains("left      1 units as they are"), "{out}");
    let grew = size() - before;
    assert!(grew < 2 << 20, "the image grew {grew} B: {out}");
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
    assert_eq!(files.len(), 65, "the parked volume repros: {files:?}");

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

        // `info` reads the image like `check` does, in a child of its own: it
        // may show it (0), report what crashed the child (1) or refuse (2),
        // and never end abnormally itself.
        let info = run(&["info", "--"]);
        let shown = format!("{name}: {info:?}");
        assert!(!text(&info.stdout).contains("panicked"), "{shown}");
        match info.status.code() {
            Some(0) => {}
            Some(1) => assert!(
                text(&info.stdout).lines().any(|l| l.starts_with("PROBLEM")),
                "info printed no problem line: {shown}"
            ),
            Some(2) => assert!(text(&info.stderr).contains("chonkfs: "), "{shown}"),
            _ => panic!("info ended abnormally: {shown}"),
        }
        println!("INFO {name}: exit {}", info.status.code().unwrap());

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

/// `scrub` on every parked `volume` repro: it must refuse with exit 2 (never
/// a panic of its own, exit 101 or a signal), say so as a problem line or an
/// error, and leave the image as it found it. Prints one `SCRUB <file>: exit
/// <n>` line per repro (`--nocapture`).
#[test]
fn scrub_ends_normally_on_every_parked_volume_repro_and_changes_nothing() {
    let env = Env::new();
    let mut files: Vec<_> = fs::read_dir(common::parked_dir())
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.is_file())
        .collect();
    files.sort();
    for repro in files {
        let name = repro.file_name().unwrap().to_string_lossy().into_owned();
        let (img, bytes) = env.parked_image(&name);
        for dry in [false, true] {
            let mut cmd = env.command();
            cmd.env("CHONKFS_PREFLIGHT_TIMEOUT", DEADLINE_SECS)
                .arg("scrub")
                .args(dry.then_some("--dry-run"))
                .arg(&img);
            let o = common::run_for(&mut cmd, LIMIT);
            let shown = format!("{name} (dry run {dry}): {o:?}");
            println!("SCRUB {name} dry={dry}: exit {:?}", o.status.code());
            assert_eq!(o.status.code(), Some(2), "scrub: {shown}");
            assert!(!text(&o.stdout).contains("panicked"), "{shown}");
            let said = format!("{}{}", text(&o.stdout), text(&o.stderr));
            assert!(
                said.contains("PROBLEM") || said.contains("chonkfs: "),
                "scrub said nothing about it: {shown}"
            );
            // A dry run writes nothing, so no line of it may say otherwise
            // (review F4: a phase-1 crash once printed "may have been
            // written" under --dry-run).
            if dry {
                let out = text(&o.stdout);
                assert!(!out.contains("may have been written"), "{shown}");
                assert!(!out.contains("repairs already written"), "{shown}");
                if out.contains("stopped abnormally") {
                    assert!(out.contains("nothing was written"), "{shown}");
                }
            }
            assert!(
                fs::read(&img).unwrap() == bytes,
                "{name}: the scrub changed the image (dry run {dry})"
            );
        }
    }
}
