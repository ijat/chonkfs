//! The built probe answers "not recognised" silently to inputs whose answer is
//! known: no arguments, `-k`, and `disk0`, which is never a macFUSE source.

use std::process::Command;

fn run(args: &[&str]) -> std::io::Result<std::process::Output> {
    Command::new(env!("CARGO_BIN_EXE_chonkfs-finder-probe"))
        .args(args)
        .output()
}

#[test]
fn known_negatives_exit_254_without_output() -> std::io::Result<()> {
    for args in [
        &[][..],
        &["-p", "disk0", "removable", "readonly"],
        &["-k", "disk0"],
    ] {
        let out = run(args)?;
        assert_eq!(out.status.code(), Some(254), "{args:?}");
        assert!(out.stdout.is_empty(), "{args:?} stdout: {:?}", out.stdout);
        assert!(out.stderr.is_empty(), "{args:?} stderr: {:?}", out.stderr);
    }
    Ok(())
}
