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
const CRATES: [&str; 5] = [
    "chonkfs-cli",
    "chonkfs-keystore",
    "chonkfs-registry",
    "chonkfs-store",
    "chonkfs-core",
];

/// Text that marks an OS specific outside a `platform` module: OS names,
/// OS paths and tools, the OS-only APIs (`rustix`, `std::os::unix`/`windows`,
/// the Win32 crates) and the environment variable a system keeps its state
/// under. A `cfg` on `unix` or `windows` is an OS test like `target_os`; those
/// are found by [`cfg_os_hits`], not by text.
const FORBIDDEN: [&str; 13] = [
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
    "windows_sys",
    "chonkfs_win32",
    "LOCALAPPDATA",
];

/// The words that make a `cfg` an OS test when they appear in it outside a
/// string: the `unix` and `windows` families and `target_family`.
const CFG_OS_WORDS: [&str; 3] = ["unix", "windows", "target_family"];

/// The patterns a `platform` file is known to contain somewhere: proof that
/// the scan below can see them.
const KNOWN_POSITIVES: [&str; 3] = ["target_os", "target_vendor", "cfg(windows)"];

/// Text that marks an OS specific in the App's shared modules (`apps/desktop`):
/// OS names, the OS-only std modules, the Win32 crates (`windows_sys` and the
/// repo's `chonkfs_win32`), and the toolkit's and the Objective-C bindings' OS
/// layers. The App reaches the OS through its one `platform` module (plan M2
/// D1, plan M3 D1).
const APP_FORBIDDEN: [&str; 9] = [
    "target_os",
    "target_vendor",
    "std::os::unix",
    "std::os::windows",
    "windows_sys",
    "chonkfs_win32",
    "winit::platform",
    "objc2",
    "block2",
];

/// What the App's crate roots (`lib.rs`, `main.rs`) may name: they choose which
/// modules build and which `main` runs, so `cfg` OS words and the OS names in
/// those `cfg`s are theirs. The API tokens are not.
const APP_ROOT_ALLOWED: [&str; 2] = ["target_os", "target_vendor"];

/// The patterns the App's platform files are known to contain somewhere.
const APP_KNOWN_POSITIVES: [&str; 3] = ["objc2", "std::os::unix", "target_os"];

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

/// `text` with the contents of its string literals blanked, so a word inside
/// a string (`feature = "windows"`) is not read as a `cfg` word.
fn without_strings(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let (mut in_string, mut escaped) = (false, false);
    for (i, &c) in chars.iter().enumerate() {
        if in_string {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
            out.push(if c == '\n' { '\n' } else { ' ' });
        } else {
            // A quote in a character literal (`'"'`) opens no string.
            let char_literal =
                c == '"' && i > 0 && chars[i - 1] == '\'' && chars.get(i + 1) == Some(&'\'');
            in_string = c == '"' && !char_literal;
            out.push(c);
        }
    }
    out
}

/// The 1-based lines of `text` where a `cfg(..)`, `cfg!(..)` or `cfg_attr(..)`
/// names `unix`, `windows` or `target_family` anywhere inside its parentheses
/// (so `all(..)`, `any(..)` and `not(..)` are looked into, and a condition that
/// runs over several lines is read whole).
fn cfg_os_hits(text: &str) -> Vec<usize> {
    let text = without_strings(text);
    let bytes = text.as_bytes();
    let is_ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(at) = text[from..].find("cfg") {
        let start = from + at;
        from = start + 3;
        if start > 0 && is_ident(bytes[start - 1]) {
            continue;
        }
        let mut open = from;
        if text[open..].starts_with("_attr") {
            open += "_attr".len();
        }
        if text[open..].starts_with('!') {
            open += 1;
        }
        if !text[open..].starts_with('(') {
            continue;
        }
        let mut depth = 0usize;
        let mut end = text.len();
        for (i, b) in bytes.iter().enumerate().skip(open) {
            match b {
                b'(' => depth += 1,
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        end = i;
                        break;
                    }
                }
                _ => {}
            }
        }
        let words = text[open..end].split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'));
        if words.into_iter().any(|w| CFG_OS_WORDS.contains(&w)) {
            found.push(text[..start].matches('\n').count() + 1);
        }
    }
    found
}

/// The production lines of `source` that name a `forbidden` text or, when
/// `cfg_words` is set, a `cfg` OS word.
fn scan(source: &str, forbidden: &[&str], cfg_words: bool) -> Vec<(usize, String)> {
    let production = production_lines(source);
    let text: Vec<&str> = production.iter().map(|(_, l)| *l).collect();
    let cfg_lines = if cfg_words {
        cfg_os_hits(&text.join("\n"))
    } else {
        Vec::new()
    };
    production
        .into_iter()
        .filter(|(n, line)| cfg_lines.contains(n) || forbidden.iter().any(|p| line.contains(p)))
        .map(|(n, line)| (n, line.trim().to_owned()))
        .collect()
}

fn hits(source: &str) -> Vec<(usize, String)> {
    scan(source, &FORBIDDEN, true)
}

/// [`hits`] for the App: a crate root only has to keep the API tokens out.
fn app_hits(source: &str, root: bool) -> Vec<(usize, String)> {
    if root {
        let forbidden: Vec<&str> = APP_FORBIDDEN
            .into_iter()
            .filter(|p| !APP_ROOT_ALLOWED.contains(p))
            .collect();
        scan(source, &forbidden, false)
    } else {
        scan(source, &APP_FORBIDDEN, true)
    }
}

/// The App's source files, split into platform files, crate roots and the rest.
fn app_files() -> (Vec<PathBuf>, Vec<PathBuf>, Vec<PathBuf>) {
    let src = workspace_crates()
        .parent()
        .unwrap()
        .join("apps")
        .join("desktop")
        .join("src");
    let mut platform = Vec::new();
    let mut roots = Vec::new();
    let mut other = Vec::new();
    for path in rust_files(&src) {
        if is_platform(&path) {
            platform.push(path);
        } else if path.parent() == Some(src.as_path())
            && path
                .file_name()
                .is_some_and(|n| n == "lib.rs" || n == "main.rs")
        {
            roots.push(path);
        } else {
            other.push(path);
        }
    }
    (platform, roots, other)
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
        ("use windows_sys::Win32::Foundation;", "windows_sys"),
        ("chonkfs_win32::StopEvent::create(1)", "chonkfs_win32"),
        ("std::env::var_os(\"LOCALAPPDATA\")", "LOCALAPPDATA"),
    ] {
        assert!(FORBIDDEN.contains(&token), "{token} is not scanned for");
        assert_eq!(hits(line).len(), 1, "{line} was not found");
    }
    // Each form of a `cfg` on the OS family: found.
    for line in [
        "#[cfg(unix)]",
        "#[cfg(windows)]",
        "#[cfg(not(unix))]",
        "#[cfg(not(windows))]",
        "if cfg!(windows) {",
        "if cfg!(unix) {",
        "#[cfg(all(unix, not(target_os = \"linux\")))]",
        "#[cfg(any(windows, test))]",
        "#[cfg(all(test, not(windows)))]",
        "#[cfg(target_family = \"windows\")]",
        "#[cfg_attr(unix, derive(Debug))]",
        "#[cfg_attr(not(windows), allow(dead_code))]",
        "#[cfg(all(\n    feature = \"x\",\n    unix\n))]",
    ] {
        assert_eq!(hits(line).len(), 1, "{line} was not found");
    }
    // Text that merely looks like one: not found.
    for line in [
        "#[cfg(test)]",
        "#[cfg(all(feature = \"windows\", not(test)))]",
        "#[cfg(debug_assertions)]",
        "if cfg!(debug_assertions) {",
        "fn my_cfg(unix: bool) {}",
        "let windows = cfg(1);",
        "// the unix and windows arms",
        "let q = '\"'; #[cfg(test)] let w = 1;",
    ] {
        assert!(hits(line).is_empty(), "{line} was found");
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
    for name in [
        "chonkfs-cli",
        "chonkfs-keystore",
        "chonkfs-registry",
        "chonkfs-store",
    ] {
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

#[test]
fn the_app_scan_finds_what_it_looks_for() {
    // Each token, in the form it takes in code, is found in a shared module.
    for (line, token) in [
        ("use std::os::unix::fs::PermissionsExt;", "std::os::unix"),
        ("use std::os::windows::io::AsRawHandle;", "std::os::windows"),
        ("use windows_sys::Win32::Foundation;", "windows_sys"),
        ("chonkfs_win32::StopEvent::create(1)", "chonkfs_win32"),
        (
            "use winit::platform::macos::EventLoopBuilderExtMacOS;",
            "winit::platform",
        ),
        ("use objc2_app_kit::NSApplication;", "objc2"),
        ("use block2::RcBlock;", "block2"),
        ("#[cfg(target_os = \"macos\")]", "target_os"),
        ("#[cfg(target_vendor = \"apple\")]", "target_vendor"),
    ] {
        assert!(APP_FORBIDDEN.contains(&token), "{token} is not scanned for");
        assert_eq!(app_hits(line, false).len(), 1, "{line} was not found");
    }
    assert_eq!(app_hits("#[cfg(unix)]", false).len(), 1);
    assert_eq!(app_hits("#[cfg(not(windows))]", false).len(), 1);
    // A crate root may carry the OS cfgs, not the API tokens.
    for line in ["#[cfg(unix)]", "#[cfg(target_os = \"macos\")]"] {
        assert!(
            app_hits(line, true).is_empty(),
            "{line} was found in a root"
        );
    }
    for line in [
        "use objc2::rc::Retained;",
        "use std::os::unix::fs::MetadataExt;",
    ] {
        assert_eq!(
            app_hits(line, true).len(),
            1,
            "{line} was not found in a root"
        );
    }
    // The test module is not scanned.
    assert!(
        app_hits(
            "fn a() {}\n#[cfg(test)]\nmod tests {\n    use std::os::unix::fs::MetadataExt;\n}\n",
            false
        )
        .is_empty()
    );
}

#[test]
fn the_apps_platform_module_has_an_arm_for_each_os_family() {
    // Each OS family has its own file and the module names the Windows arm, so
    // no OS falls into another's (the same rule as the crates above).
    let (platform, _, _) = app_files();
    let text_of = |name: &str| {
        let file = platform
            .iter()
            .find(|p| p.file_name().is_some_and(|n| n == name))
            .unwrap_or_else(|| panic!("the App's platform module has no {name}"));
        fs::read_to_string(file).unwrap()
    };
    for arm in ["unix.rs", "macos.rs", "windows.rs"] {
        assert!(!text_of(arm).trim().is_empty(), "{arm} is empty");
    }
    let module = text_of("mod.rs");
    assert!(
        module.contains("cfg(windows)") || module.contains("target_os = \"windows\""),
        "the App's platform module names no Windows arm, so Windows would fall into another \
         system's"
    );
}

#[test]
fn only_the_apps_platform_module_knows_the_operating_system() {
    let (platform, roots, other) = app_files();
    assert!(
        !roots.is_empty() && !other.is_empty(),
        "found no App sources to scan"
    );
    // The scan must be able to see what the platform files hold.
    let text: String = platform
        .iter()
        .map(|p| fs::read_to_string(p).unwrap())
        .collect();
    assert!(
        APP_KNOWN_POSITIVES.iter().all(|p| text.contains(p)),
        "the App's platform files don't name {APP_KNOWN_POSITIVES:?}, so the scan can't be trusted"
    );
    let root = workspace_crates().parent().unwrap().to_owned();
    let mut problems = Vec::new();
    for (files, is_root) in [(&roots, true), (&other, false)] {
        for path in files {
            let source = fs::read_to_string(path).unwrap();
            for (line, text) in app_hits(&source, is_root) {
                let rel = path.strip_prefix(&root).unwrap();
                problems.push(format!("{}:{line}: {text}", rel.display()));
            }
        }
    }
    assert!(
        problems.is_empty(),
        "OS specifics outside the App's platform module (move them into `platform`):\n{}",
        problems.join("\n")
    );
}
