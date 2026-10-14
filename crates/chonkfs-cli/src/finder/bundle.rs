//! The Finder bundle on disk: is it installed and safe to rely on, and the
//! root-run install and uninstall.
//!
//! Everything takes the Filesystems directory and the expected owner as
//! parameters, so tests run it in a temporary directory as the normal user;
//! only the command wrappers in [`super`] use `/Library/Filesystems` and root.
//!
//! Invariant I-ROOT: install and uninstall create, rename or delete only
//! `<dir>/chonkfs-finder.fs` and `<dir>/.chonkfs-finder.fs.{install,old,removing}-<pid>`.
//! No temporary name ends in `.fs` (DiskArbitration loads every `*.fs` entry
//! and runs its probe as root). Nothing is opened, created or chowned through
//! a symbolic link, and every mode is set explicitly (sudo keeps the user's
//! umask).

use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use chonkfs_finder::{BUNDLE_DIR, BUNDLE_ID, BUNDLE_VERSION, INFO_PLIST, PROBE_FILE};
use rustix::fs::OFlags;

/// Largest `Info.plist` read; ours is about 1.5 KiB.
const PLIST_LIMIT: u64 = 64 * 1024;
/// Largest probe binary copied; a debug build is well under 1 MiB.
const PROBE_LIMIT: u64 = 64 * 1024 * 1024;
/// Longest wait for the self-test run of the staged probe.
const SELF_TEST_TIMEOUT: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(20);

/// The prefixes of the temporary names install and uninstall use; each is
/// followed by a pid. They end in `.fs.<word>-`, never in `.fs`.
const INSTALL_PREFIX: &str = ".chonkfs-finder.fs.install-";
const OLD_PREFIX: &str = ".chonkfs-finder.fs.old-";
const REMOVING_PREFIX: &str = ".chonkfs-finder.fs.removing-";

/// Whether the bundle can be relied on (plan D5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BundleState {
    /// Nothing at the bundle path.
    Missing,
    /// Installed by this chonkfs version, owned by the expected owner, and
    /// writable by nobody else.
    Current,
    /// Installed, but not what this chonkfs installs (another version, or a
    /// part missing); a reinstall fixes it.
    Outdated(String),
    /// Something there that root code must not rely on: a symbolic link, a
    /// wrong owner, a part others can write.
    Unsafe(String),
    /// Not macOS: there is no DiskArbitration.
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    Unsupported,
}

/// What a bundle component must be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Dir,
    File,
}

/// The bundle's paths inside a Filesystems directory.
struct Layout {
    bundle: PathBuf,
    contents: PathBuf,
    plist: PathBuf,
    resources: PathBuf,
    probe: PathBuf,
}

impl Layout {
    fn under(root: &Path) -> Self {
        let contents = root.join("Contents");
        let resources = contents.join("Resources");
        Self {
            bundle: root.to_owned(),
            plist: contents.join("Info.plist"),
            probe: resources.join(PROBE_FILE),
            contents,
            resources,
        }
    }
}

fn install_name() -> String {
    format!("{INSTALL_PREFIX}{}", std::process::id())
}

fn old_name() -> String {
    format!("{OLD_PREFIX}{}", std::process::id())
}

fn removing_name() -> String {
    format!("{REMOVING_PREFIX}{}", std::process::id())
}

/// The state of the bundle in `dir`, whose parts must belong to `owner`.
pub(crate) fn state_at(dir: &Path, owner: u32) -> BundleState {
    let layout = Layout::under(&dir.join(BUNDLE_DIR));
    match fs::symlink_metadata(&layout.bundle) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return BundleState::Missing,
        Err(e) => return BundleState::Unsafe(format!("{}: {e}", layout.bundle.display())),
        Ok(_) => {}
    }
    let parts = [
        (dir, Kind::Dir),
        (layout.bundle.as_path(), Kind::Dir),
        (layout.contents.as_path(), Kind::Dir),
        (layout.plist.as_path(), Kind::File),
        (layout.resources.as_path(), Kind::Dir),
        (layout.probe.as_path(), Kind::File),
    ];
    for (path, kind) in parts {
        match fs::symlink_metadata(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return BundleState::Outdated(format!("{} is missing", path.display()));
            }
            Err(e) => return BundleState::Unsafe(format!("{}: {e}", path.display())),
            Ok(meta) => {
                if let Err(why) = check_component(path, &meta, kind, owner) {
                    return BundleState::Unsafe(why);
                }
            }
        }
    }
    match fs::symlink_metadata(&layout.probe) {
        Ok(meta) if meta.mode() & 0o111 != 0 => {}
        _ => {
            return BundleState::Outdated(format!("{} isn't executable", layout.probe.display()));
        }
    }
    match read_bounded(&layout.plist, PLIST_LIMIT) {
        Ok(Some(bytes)) if bytes == INFO_PLIST.as_bytes() => BundleState::Current,
        Ok(Some(bytes)) => BundleState::Outdated(match installed_version(&bytes) {
            Some(v) => format!("version {v} is installed, this chonkfs needs {BUNDLE_VERSION}"),
            None => "the installed Info.plist differs from this chonkfs's".into(),
        }),
        Ok(None) => BundleState::Outdated("the installed Info.plist is too large".into()),
        Err(e) => BundleState::Unsafe(format!("{}: {e}", layout.plist.display())),
    }
}

/// The `CFBundleVersion` of the bundle installed in `dir`, if readable and
/// plain.
pub(crate) fn installed_version_in(dir: &Path) -> Option<String> {
    let plist = Layout::under(&dir.join(BUNDLE_DIR)).plist;
    installed_version(&read_bounded(&plist, PLIST_LIMIT).ok()??)
}

/// The `CFBundleVersion` string of a plist, if it has a plain one.
fn installed_version(plist: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(plist).ok()?;
    let rest = text
        .split_once("<key>CFBundleVersion</key>")?
        .1
        .trim_start();
    let value = rest.strip_prefix("<string>")?.split_once("</string>")?.0;
    let plain = !value.is_empty()
        && value.len() <= 32
        && value.chars().all(|c| c.is_ascii_alphanumeric() || c == '.');
    plain.then(|| value.to_owned())
}

/// `Ok` if `meta` (from `lstat`) is a `kind` owned by `owner` that nobody
/// else can write.
fn check_component(path: &Path, meta: &fs::Metadata, kind: Kind, owner: u32) -> Result<(), String> {
    let file_type = meta.file_type();
    if file_type.is_symlink() {
        return Err(format!("{} is a symbolic link", path.display()));
    }
    let right_kind = match kind {
        Kind::Dir => file_type.is_dir(),
        Kind::File => file_type.is_file(),
    };
    if !right_kind {
        let want = match kind {
            Kind::Dir => "a directory",
            Kind::File => "a regular file",
        };
        return Err(format!("{} isn't {want}", path.display()));
    }
    if meta.uid() != owner {
        return Err(format!(
            "{} is owned by uid {}, not {owner}",
            path.display(),
            meta.uid()
        ));
    }
    if meta.mode() & 0o022 != 0 {
        return Err(format!("{} is writable by group or others", path.display()));
    }
    Ok(())
}

/// Reads at most `limit` bytes of a regular file without following a final
/// symbolic link or blocking on a FIFO; `None` if it is larger.
fn read_bounded(path: &Path, limit: u64) -> io::Result<Option<Vec<u8>>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(flags(OFlags::NOFOLLOW | OFlags::NONBLOCK))
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    Ok((bytes.len() as u64 <= limit).then_some(bytes))
}

/// `open(2)` flags for [`OpenOptionsExt::custom_flags`].
fn flags(f: OFlags) -> i32 {
    // The O_* values used here are small positive constants.
    f.bits() as i32
}

/// Sets owner and mode through an open handle, so a path swapped after
/// creation can't redirect the change.
fn own(file: &File, owner: (u32, u32), mode: u32) -> io::Result<()> {
    std::os::unix::fs::fchown(file, Some(owner.0), Some(owner.1))?;
    file.set_permissions(Permissions::from_mode(mode))
}

/// Creates directory `path` (never through a symbolic link) with `owner` and
/// mode 0755.
fn make_dir(path: &Path, owner: (u32, u32)) -> io::Result<()> {
    fs::create_dir(path)?;
    let dir = OpenOptions::new()
        .read(true)
        .custom_flags(flags(OFlags::NOFOLLOW | OFlags::DIRECTORY))
        .open(path)?;
    own(&dir, owner, 0o755)
}

/// Creates the new file `path` (never an existing one, never through a
/// symbolic link) holding `bytes`, with `owner` and `mode`.
fn write_new(path: &Path, bytes: &[u8], owner: (u32, u32), mode: u32) -> io::Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(flags(OFlags::NOFOLLOW))
        .open(path)?;
    own(&file, owner, mode)?;
    file.write_all(bytes)?;
    file.sync_all()
}

/// Removes `path` itself: a directory with its contents, anything else
/// (including a symbolic link) by unlinking it. Never follows a link.
fn remove_entry(path: &Path) -> io::Result<()> {
    if fs::symlink_metadata(path)?.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

/// Removes a staging directory when dropped, unless disarmed: any error
/// after staging started leaves nothing behind.
struct Staging<'a> {
    path: &'a Path,
    armed: bool,
}

impl Drop for Staging<'_> {
    fn drop(&mut self) {
        if self.armed
            && let Err(e) = remove_entry(self.path)
            && e.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(path = %self.path.display(), error = %e, "can't remove staging");
        }
    }
}

/// Installs the bundle into `dir` with `probe_src` as its probe, owned by
/// `owner` (uid, gid).
pub(crate) fn install_into(dir: &Path, probe_src: &Path, owner: (u32, u32)) -> Result<()> {
    let probe = read_probe(probe_src)?;
    ensure_dir(dir, owner)?;
    let staging_path = dir.join(install_name());
    fs::create_dir(&staging_path)
        .with_context(|| format!("can't create {}", staging_path.display()))?;
    let mut staging = Staging {
        path: &staging_path,
        armed: true,
    };
    let layout = Layout::under(&staging_path);
    let set_up = || -> io::Result<()> {
        let dir = OpenOptions::new()
            .read(true)
            .custom_flags(flags(OFlags::NOFOLLOW | OFlags::DIRECTORY))
            .open(&layout.bundle)?;
        own(&dir, owner, 0o755)?;
        make_dir(&layout.contents, owner)?;
        make_dir(&layout.resources, owner)?;
        write_new(&layout.plist, INFO_PLIST.as_bytes(), owner, 0o644)?;
        write_new(&layout.probe, &probe, owner, 0o755)
    };
    set_up().with_context(|| format!("can't stage the bundle in {}", staging_path.display()))?;
    self_test(&layout.probe)?;
    let target = dir.join(BUNDLE_DIR);
    let old = dir.join(old_name());
    let replacing = match fs::symlink_metadata(&target) {
        Ok(_) => {
            // Moves whatever is there (a symbolic link itself, not its target).
            fs::rename(&target, &old)
                .with_context(|| format!("can't move the old {} aside", target.display()))?;
            true
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Err(e) => return Err(e).with_context(|| format!("can't inspect {}", target.display())),
    };
    fs::rename(&staging_path, &target)
        .with_context(|| format!("can't move the bundle into {}", target.display()))?;
    staging.armed = false;
    if replacing {
        remove_entry(&old).with_context(|| format!("can't remove {}", old.display()))?;
    }
    Ok(())
}

/// The probe's bytes, from a regular file of plausible size.
fn read_probe(src: &Path) -> Result<Vec<u8>> {
    let file = File::open(src).with_context(|| format!("can't open {}", src.display()))?;
    if !file.metadata()?.is_file() {
        bail!("{} isn't a regular file", src.display());
    }
    let mut bytes = Vec::new();
    file.take(PROBE_LIMIT + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("can't read {}", src.display()))?;
    if bytes.len() as u64 > PROBE_LIMIT || bytes.is_empty() {
        bail!(
            "{} doesn't look like the probe (size {})",
            src.display(),
            bytes.len()
        );
    }
    Ok(bytes)
}

/// Creates `dir` (0755, `owner`) if it is missing, then requires it to be a
/// safe directory.
fn ensure_dir(dir: &Path, owner: (u32, u32)) -> Result<()> {
    match fs::symlink_metadata(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            make_dir(dir, owner).with_context(|| format!("can't create {}", dir.display()))?;
        }
        Err(e) => return Err(e).with_context(|| format!("can't inspect {}", dir.display())),
        Ok(_) => {}
    }
    let meta = fs::symlink_metadata(dir)?;
    check_component(dir, &meta, Kind::Dir, owner.0).map_err(anyhow::Error::msg)
}

/// Runs the staged probe the way DiskArbitration will, on a disk it must
/// not recognise: exit 254 and no output, within a few seconds.
fn self_test(probe: &Path) -> Result<()> {
    let mut child = Command::new(probe)
        .args(["-p", "disk0", "removable", "readonly"])
        .env_clear()
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("can't run {}", probe.display()))?;
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if started.elapsed() > SELF_TEST_TIMEOUT {
            // The probe serves no mount; stopping it is safe.
            let _ = child.kill();
            let _ = child.try_wait();
            bail!(
                "self-test: {} didn't finish within {} s",
                probe.display(),
                SELF_TEST_TIMEOUT.as_secs()
            );
        }
        thread::sleep(POLL);
    };
    let mut out = Vec::new();
    if let Some(stdout) = child.stdout.take() {
        stdout.take(4096).read_to_end(&mut out)?;
    }
    if status.code() != Some(254) || !out.is_empty() {
        bail!(
            "self-test: {} answered {status} with {} bytes of output for a disk it must not \
             recognise (expected exit 254, no output)",
            probe.display(),
            out.len()
        );
    }
    Ok(())
}

/// What [`uninstall_from`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Removed {
    /// There was no bundle.
    Nothing,
    /// A symbolic link was at the bundle path; only the link was removed.
    Link,
    /// The bundle was removed.
    Bundle,
}

/// Removes the bundle from `dir`, and leftovers of interrupted installs and
/// uninstalls. Refuses a bundle that isn't ours.
pub(crate) fn uninstall_from(dir: &Path) -> Result<Removed> {
    remove_leftovers(dir)?;
    let target = dir.join(BUNDLE_DIR);
    let meta = match fs::symlink_metadata(&target) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Removed::Nothing),
        Err(e) => return Err(e).with_context(|| format!("can't inspect {}", target.display())),
        Ok(meta) => meta,
    };
    if meta.file_type().is_symlink() {
        fs::remove_file(&target).with_context(|| format!("can't remove {}", target.display()))?;
        return Ok(Removed::Link);
    }
    if !meta.is_dir() {
        bail!("{} isn't a directory; not removing it", target.display());
    }
    if !is_ours(&target) {
        bail!(
            "{} wasn't installed by chonkfs (no {BUNDLE_ID} in its Info.plist); not removing it",
            target.display()
        );
    }
    let doomed = dir.join(removing_name());
    fs::rename(&target, &doomed).with_context(|| format!("can't move {}", target.display()))?;
    fs::remove_dir_all(&doomed).with_context(|| format!("can't remove {}", doomed.display()))?;
    Ok(Removed::Bundle)
}

/// Whether the bundle directory at `bundle` carries our bundle id. Its
/// `Contents` must be a real directory: nothing is read through a link.
fn is_ours(bundle: &Path) -> bool {
    let layout = Layout::under(bundle);
    let contents_is_dir = fs::symlink_metadata(&layout.contents).is_ok_and(|m| m.is_dir());
    contents_is_dir
        && matches!(
            read_bounded(&layout.plist, PLIST_LIMIT),
            Ok(Some(bytes)) if contains(&bytes, format!("<string>{BUNDLE_ID}</string>").as_bytes())
        )
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// Removes entries of `dir` named with one of the temporary prefixes.
fn remove_leftovers(dir: &Path) -> Result<()> {
    let entries = match fs::read_dir(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        other => other.with_context(|| format!("can't list {}", dir.display()))?,
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if [INSTALL_PREFIX, OLD_PREFIX, REMOVING_PREFIX]
            .iter()
            .any(|p| name.starts_with(p))
        {
            let path = entry.path();
            remove_entry(&path).with_context(|| format!("can't remove {}", path.display()))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    fn me() -> (u32, u32) {
        (
            rustix::process::geteuid().as_raw(),
            rustix::process::getegid().as_raw(),
        )
    }

    /// A temp Filesystems directory and a fake probe (a shell script that
    /// exits with `code`).
    struct Fixture {
        tmp: tempfile::TempDir,
        dir: PathBuf,
        probe: PathBuf,
    }

    fn fixture(code: i32) -> Result<Fixture> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path().join("Filesystems");
        let probe = tmp.path().join("probe");
        fs::write(&probe, format!("#!/bin/sh\nexit {code}\n"))?;
        fs::set_permissions(&probe, Permissions::from_mode(0o755))?;
        Ok(Fixture { tmp, dir, probe })
    }

    fn installed(code: i32) -> Result<Fixture> {
        let f = fixture(code)?;
        let _guard = crate::test_support::spawn_guard();
        install_into(&f.dir, &f.probe, me())?;
        Ok(f)
    }

    fn names(dir: &Path) -> Result<Vec<String>> {
        let mut names: Vec<String> = fs::read_dir(dir)?
            .map(|e| Ok(e?.file_name().to_string_lossy().into_owned()))
            .collect::<io::Result<_>>()?;
        names.sort();
        Ok(names)
    }

    fn mode(path: &Path) -> Result<u32> {
        Ok(fs::symlink_metadata(path)?.mode() & 0o7777)
    }

    fn layout(f: &Fixture) -> Layout {
        Layout::under(&f.dir.join(BUNDLE_DIR))
    }

    #[test]
    fn temporary_names_never_end_in_fs() {
        for name in [install_name(), old_name(), removing_name()] {
            assert!(!name.ends_with(".fs"), "{name}");
            assert!(name.starts_with('.'), "{name}");
        }
        assert!(BUNDLE_DIR.ends_with(".fs"));
    }

    #[test]
    fn missing_bundle_and_missing_dir_are_missing() -> Result<()> {
        let f = fixture(254)?;
        assert_eq!(state_at(&f.dir, me().0), BundleState::Missing);
        fs::create_dir(&f.dir)?;
        assert_eq!(state_at(&f.dir, me().0), BundleState::Missing);
        Ok(())
    }

    #[test]
    fn fresh_install_is_current_with_exact_modes() -> Result<()> {
        let f = installed(254)?;
        assert_eq!(state_at(&f.dir, me().0), BundleState::Current);
        assert_eq!(names(&f.dir)?, [BUNDLE_DIR]);
        let l = layout(&f);
        for (path, want) in [
            (&f.dir, 0o755),
            (&l.bundle, 0o755),
            (&l.contents, 0o755),
            (&l.resources, 0o755),
            (&l.plist, 0o644),
            (&l.probe, 0o755),
        ] {
            assert_eq!(mode(path)?, want, "{}", path.display());
        }
        assert_eq!(fs::read(&l.plist)?, INFO_PLIST.as_bytes());
        assert_eq!(fs::read(&l.probe)?, fs::read(&f.probe)?);
        Ok(())
    }

    #[test]
    fn differing_plist_is_outdated() -> Result<()> {
        let f = installed(254)?;
        let l = layout(&f);
        fs::write(
            &l.plist,
            INFO_PLIST.replace(
                &format!("<key>CFBundleVersion</key>\n\t<string>{BUNDLE_VERSION}</string>"),
                "<key>CFBundleVersion</key>\n\t<string>0</string>",
            ),
        )?;
        let state = state_at(&f.dir, me().0);
        assert!(
            matches!(&state, BundleState::Outdated(why) if why.contains("version 0")),
            "{state:?}"
        );
        Ok(())
    }

    #[test]
    fn missing_or_non_executable_probe_is_outdated() -> Result<()> {
        let f = installed(254)?;
        let l = layout(&f);
        fs::set_permissions(&l.probe, Permissions::from_mode(0o644))?;
        assert!(matches!(state_at(&f.dir, me().0), BundleState::Outdated(_)));
        fs::remove_file(&l.probe)?;
        assert!(matches!(state_at(&f.dir, me().0), BundleState::Outdated(_)));
        Ok(())
    }

    #[test]
    fn symlinked_bundle_is_unsafe() -> Result<()> {
        let f = installed(254)?;
        let real = f.dir.join("elsewhere");
        fs::rename(f.dir.join(BUNDLE_DIR), &real)?;
        symlink(&real, f.dir.join(BUNDLE_DIR))?;
        assert!(matches!(state_at(&f.dir, me().0), BundleState::Unsafe(_)));
        Ok(())
    }

    #[test]
    fn group_writable_plist_is_unsafe() -> Result<()> {
        let f = installed(254)?;
        fs::set_permissions(&layout(&f).plist, Permissions::from_mode(0o664))?;
        assert!(matches!(state_at(&f.dir, me().0), BundleState::Unsafe(_)));
        Ok(())
    }

    #[test]
    fn wrong_owner_is_unsafe() -> Result<()> {
        let f = installed(254)?;
        let other = me().0.wrapping_add(1);
        let state = state_at(&f.dir, other);
        assert!(
            matches!(&state, BundleState::Unsafe(why) if why.contains("owned by")),
            "{state:?}"
        );
        Ok(())
    }

    #[test]
    fn install_replaces_an_existing_bundle_without_leftovers() -> Result<()> {
        let f = installed(254)?;
        let stale = layout(&f).resources.join("stale");
        fs::write(&stale, b"old")?;
        {
            let _guard = crate::test_support::spawn_guard();
            install_into(&f.dir, &f.probe, me())?;
        }
        assert!(!stale.exists());
        assert_eq!(names(&f.dir)?, [BUNDLE_DIR]);
        assert_eq!(state_at(&f.dir, me().0), BundleState::Current);
        Ok(())
    }

    #[test]
    fn install_replaces_a_symlink_and_leaves_its_target() -> Result<()> {
        let f = fixture(254)?;
        fs::create_dir(&f.dir)?;
        let target = f.tmp.path().join("target");
        fs::create_dir(&target)?;
        fs::write(target.join("keep"), b"keep")?;
        symlink(&target, f.dir.join(BUNDLE_DIR))?;
        {
            let _guard = crate::test_support::spawn_guard();
            install_into(&f.dir, &f.probe, me())?;
        }
        assert_eq!(state_at(&f.dir, me().0), BundleState::Current);
        assert_eq!(fs::read(target.join("keep"))?, b"keep");
        assert_eq!(names(&target)?, ["keep"]);
        assert_eq!(names(&f.dir)?, [BUNDLE_DIR]);
        Ok(())
    }

    #[test]
    fn failing_self_test_installs_nothing() -> Result<()> {
        let f = fixture(0)?;
        let res = {
            let _guard = crate::test_support::spawn_guard();
            install_into(&f.dir, &f.probe, me())
        };
        let err = format!(
            "{:#}",
            res.err().unwrap_or_else(|| anyhow::anyhow!("installed"))
        );
        assert!(err.contains("self-test"), "{err}");
        assert_eq!(names(&f.dir)?, Vec::<String>::new());
        Ok(())
    }

    #[test]
    fn uninstall_of_nothing_is_fine() -> Result<()> {
        let f = fixture(254)?;
        assert_eq!(uninstall_from(&f.dir)?, Removed::Nothing);
        fs::create_dir(&f.dir)?;
        assert_eq!(uninstall_from(&f.dir)?, Removed::Nothing);
        Ok(())
    }

    #[test]
    fn uninstall_removes_our_bundle_and_leftovers_only() -> Result<()> {
        let f = installed(254)?;
        for name in [
            format!("{INSTALL_PREFIX}1"),
            format!("{OLD_PREFIX}2"),
            format!("{REMOVING_PREFIX}3"),
        ] {
            fs::create_dir(f.dir.join(&name))?;
            fs::write(f.dir.join(&name).join("x"), b"x")?;
        }
        fs::write(f.dir.join(".chonkfs-finder.fs.other-4"), b"keep")?;
        fs::write(f.dir.join(".other"), b"keep")?;
        assert_eq!(uninstall_from(&f.dir)?, Removed::Bundle);
        assert_eq!(
            names(&f.dir)?,
            [".chonkfs-finder.fs.other-4".to_owned(), ".other".into()]
        );
        assert_eq!(state_at(&f.dir, me().0), BundleState::Missing);
        Ok(())
    }

    #[test]
    fn uninstall_refuses_a_foreign_bundle() -> Result<()> {
        let f = installed(254)?;
        let l = layout(&f);
        let foreign = INFO_PLIST.replace(BUNDLE_ID, "com.example.other");
        fs::write(&l.plist, &foreign)?;
        let err = format!(
            "{:#}",
            uninstall_from(&f.dir)
                .err()
                .unwrap_or_else(|| anyhow::anyhow!("removed"))
        );
        assert!(err.contains("wasn't installed by chonkfs"), "{err}");
        assert_eq!(fs::read(&l.plist)?, foreign.as_bytes());
        assert_eq!(fs::read(&l.probe)?, fs::read(&f.probe)?);
        assert_eq!(names(&f.dir)?, [BUNDLE_DIR]);
        Ok(())
    }

    #[test]
    fn uninstall_unlinks_a_symlink_and_leaves_its_target() -> Result<()> {
        let f = installed(254)?;
        let real = f.tmp.path().join("real");
        fs::rename(f.dir.join(BUNDLE_DIR), &real)?;
        symlink(&real, f.dir.join(BUNDLE_DIR))?;
        assert_eq!(uninstall_from(&f.dir)?, Removed::Link);
        assert_eq!(names(&f.dir)?, Vec::<String>::new());
        assert_eq!(fs::read(Layout::under(&real).plist)?, INFO_PLIST.as_bytes());
        Ok(())
    }

    #[test]
    fn installed_version_reads_plain_versions_only() {
        assert_eq!(
            installed_version(INFO_PLIST.as_bytes()),
            Some(BUNDLE_VERSION.to_owned())
        );
        let odd = "<key>CFBundleVersion</key><string>1\u{1b}[31m</string>";
        assert_eq!(installed_version(odd.as_bytes()), None);
        assert_eq!(installed_version(b"\xff"), None);
    }
}
