//! `chonkfs finder install | uninstall | status`: the DiskArbitration probe
//! bundle that lets Finder list chonkfs volumes (plan D3–D5, D11), and the
//! decision whether a mount asks to be listed (D6, D7).
//!
//! Install and uninstall write to `/Library/Filesystems` and need root; run
//! without it they change nothing and print the exact `sudo` command (sudo's
//! `secure_path` won't find `~/.cargo/bin` or `target/` by name). They touch
//! no `$HOME` path: under sudo, `HOME` may still be the user's.

mod bundle;
mod markers;

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use chonkfs_finder::{BUNDLE_DIR, BUNDLE_VERSION, PROBE_FILE};
use chonkfs_vfs::{Ctx, Filesystem};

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

/// Whether a mount asks to be listed in Finder (macFUSE `-o local`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FinderMode {
    /// Mount with `local`: Finder lists the volume.
    Listed,
    /// Mount without `local`, for this reason.
    NotListed(NotListed),
    /// Not macOS: no Finder, nothing to say.
    Unsupported,
}

/// Why a mount isn't listed in Finder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NotListed {
    /// `--no-finder`.
    OptedOut,
    /// No bundle installed.
    NotInstalled,
    /// The bundle isn't the one this chonkfs installs.
    Outdated(String),
    /// The bundle can't be relied on.
    Unsafe(String),
    /// Read-only, and the image has no `.metadata_never_index`, so Spotlight
    /// would index it (and nothing can be written to stop that).
    ReadOnlyUnmarked,
}

impl FinderMode {
    /// Whether to mount with `local`.
    pub(crate) fn local(&self) -> bool {
        *self == Self::Listed
    }

    /// The `finder` line of a mount's description; `None` where Finder
    /// support doesn't exist.
    pub(crate) fn line(&self) -> Option<String> {
        let install = || {
            own_exe().map_or_else(
                |_| "sudo chonkfs finder install".to_owned(),
                |exe| sudo_line(&exe, "install"),
            )
        };
        let text = match self {
            Self::Unsupported => return None,
            Self::Listed => "listed in Finder (Spotlight and fseventsd stay off it)".to_owned(),
            Self::NotListed(NotListed::OptedOut) => "not listed (--no-finder)".to_owned(),
            Self::NotListed(NotListed::NotInstalled) => format!(
                "not listed: Finder support isn't installed (install it with: {})",
                install()
            ),
            Self::NotListed(NotListed::Outdated(why)) => format!(
                "not listed: Finder support is outdated ({why}); reinstall it with: {}",
                install()
            ),
            Self::NotListed(NotListed::Unsafe(why)) => format!(
                "not listed: the Finder bundle can't be relied on ({why}); see chonkfs finder status"
            ),
            Self::NotListed(NotListed::ReadOnlyUnmarked) => {
                "not listed: read-only, and the image has no .metadata_never_index yet (mount it \
                 writable once to add it)"
                    .to_owned()
            }
        };
        Some(text.replace('\n', " "))
    }
}

/// Decides how to mount `volume` (opened, not yet served) and, for a
/// writable listed mount, creates the root markers first (invariant
/// I-LOCAL: `local` only with a current bundle, and a writable volume served
/// with `local` has both markers before its first request).
pub(crate) fn mode_for(
    volume: &dyn Filesystem,
    opted_out: bool,
    read_only: bool,
) -> Result<FinderMode> {
    let ctx = Ctx {
        uid: rustix::process::geteuid().as_raw(),
        gid: rustix::process::getegid().as_raw(),
        pid: rustix::process::getpid()
            .as_raw_nonzero()
            .get()
            .unsigned_abs(),
    };
    decide(bundle_state(), opted_out, read_only, volume, &ctx)
}

/// [`mode_for`] with the bundle state and caller given.
fn decide(
    state: BundleState,
    opted_out: bool,
    read_only: bool,
    volume: &dyn Filesystem,
    ctx: &Ctx,
) -> Result<FinderMode> {
    let not = |why| Ok(FinderMode::NotListed(why));
    if state == BundleState::Unsupported {
        return Ok(FinderMode::Unsupported);
    }
    if opted_out {
        return not(NotListed::OptedOut);
    }
    match state {
        BundleState::Current => {}
        BundleState::Missing => return not(NotListed::NotInstalled),
        BundleState::Outdated(why) => return not(NotListed::Outdated(why)),
        BundleState::Unsafe(why) => return not(NotListed::Unsafe(why)),
        BundleState::Unsupported => return Ok(FinderMode::Unsupported),
    }
    if read_only {
        return if markers::present(volume)? {
            Ok(FinderMode::Listed)
        } else {
            not(NotListed::ReadOnlyUnmarked)
        };
    }
    markers::ensure(volume, ctx)?;
    Ok(FinderMode::Listed)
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
    use chonkfs_core::testing::fixture;
    use chonkfs_vfs::Ino;

    use super::*;

    fn ctx() -> Ctx {
        Ctx {
            uid: 501,
            gid: 20,
            pid: 0,
        }
    }

    fn has_markers(fs: &dyn Filesystem) -> bool {
        [markers::NEVER_INDEX, markers::FSEVENTSD]
            .iter()
            .any(|name| match fs.lookup(Ino::ROOT, name) {
                Ok(e) => {
                    fs.forget(e.attr.ino, 1);
                    true
                }
                Err(_) => false,
            })
    }

    /// Every combination of bundle state, opt-out and read-only, on a fresh
    /// volume: the mode, and whether markers were created.
    #[test]
    fn decision_table() -> Result<()> {
        let states = [
            BundleState::Current,
            BundleState::Missing,
            BundleState::Outdated("old".into()),
            BundleState::Unsafe("link".into()),
            BundleState::Unsupported,
        ];
        for state in states {
            for opted_out in [false, true] {
                for read_only in [false, true] {
                    let f = fixture(false);
                    let mode = decide(state.clone(), opted_out, read_only, &f.vol, &ctx())?;
                    let want = match (&state, opted_out, read_only) {
                        (BundleState::Unsupported, _, _) => FinderMode::Unsupported,
                        (_, true, _) => FinderMode::NotListed(NotListed::OptedOut),
                        (BundleState::Missing, ..) => {
                            FinderMode::NotListed(NotListed::NotInstalled)
                        }
                        (BundleState::Outdated(w), ..) => {
                            FinderMode::NotListed(NotListed::Outdated(w.clone()))
                        }
                        (BundleState::Unsafe(w), ..) => {
                            FinderMode::NotListed(NotListed::Unsafe(w.clone()))
                        }
                        (BundleState::Current, false, true) => {
                            FinderMode::NotListed(NotListed::ReadOnlyUnmarked)
                        }
                        (BundleState::Current, false, false) => FinderMode::Listed,
                    };
                    let case = format!("{state:?} opted_out={opted_out} read_only={read_only}");
                    assert_eq!(mode, want, "{case}");
                    assert_eq!(has_markers(&f.vol), mode == FinderMode::Listed, "{case}");
                    assert_eq!(mode.local(), mode == FinderMode::Listed, "{case}");
                    assert_eq!(
                        mode.line().is_none(),
                        mode == FinderMode::Unsupported,
                        "{case}"
                    );
                }
            }
        }
        Ok(())
    }

    #[test]
    fn a_marked_read_only_volume_is_listed() -> Result<()> {
        let f = fixture(false);
        markers::ensure(&f.vol, &ctx())?;
        let mode = decide(BundleState::Current, false, true, &f.vol, &ctx())?;
        assert_eq!(mode, FinderMode::Listed);
        Ok(())
    }

    #[test]
    fn finder_lines_are_single_lines_with_a_fix() {
        let lines: Vec<String> = [
            FinderMode::Listed,
            FinderMode::NotListed(NotListed::OptedOut),
            FinderMode::NotListed(NotListed::NotInstalled),
            FinderMode::NotListed(NotListed::Outdated("a\nb".into())),
            FinderMode::NotListed(NotListed::Unsafe("x".into())),
            FinderMode::NotListed(NotListed::ReadOnlyUnmarked),
        ]
        .iter()
        .filter_map(FinderMode::line)
        .collect();
        assert_eq!(lines.len(), 6);
        assert!(lines.iter().all(|l| !l.contains('\n')), "{lines:?}");
        assert!(lines[0].starts_with("listed"));
        assert!(lines[1..].iter().all(|l| l.starts_with("not listed")));
        assert!(lines[2].contains("finder install") && lines[3].contains("finder install"));
    }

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
