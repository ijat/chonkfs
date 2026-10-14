//! `chonkfs-finder-probe`: the DiskArbitration probe of the chonkfs Finder
//! bundle.
//!
//! DA runs it as root with `-p <diskN> removable readonly` for every blank
//! 4 KiB whole disk and reads its stdout (the volume name) only after it
//! exits. So it prints nothing, reads no environment and no path, and answers
//! only through its exit status: 255 (recognised) or 254 (not recognised).

use std::ffi::OsString;

use chonkfs_finder::probe;

fn main() {
    let args: Vec<OsString> = std::env::args_os().collect();
    std::process::exit(probe::exit_code(decide(&args)));
}

#[cfg(target_os = "macos")]
fn decide(args: &[OsString]) -> probe::Verdict {
    match probe::mounts() {
        Ok(mounts) => probe::verdict(args, &mounts),
        // Can't see the mount list: never recognise on a guess.
        Err(_) => probe::Verdict::Unrecognized,
    }
}

/// Only macOS has DiskArbitration; anywhere else nothing is recognised.
#[cfg(not(target_os = "macos"))]
fn decide(_args: &[OsString]) -> probe::Verdict {
    probe::Verdict::Unrecognized
}
