//! Finder support for chonkfs volumes on macOS.
//!
//! macFUSE's `-o local` option backs each mount with a blank 4 KiB placeholder
//! disk. Finder lists a volume only once DiskArbitration (DA) has recognised
//! its disk, and no installed file system recognises that placeholder. This
//! crate defines a tiny file system bundle (`chonkfs-finder.fs`) whose probe,
//! `chonkfs-finder-probe`, says yes to exactly those placeholder disks that are
//! the source of a mounted, local macFUSE file system. DA runs the probe as
//! root, so it reads nothing from the disk and no path at all: it looks only at
//! the kernel's mount list.
//!
//! The library half is the bundle definition the CLI installs and checks, plus
//! the probe's decision logic ([`probe`]), kept pure so it is testable anywhere.

pub mod probe;

/// Directory name of the bundle inside `/Library/Filesystems`. DA loads every
/// entry ending in `.fs`, so temporary names must never end in it.
pub const BUNDLE_DIR: &str = "chonkfs-finder.fs";

/// `CFBundleIdentifier` of the bundle; uninstall checks it before deleting.
pub const BUNDLE_ID: &str = "my.ijat.chonkfs.finder";

/// File name of the probe, both as built (`[[bin]]` name) and inside
/// `Contents/Resources` of the bundle (`FSProbeExecutable`).
pub const PROBE_FILE: &str = "chonkfs-finder-probe";

/// Probe protocol version, equal to the plist's `CFBundleVersion`. Bump it
/// whenever the probe's behaviour or the plist changes, so installed bundles
/// read as outdated and get reinstalled.
pub const BUNDLE_VERSION: &str = "1";

/// The bundle's `Contents/Info.plist`, byte for byte. An installed bundle is
/// current only if its plist equals this.
pub const INFO_PLIST: &str = include_str!("../bundle/Info.plist");

#[cfg(test)]
mod tests {
    use super::*;

    /// The `<string>`/`<integer>` value that follows `<key>key</key>`.
    fn value_after(key: &str) -> Option<&'static str> {
        let rest = INFO_PLIST
            .split_once(&format!("<key>{key}</key>"))?
            .1
            .trim_start();
        let open = rest.strip_prefix('<')?;
        let (tag, rest) = open.split_once('>')?;
        rest.split_once(&format!("</{tag}>")).map(|(v, _)| v)
    }

    #[test]
    fn plist_names_the_probe_version_and_id() {
        assert_eq!(value_after("FSProbeExecutable"), Some(PROBE_FILE));
        assert_eq!(value_after("CFBundleVersion"), Some(BUNDLE_VERSION));
        assert_eq!(
            value_after("CFBundleShortVersionString"),
            Some(BUNDLE_VERSION)
        );
        assert_eq!(value_after("CFBundleIdentifier"), Some(BUNDLE_ID));
        assert_eq!(value_after("CFBundlePackageType"), Some("fs  "));
        assert_eq!(value_after("FSProbeArguments"), Some("-p"));
        assert_eq!(value_after("Size"), Some("4096"));
        assert_eq!(value_after("Content Hint"), Some(""));
        assert!(INFO_PLIST.contains("<key>autodiskmount</key>\n\t\t\t<false/>"));
        assert!(BUNDLE_DIR.ends_with(".fs"));
    }

    #[test]
    fn plist_runs_nothing_but_the_probe() {
        for key in [
            "FSRepairExecutable",
            "FSVerificationExecutable",
            "FSMountExecutable",
            "FSFormatExecutable",
        ] {
            assert!(!INFO_PLIST.contains(key), "{key} must not be in the bundle");
        }
        assert_eq!(
            INFO_PLIST.matches("<key>FSMediaProperties</key>").count(),
            1
        );
        assert_eq!(INFO_PLIST.matches("<key>FSName</key>").count(), 1);
    }

    /// `plutil` is the parser Apple's tools use; check the structure with it.
    #[cfg(target_os = "macos")]
    #[test]
    fn plist_is_valid_with_one_media_type() -> Result<(), Box<dyn std::error::Error>> {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/bundle/Info.plist");
        let lint = std::process::Command::new("/usr/bin/plutil")
            .args(["-lint", path])
            .output()?;
        assert!(lint.status.success(), "{lint:?}");
        let extract = |keypath: &str| -> std::io::Result<String> {
            let out = std::process::Command::new("/usr/bin/plutil")
                .args(["-extract", keypath, "raw", "-o", "-", path])
                .output()?;
            assert!(out.status.success(), "{keypath}: {out:?}");
            Ok(String::from_utf8_lossy(&out.stdout).into_owned())
        };
        let types = extract("FSMediaTypes")?;
        let names: Vec<&str> = types.lines().filter(|l| !l.is_empty()).collect();
        assert_eq!(names.len(), 1, "{names:?}");
        let props = format!("FSMediaTypes.{}.FSMediaProperties", names[0]);
        let keys = extract(&props)?;
        let mut keys: Vec<&str> = keys.lines().filter(|l| !l.is_empty()).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["Content Hint", "Leaf", "Size", "Whole"]);
        assert_eq!(extract(&format!("{props}.Size"))?.trim(), "4096");
        assert_eq!(extract(&format!("{props}.Whole"))?.trim(), "true");
        assert_eq!(extract(&format!("{props}.Leaf"))?.trim(), "true");
        assert_eq!(extract(&format!("{props}.Content Hint"))?.trim(), "");
        let order = format!("FSMediaTypes.{}.FSProbeOrder", names[0]);
        assert_eq!(extract(&order)?.trim(), "1000");
        Ok(())
    }
}
