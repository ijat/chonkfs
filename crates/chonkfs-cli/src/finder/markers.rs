//! The files in a listed volume's root that keep Spotlight and fseventsd out
//! of the image (plan D7): `.metadata_never_index` and `.fseventsd/no_log`.
//!
//! They are ordinary files, created through the [`Filesystem`] API before the
//! volume is served; nothing is ever unlinked, renamed, truncated or written.
//! Every lookup reference taken here is given back with `forget`.

use anyhow::{Result, bail};
use chonkfs_vfs::{Ctx, Entry, FileKind, Filesystem, Ino, VfsError};

/// Spotlight (mds) never indexes a volume holding this name in its root.
pub(crate) const NEVER_INDEX: &[u8] = b".metadata_never_index";
/// fseventsd's per-volume directory.
pub(crate) const FSEVENTSD: &[u8] = b".fseventsd";
/// In [`FSEVENTSD`]: fseventsd keeps no event log on the volume.
pub(crate) const NO_LOG: &[u8] = b"no_log";

/// `lookup`, with "not found" as `None`. The caller owns one reference to a
/// returned entry.
fn find(fs: &dyn Filesystem, parent: Ino, name: &[u8]) -> Result<Option<Entry>, VfsError> {
    match fs.lookup(parent, name) {
        Ok(entry) => Ok(Some(entry)),
        Err(VfsError::NotFound) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Whether `name` exists in `parent` (any kind).
fn exists(fs: &dyn Filesystem, parent: Ino, name: &[u8]) -> Result<bool, VfsError> {
    Ok(find(fs, parent, name)?
        .map(|e| fs.forget(e.attr.ino, 1))
        .is_some())
}

/// Creates the empty regular file `name` (0644) in `parent` unless an entry
/// of that name exists.
fn ensure_file(fs: &dyn Filesystem, ctx: &Ctx, parent: Ino, name: &[u8]) -> Result<(), VfsError> {
    if !exists(fs, parent, name)? {
        let made = fs.mknod(ctx, parent, name, FileKind::File, 0o644, 0)?;
        fs.forget(made.attr.ino, 1);
    }
    Ok(())
}

/// Makes sure the root holds both markers, creating what is missing. An
/// existing `.fseventsd` that isn't a directory is an error, found before
/// anything is created.
pub(crate) fn ensure(fs: &dyn Filesystem, ctx: &Ctx) -> Result<()> {
    let events = find(fs, Ino::ROOT, FSEVENTSD)?;
    if let Some(entry) = &events
        && entry.attr.kind != FileKind::Dir
    {
        fs.forget(entry.attr.ino, 1);
        bail!(".fseventsd in the volume's root isn't a directory");
    }
    let made = (|| -> Result<(), VfsError> {
        ensure_file(fs, ctx, Ino::ROOT, NEVER_INDEX)?;
        let dir = match &events {
            Some(entry) => entry.attr.ino,
            None => {
                let entry = fs.mkdir(ctx, Ino::ROOT, FSEVENTSD, 0o700)?;
                // Our reference to the new directory is given back below,
                // through the same path as an existing one's.
                entry.attr.ino
            }
        };
        let res = ensure_file(fs, ctx, dir, NO_LOG);
        if events.is_none() {
            fs.forget(dir, 1);
        }
        res
    })();
    if let Some(entry) = &events {
        fs.forget(entry.attr.ino, 1);
    }
    made?;
    Ok(())
}

/// Whether a volume (typically read-only) already holds
/// `.metadata_never_index`.
pub(crate) fn present(fs: &dyn Filesystem) -> Result<bool> {
    Ok(exists(fs, Ino::ROOT, NEVER_INDEX)?)
}

#[cfg(test)]
mod tests {
    use chonkfs_core::testing::fixture;

    use super::*;

    fn ctx() -> Ctx {
        Ctx {
            uid: 501,
            gid: 20,
            pid: 0,
        }
    }

    fn attr(fs: &dyn Filesystem, parent: Ino, name: &[u8]) -> Option<chonkfs_vfs::Attr> {
        let entry = find(fs, parent, name).ok()??;
        fs.forget(entry.attr.ino, 1);
        Some(entry.attr)
    }

    fn root_names(fs: &dyn Filesystem) -> Vec<&'static [u8]> {
        [NEVER_INDEX, FSEVENTSD]
            .into_iter()
            .filter(|n| attr(fs, Ino::ROOT, n).is_some())
            .collect()
    }

    #[test]
    fn creates_both_markers_with_their_kinds_and_modes() -> Result<()> {
        let f = fixture(false);
        let fs: &dyn Filesystem = &f.vol;
        assert!(!present(fs)?);
        ensure(fs, &ctx())?;
        let never = attr(fs, Ino::ROOT, NEVER_INDEX);
        assert!(never.is_some_and(|a| a.kind == FileKind::File && a.perm == 0o644 && a.size == 0));
        let dir = attr(fs, Ino::ROOT, FSEVENTSD);
        assert!(dir.is_some_and(|a| a.kind == FileKind::Dir && a.perm == 0o700 && a.uid == 501));
        let dir = dir.map_or(Ino::ROOT, |a| a.ino);
        let no_log = attr(fs, dir, NO_LOG);
        assert!(no_log.is_some_and(|a| a.kind == FileKind::File && a.perm == 0o644));
        assert!(present(fs)?);
        Ok(())
    }

    #[test]
    fn a_second_call_creates_nothing() -> Result<()> {
        let f = fixture(false);
        let fs: &dyn Filesystem = &f.vol;
        ensure(fs, &ctx())?;
        let before = (
            attr(fs, Ino::ROOT, NEVER_INDEX),
            attr(fs, Ino::ROOT, FSEVENTSD),
        );
        ensure(fs, &ctx())?;
        let after = (
            attr(fs, Ino::ROOT, NEVER_INDEX),
            attr(fs, Ino::ROOT, FSEVENTSD),
        );
        assert_eq!(before, after);
        Ok(())
    }

    #[test]
    fn an_existing_fseventsd_dir_only_gains_no_log() -> Result<()> {
        let f = fixture(false);
        let fs: &dyn Filesystem = &f.vol;
        let dir = fs.mkdir(&ctx(), Ino::ROOT, FSEVENTSD, 0o755)?;
        fs.forget(dir.attr.ino, 1);
        ensure(fs, &ctx())?;
        let after = attr(fs, Ino::ROOT, FSEVENTSD);
        assert!(after.is_some_and(|a| a.ino == dir.attr.ino && a.perm == 0o755));
        assert!(attr(fs, dir.attr.ino, NO_LOG).is_some());
        Ok(())
    }

    #[test]
    fn a_file_named_fseventsd_is_an_error_and_changes_nothing() -> Result<()> {
        let f = fixture(false);
        let fs: &dyn Filesystem = &f.vol;
        let file = fs.mknod(&ctx(), Ino::ROOT, FSEVENTSD, FileKind::File, 0o644, 0)?;
        fs.forget(file.attr.ino, 1);
        let err = ensure(fs, &ctx()).err().map(|e| e.to_string());
        assert!(
            err.as_deref()
                .is_some_and(|e| e.contains("isn't a directory")),
            "{err:?}"
        );
        assert_eq!(root_names(fs), [FSEVENTSD]);
        assert!(!present(fs)?);
        Ok(())
    }

    #[test]
    fn a_never_index_directory_counts_as_present() -> Result<()> {
        let f = fixture(false);
        let fs: &dyn Filesystem = &f.vol;
        let dir = fs.mkdir(&ctx(), Ino::ROOT, NEVER_INDEX, 0o755)?;
        fs.forget(dir.attr.ino, 1);
        assert!(present(fs)?);
        ensure(fs, &ctx())?;
        let kept = attr(fs, Ino::ROOT, NEVER_INDEX);
        assert!(kept.is_some_and(|a| a.kind == FileKind::Dir && a.ino == dir.attr.ino));
        Ok(())
    }
}
