//! Keeps operating-system specifics out of command logic (plan D11, C1).
//!
//! The command layer (`chonkfs-cli`) and the crates under it that run on every
//! OS (`chonkfs-registry`, `chonkfs-store`, `chonkfs-core`) keep what differs
//! per OS in `platform` modules. This test scans the production part of every
//! other source file of those crates (everything before its test module) and
//! fails on `cfg` tests of the target OS or vendor and on OS paths and tools.
//! It runs in every `cargo test --workspace`, on every OS.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs;
use std::path::{Path, PathBuf};

/// Crates whose sources are scanned.
const CRATES: [&str; 4] = [
    "chonkfs-cli",
    "chonkfs-registry",
    "chonkfs-store",
    "chonkfs-core",
];

/// Text that marks an OS specific outside a `platform` module: OS names,
/// OS paths and tools, the OS-only APIs (`rustix`, `std::os::unix`/`windows`,
/// the Win32 crates) and the environment variable a system keeps its state
/// under. A `cfg` on `unix` or `windows` is an OS test like `target_os`.
const FORBIDDEN: [&str; 17] = [
    "target_os",
    "target_vendor",
    "/sbin/",
    "/Volumes",
    "Library/",
    "fusermount",
    "diskutil",
    "rustix",
    "std::os::unix",
    "std::os::windows",
    "cfg(unix)",
    "cfg(windows)",
    "cfg(not(unix))",
    "cfg(not(windows))",
    "windows_sys",
    "chonkfs_win32",
    "LOCALAPPDATA",
];

/// The patterns a `platform` file is known to contain somewhere: proof that
/// the scan below can see them.
const KNOWN_POSITIVES: [&str; 3] = ["target_os", "target_vendor", "cfg(windows)"];

fn workspace_crates() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_owned()
}

/// Every `.rs` file under `dir`, recursively, sorted.
fn rust_files(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut pending = vec![dir.to_owned()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display())) {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|e| e == "rs") {
                found.push(path);
            }
        }
    }
    found.sort();
    found
}

/// Whether `path` is a `platform` module: `platform.rs`, or a file under a
/// `platform` directory.
fn is_platform(path: &Path) -> bool {
    path.file_name().is_some_and(|n| n == "platform.rs")
        || path
            .components()
            .any(|c| c.as_os_str() == "platform" && path.extension().is_some())
}

/// The lines of `source` before its test module: the first `#[cfg(test)]`
/// that introduces a `mod` (attributes in between allowed). (A `#[cfg(test)]` on anything else doesn't end the
/// scan, so a test-only helper in the middle can't hide the rest.)
fn production_lines(source: &str) -> Vec<(usize, &str)> {
    let lines: Vec<&str> = source.lines().collect();
    let end = (0..lines.len())
        .find(|&i| {
            lines[i].trim() == "#[cfg(test)]"
                && lines[i + 1..]
                    .iter()
                    .find(|l| !l.trim().is_empty() && !l.trim_start().starts_with("#["))
                    .is_some_and(|l| l.trim_start().starts_with("mod "))
        })
        .unwrap_or(lines.len());
    lines[..end]
        .iter()
        .enumerate()
        .map(|(i, l)| (i + 1, *l))
        .collect()
}

fn hits(source: &str) -> Vec<(usize, String)> {
    production_lines(source)
        .into_iter()
        .filter(|(_, line)| FORBIDDEN.iter().any(|p| line.contains(p)))
        .map(|(n, line)| (n, line.trim().to_owned()))
        .collect()
}

#[test]
fn the_scan_finds_what_it_looks_for() {
    // The instrument, on text whose answer is known.
    let source = "fn a() {}\n#[cfg(test)]\nfn helper() {}\n// /Volumes\n#[cfg(test)]\nmod tests {\n    // target_os\n}\n";
    assert_eq!(hits(source), [(4, "// /Volumes".to_owned())]);
    // Each token this scan was widened with, in the form it takes in code.
    for (line, token) in [
        ("use rustix::fs;", "rustix"),
        ("use std::os::unix::fs::MetadataExt;", "std::os::unix"),
        (
            "use std::os::windows::process::CommandExt;",
            "std::os::windows",
        ),
        ("#[cfg(unix)]", "cfg(unix)"),
        ("#[cfg(windows)]", "cfg(windows)"),
        ("#[cfg(not(unix))]", "cfg(not(unix))"),
        ("#[cfg(not(windows))]", "cfg(not(windows))"),
        ("use windows_sys::Win32::Foundation;", "windows_sys"),
        ("chonkfs_win32::StopEvent::create(1)", "chonkfs_win32"),
        ("std::env::var_os(\"LOCALAPPDATA\")", "LOCALAPPDATA"),
    ] {
        assert!(FORBIDDEN.contains(&token), "{token} is not scanned for");
        assert_eq!(hits(line).len(), 1, "{line} was not found");
    }
    assert_eq!(production_lines("x\ny\n").len(), 2);
    assert!(is_platform(Path::new("src/platform.rs")));
    assert!(is_platform(Path::new("src/platform/linux.rs")));
    assert!(!is_platform(Path::new("src/mount.rs")));
    assert!(!is_platform(Path::new("src/platform_notes.rs")));
}

#[test]
fn only_platform_modules_know_the_operating_system() {
    let mut problems = Vec::new();
    for name in CRATES {
        let src = workspace_crates().join(name).join("src");
        let files = rust_files(&src);
        let (platform, other): (Vec<_>, Vec<_>) = files.iter().partition(|p| is_platform(p));
        assert!(!other.is_empty(), "{name}: found no source files to scan");
        // Crates with a platform module must show the scan its known positive.
        if !platform.is_empty() {
            let text: String = platform
                .iter()
                .map(|p| fs::read_to_string(p).unwrap())
                .collect();
            assert!(
                KNOWN_POSITIVES.iter().any(|p| text.contains(p)),
                "{name}: its platform module names no target_os or target_vendor, so the \
                 scan can't be trusted"
            );
        }
        for path in other {
            let source = fs::read_to_string(path).unwrap();
            for (line, text) in hits(&source) {
                let rel = path.strip_prefix(workspace_crates()).unwrap();
                problems.push(format!("{}:{line}: {text}", rel.display()));
            }
        }
    }
    assert!(
        problems.is_empty(),
        "OS specifics outside a platform module (move them into `platform`):\n{}",
        problems.join("\n")
    );
}

#[test]
fn the_crates_with_os_specifics_have_a_platform_module_with_a_windows_arm() {
    for name in ["chonkfs-cli", "chonkfs-registry", "chonkfs-store"] {
        let src = workspace_crates().join(name).join("src");
        let platform: Vec<_> = rust_files(&src)
            .into_iter()
            .filter(|p| is_platform(p))
            .collect();
        assert!(!platform.is_empty(), "{name} has no platform module");
        let text: String = platform
            .iter()
            .map(|p| fs::read_to_string(p).unwrap())
            .collect();
        assert!(
            text.contains("cfg(windows)") || text.contains("target_os = \"windows\""),
            "{name}: its platform module names no Windows arm, so Windows would fall into \
             another system's"
        );
    }
}
