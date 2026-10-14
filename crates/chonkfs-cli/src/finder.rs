//! `chonkfs finder install | uninstall | status`: the DiskArbitration probe
//! bundle that lets Finder list chonkfs volumes (plan D3–D5, D11).
//!
//! Install and uninstall write to `/Library/Filesystems` and need root; run
//! without it they change nothing and print the exact `sudo` command (sudo's
//! `secure_path` won't find `~/.cargo/bin` or `target/` by name). They touch
//! no `$HOME` path: under sudo, `HOME` may still be the user's.

mod bundle;

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use chonkfs_finder::{BUNDLE_DIR, BUNDLE_VERSION, PROBE_FILE};

pub(crate) use bundle::BundleState;

/// Where DiskArbitration looks for third-party file system bundles.
const FILESYSTEMS: &str = "/Library/Filesystems";
/// Owner of an installed bundle (root:wheel).
const ROOT: (u32, u32) = (0, 0);

/// The state of the installed bundle.
pub(crate) fn bundle_state() -> BundleState {
    #[cfg(target_os = "macos")]
    {
        bundle::state_at(Path::new(FILESYSTEMS), ROOT.0)
    }
    #[cfg(not(target_os = "macos"))]
    {
        BundleState::Unsupported
    }
}

fn bundle_path() -> PathBuf {
    Path::new(FILESYSTEMS).join(BUNDLE_DIR)
}

/// This executable, resolved, for the `sudo` lines we print.
fn own_exe() -> Result<PathBuf> {
    std::env::current_exe()
        .and_then(|p| p.canonicalize())
        .context("can't find own executable")
}

/// `chonkfs finder <command>` with our full path, quoted for a shell.
fn sudo_line(exe: &Path, command: &str) -> String {
    format!(
        "sudo {} finder {command}",
        shell_quote(&exe.to_string_lossy())
    )
}

fn shell_quote(s: &str) -> String {
    let plain = !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/._-+,:@".contains(&b));
    if plain {
        s.to_owned()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

/// Exit status 2 and the `sudo` line unless we run as root.
fn require_root(exe: &Path, command: &str, what: &str) -> Option<u8> {
    if rustix::process::geteuid().is_root() {
        return None;
    }
    eprintln!(
        "chonkfs: {what} changes {FILESYSTEMS} and needs administrator rights; run:\n  {}",
        sudo_line(exe, command)
    );
    Some(2)
}

fn require_macos() -> Result<()> {
    if !cfg!(target_os = "macos") {
        bail!("Finder support is for macOS only");
    }
    Ok(())
}

/// `chonkfs finder install`.
pub(crate) fn install() -> Result<u8> {
    require_macos()?;
    let exe = own_exe()?;
    if let Some(code) = require_root(&exe, "install", "installing Finder support") {
        return Ok(code);
    }
    let probe = exe.with_file_name(PROBE_FILE);
    if !probe.is_file() {
        bail!(
            "{} is missing; build it next to chonkfs with `cargo build --workspace`",
            probe.display()
        );
    }
    crate::step!("installing Finder support into {}", bundle_path().display());
    bundle::install_into(Path::new(FILESYSTEMS), &probe, ROOT)?;
    crate::out!(
        "installed {}: new mounts are listed in Finder; volumes mounted before stay hidden \
         until remounted",
        bundle_path().display()
    );
    Ok(0)
}

/// `chonkfs finder uninstall`.
pub(crate) fn uninstall() -> Result<u8> {
    require_macos()?;
    let exe = own_exe()?;
    if let Some(code) = require_root(&exe, "uninstall", "removing Finder support") {
        return Ok(code);
    }
    match bundle::uninstall_from(Path::new(FILESYSTEMS))? {
        bundle::Removed::Nothing => crate::out!("Finder support is not installed"),
        bundle::Removed::Link => crate::out!(
            "removed the symbolic link {} (its target is untouched)",
            bundle_path().display()
        ),
        bundle::Removed::Bundle => crate::out!(
            "removed {}: new mounts aren't listed in Finder; mounted volumes stay listed until \
             ejected",
            bundle_path().display()
        ),
    }
    Ok(0)
}

/// `chonkfs finder status`: exit 0 iff the bundle is current.
pub(crate) fn status() -> Result<u8> {
    let state = bundle_state();
    let exe = own_exe()?;
    let install = sudo_line(&exe, "install");
    let (summary, mounts, fix): (String, &str, Option<String>) = match &state {
        BundleState::Current => (
            "installed".into(),
            "listed in Finder (mount with --no-finder to opt out)",
            None,
        ),
        BundleState::Missing => (
            "not installed".into(),
            "not listed in Finder (Go → Computer still shows them)",
            Some(install),
        ),
        BundleState::Outdated(why) => (
            format!("outdated: {why}"),
            "not listed in Finder until it is reinstalled",
            Some(install),
        ),
        BundleState::Unsafe(why) => (
            format!("unsafe, not relied on: {why}"),
            "not listed in Finder",
            Some(format!("{install} (replaces it)")),
        ),
        BundleState::Unsupported => ("unsupported: macOS only".into(), "never listed", None),
    };
    crate::out!("finder    {summary}");
    if state != BundleState::Unsupported {
        crate::out!("bundle    {}", bundle_path().display());
        let installed = match state {
            BundleState::Current | BundleState::Outdated(_) => installed_version(),
            _ => None,
        };
        crate::out!(
            "version   installed {}, expected {BUNDLE_VERSION}",
            installed.as_deref().unwrap_or("-")
        );
    }
    crate::out!("mounts    new mounts are {mounts}");
    if let Some(fix) = fix {
        crate::out!("fix       {fix}");
    }
    Ok(u8::from(state != BundleState::Current))
}

/// The installed bundle's version; read only after its parts were checked
/// not to be symbolic links.
fn installed_version() -> Option<String> {
    bundle::installed_version_in(Path::new(FILESYSTEMS))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sudo_lines_quote_odd_paths() {
        assert_eq!(
            sudo_line(Path::new("/a/target/debug/chonkfs"), "install"),
            "sudo /a/target/debug/chonkfs finder install"
        );
        assert_eq!(
            sudo_line(Path::new("/Users/x y/it's/chonkfs"), "uninstall"),
            r"sudo '/Users/x y/it'\''s/chonkfs' finder uninstall"
        );
    }
}
