//! `chonkfs import`: copy a file or folder from the host into an image that
//! isn't mounted, straight through the volume instead of through a mount.
//!
//! Through a mount every file costs dozens of FSKit round trips of 135-260 µs
//! each (DECISIONS.md → "Pre-M4 profile"); here each step is a direct call.
//! The copy goes through the same [`Filesystem`] trait and the same
//! quarantine wrapper a mount serves, so it lands exactly as `cp -R` through
//! a mount would land it, and the volume's own committer commits while it
//! runs (≤ 5 s apart), as on a mount.
//!
//! What comes along: contents (runs of zero blocks stay holes), permission
//! bits, owner, access/modification/creation times, user file flags,
//! extended attributes, symlinks, hard links (within the source), fifos and
//! device nodes. Sockets don't (like `cp`).
//!
//! What the host says about an item (names, identity, owner, mode, times,
//! symlinks, special files, extended attributes) comes from the `platform`
//! module; on Windows that is names, bytes, a mode from the read-only
//! attribute, times and hard links, and symlinks and junctions are skipped.

use std::collections::HashMap;
use std::fs::{File, Metadata};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use chonkfs_core::{FILE_BLOCK, InheritedXattrs, MAX_IO, Progress, Unit, Volume, VolumeOptions};
use chonkfs_vfs::{
    Ctx, FileKind, Filesystem, Ino, OpenFlags, SetAttr, TimeSet, VfsError, XattrMode,
};

use chonkfs_crypt::Unlock;

use crate::platform::{FileId, system_ts};
use crate::{mount, platform, preflight, ui};

/// Largest extended-attribute value the volume stores; larger ones are
/// skipped with a warning.
const MAX_XATTR_VALUE: usize = 64 * 1024;

pub(crate) fn run(image: &Path, source: &Path, dest: &str, way: Option<&Unlock>) -> Result<u8> {
    let name = entry_name(source)?;
    let top = std::fs::symlink_metadata(source)
        .with_context(|| format!("can't read {}", source.display()))?;
    let image_id = std::fs::metadata(image)
        .and_then(|m| platform::identity(image, &m))
        .map(|i| i.id)
        .with_context(|| format!("can't open {}", image.display()))?;
    let top_id = platform::identity(source, &top)
        .with_context(|| format!("can't read {}", source.display()))?;
    if top_id.id == image_id {
        bail!("{} is the image itself", source.display());
    }

    preflight::screen(image, true, way)?;
    // Refuse before any writable open (see `preflight`), including a name
    // that is taken.
    let (probe, _) = preflight::open_read_only(image, way)?;
    target(&probe, dest, &name)?;
    drop(probe);
    let inherited = mount::inherited_xattrs(image)?;
    let opts = VolumeOptions::default();
    let volume = Arc::new(preflight::open_writable(image, opts, way)?);
    let fs = InheritedXattrs::new(volume.clone(), inherited, false);
    let parent = match target(&fs, dest, &name) {
        Ok(p) => p,
        Err(e) => {
            drop(fs);
            close(volume)?;
            return Err(e);
        }
    };

    crate::step!(
        "importing {} into {}:{}",
        source.display(),
        image.display(),
        dest
    );
    let progress = Progress::new();
    let imported = (|| {
        // Starts the committer, as a mount does.
        fs.init()?;
        let res = ui::ui().track("import", &progress, || {
            progress.phase("scanning", None, Unit::Items);
            let total = scan(source, &progress);
            progress.phase("importing", Some(total), Unit::Bytes);
            let mut importer = Importer::new(&fs, Some(image_id), &progress);
            importer.import(source, &top, parent, &name)?;
            anyhow::Ok(importer.report)
        });
        fs.destroy();
        res
    })();
    drop(fs);
    let closed = close(volume);
    let report = match (imported, closed) {
        (Ok(r), Ok(())) => r,
        (Err(e), closed) => {
            if let Err(c) = closed {
                tracing::error!(error = %format!("{c:#}"), "closing after a failed import");
            }
            return Err(e.context(format!(
                "import stopped; what was copied so far stays in {}:{}",
                image.display(),
                dest
            )));
        }
        (Ok(_), Err(e)) => return Err(e),
    };
    print(&report);
    crate::step!(
        "the data is stored as it came; `chonkfs squeeze {}` compresses it now \
         (a mount does it in the background once the volume is idle)",
        image.display()
    );
    Ok(u8::from(report.skipped > 0))
}

/// Closes the volume (one commit); nothing else may hold it.
fn close(volume: Arc<Volume>) -> Result<()> {
    crate::step!("closing (one commit)");
    match Arc::try_unwrap(volume) {
        Ok(v) => v.close().context("closing the image failed"),
        Err(_) => Err(anyhow!("the volume is still in use")),
    }
}

/// The inode of folder `dest` in the image, after checking that `name` is
/// free in it.
fn target(fs: &dyn Filesystem, dest: &str, name: &[u8]) -> Result<Ino> {
    let parent = resolve_dir(fs, dest)?;
    match fs.lookup(parent, name) {
        Ok(e) => {
            fs.forget(e.attr.ino, 1);
            bail!(
                "{}/{} already exists in the image",
                dest.trim_end_matches('/'),
                String::from_utf8_lossy(name)
            )
        }
        Err(VfsError::NotFound) => Ok(parent),
        Err(e) => Err(e.into()),
    }
}

/// The name `source` gets in the image: its last component, as `cp -R`
/// would name it.
fn entry_name(source: &Path) -> Result<Vec<u8>> {
    let name = if let Some(n) = source.file_name() {
        n.to_owned()
    } else {
        // `.`, `..` or `/`: name it after what it resolves to.
        let real = std::fs::canonicalize(source)
            .with_context(|| format!("can't read {}", source.display()))?;
        real.file_name()
            .ok_or_else(|| anyhow!("{} has no name to import it under", source.display()))?
            .to_owned()
    };
    platform::name_bytes(&name).with_context(|| {
        format!(
            "can't import {}: its name can't be stored",
            source.display()
        )
    })
}

/// The inode of directory `path` (`/`-separated, from the image's root).
fn resolve_dir(fs: &dyn Filesystem, path: &str) -> Result<Ino> {
    let mut ino = Ino::ROOT;
    for part in path.split('/').filter(|p| !p.is_empty()) {
        let e = fs
            .lookup(ino, part.as_bytes())
            .map_err(|e| anyhow!("{path} in the image: {e}"))?;
        fs.forget(e.attr.ino, 1);
        if e.attr.kind != FileKind::Dir {
            bail!("{path} in the image is not a folder");
        }
        ino = e.attr.ino;
    }
    Ok(ino)
}

/// Counts the bytes of the regular files under `path`, for the progress
/// bar's total. Unreadable parts count as nothing; the import reports them.
fn scan(path: &Path, progress: &Progress) -> u64 {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return 0;
    };
    progress.add_done(1);
    if meta.is_file() {
        return meta.len();
    }
    if !meta.is_dir() {
        return 0;
    }
    let Ok(dir) = std::fs::read_dir(path) else {
        return 0;
    };
    dir.flatten().map(|e| scan(&e.path(), progress)).sum()
}

/// What an import copied.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Report {
    files: u64,
    dirs: u64,
    symlinks: u64,
    /// Fifos and device nodes.
    specials: u64,
    /// Names added to a file imported earlier.
    hard_links: u64,
    /// Bytes of file contents read.
    bytes: u64,
    /// Of `bytes`, zeros left as holes.
    hole_bytes: u64,
    xattrs: u64,
    /// Attributes too large for the volume.
    xattrs_skipped: u64,
    /// Items not imported (with their contents).
    skipped: u64,
}

/// Why one item failed.
#[derive(Debug, thiserror::Error)]
enum ItemError {
    /// Reading the source failed: skip the item, go on.
    #[error("{}: {source}", path.display())]
    Source { path: PathBuf, source: io::Error },
    /// The volume refused this one name (see [`ItemError::from_volume`]):
    /// skip the item, go on.
    #[error("{}: {source}", path.display())]
    Refused { path: PathBuf, source: VfsError },
    /// Anything else the volume says: stop.
    #[error("{}: {source}", path.display())]
    Volume { path: PathBuf, source: VfsError },
}

impl ItemError {
    fn reading(path: &Path, source: io::Error) -> Self {
        Self::Source {
            path: path.to_path_buf(),
            source,
        }
    }

    /// Sorts a volume error: a name the volume can't hold (not UTF-8, too
    /// long, or equal to another one but for case on a case-insensitive
    /// image) concerns this item only; the rest (no space, a failed
    /// commit) would fail every item after it.
    fn from_volume(path: &Path, source: VfsError) -> Self {
        let path = path.to_path_buf();
        match source {
            VfsError::InvalidName | VfsError::NameTooLong | VfsError::Exists => {
                Self::Refused { path, source }
            }
            _ => Self::Volume { path, source },
        }
    }
}

type ItemResult<T> = std::result::Result<T, ItemError>;

/// Copies a host tree into a [`Filesystem`].
struct Importer<'a> {
    fs: &'a dyn Filesystem,
    ctx: Ctx,
    /// Source file identity → imported inode, for files with more than one
    /// link, so later names become links to it.
    links: HashMap<FileId, Ino>,
    /// The image file, never copied into itself.
    image_id: Option<FileId>,
    progress: &'a Progress,
    report: Report,
    buf: Vec<u8>,
}

impl<'a> Importer<'a> {
    fn new(fs: &'a dyn Filesystem, image_id: Option<FileId>, progress: &'a Progress) -> Self {
        let owner = platform::effective_owner();
        Self {
            fs,
            ctx: Ctx {
                uid: owner.uid,
                gid: owner.gid,
                pid: 0,
            },
            links: HashMap::new(),
            image_id,
            progress,
            report: Report::default(),
            buf: vec![0; MAX_IO],
        }
    }

    /// Imports `path` (with metadata `meta`) as `name` in `parent`. An
    /// error that concerns this item alone is a warning; only
    /// [`ItemError::Volume`] comes back, and ends the import.
    fn import(&mut self, path: &Path, meta: &Metadata, parent: Ino, name: &[u8]) -> ItemResult<()> {
        match self.item(path, meta, parent, name) {
            Err(e @ (ItemError::Source { .. } | ItemError::Refused { .. })) => {
                tracing::warn!("skipped {e}");
                self.report.skipped += 1;
                Ok(())
            }
            res => res,
        }
    }

    fn item(&mut self, path: &Path, meta: &Metadata, parent: Ino, name: &[u8]) -> ItemResult<()> {
        let ident = platform::identity(path, meta).map_err(|e| ItemError::reading(path, e))?;
        let id = ident.id;
        if Some(id) == self.image_id {
            return Err(ItemError::reading(
                path,
                io::Error::other("this is the image itself"),
            ));
        }
        let vol = |e| ItemError::from_volume(path, e);
        let ft = meta.file_type();
        if ft.is_dir() {
            let e = self
                .fs
                .mkdir(&self.ctx, parent, name, platform::mode(meta))
                .map_err(vol)?;
            // Attributes after the children: adding them changed the times.
            let res = self
                .dir(path, e.attr.ino)
                .and_then(|()| self.finish(path, meta, e.attr.ino, None));
            self.fs.forget(e.attr.ino, 1);
            res?;
            self.report.dirs += 1;
            return Ok(());
        }
        if ident.links > 1
            && let Some(&ino) = self.links.get(&id)
        {
            let e = self.fs.link(&self.ctx, ino, parent, name).map_err(vol)?;
            self.fs.forget(e.attr.ino, 1);
            self.report.hard_links += 1;
            return Ok(());
        }
        let ino = if ft.is_file() {
            self.file(path, meta, parent, name)?
        } else if ft.is_symlink() {
            let target = platform::symlink_target(path).map_err(|e| ItemError::reading(path, e))?;
            let e = self
                .fs
                .symlink(&self.ctx, parent, name, &target)
                .map_err(vol)?;
            let res = self.finish(path, meta, e.attr.ino, None);
            self.fs.forget(e.attr.ino, 1);
            res?;
            self.report.symlinks += 1;
            e.attr.ino
        } else if let Some((kind, rdev)) = platform::special_kind(meta) {
            let e = self
                .fs
                .mknod(&self.ctx, parent, name, kind, platform::mode(meta), rdev)
                .map_err(vol)?;
            let res = self.finish(path, meta, e.attr.ino, None);
            self.fs.forget(e.attr.ino, 1);
            res?;
            self.report.specials += 1;
            e.attr.ino
        } else {
            return Err(ItemError::reading(
                path,
                io::Error::other("sockets can't be copied"),
            ));
        };
        if ident.links > 1 {
            self.links.insert(id, ino);
        }
        Ok(())
    }

    /// Imports the entries of directory `path` into `ino`.
    fn dir(&mut self, path: &Path, ino: Ino) -> ItemResult<()> {
        let src = |e| ItemError::reading(path, e);
        let mut entries = std::fs::read_dir(path)
            .map_err(src)?
            .collect::<io::Result<Vec<_>>>()
            .map_err(src)?;
        // A stable order: the same tree imports the same way every time.
        entries.sort_by_key(std::fs::DirEntry::file_name);
        for entry in entries {
            let child = entry.path();
            let meta = match entry.metadata() {
                Ok(m) => m,
                Err(e) => {
                    tracing::warn!("skipped {}: {e}", child.display());
                    self.report.skipped += 1;
                    continue;
                }
            };
            let name = match platform::name_bytes(&entry.file_name()) {
                Ok(n) => n,
                Err(e) => {
                    tracing::warn!("skipped {}: {e}", child.display());
                    self.report.skipped += 1;
                    continue;
                }
            };
            self.import(&child, &meta, ino, &name)?;
        }
        Ok(())
    }

    /// Creates regular file `name` and copies `path`'s contents into it. If
    /// reading the source fails halfway, the half-made file is removed.
    fn file(&mut self, path: &Path, meta: &Metadata, parent: Ino, name: &[u8]) -> ItemResult<Ino> {
        let vol = |e| ItemError::from_volume(path, e);
        let mut src = File::open(path).map_err(|e| ItemError::reading(path, e))?;
        let flags = OpenFlags {
            write: true,
            ..OpenFlags::default()
        };
        let (e, fh) = self
            .fs
            .create(&self.ctx, parent, name, platform::mode(meta), flags, true)
            .map_err(vol)?;
        let ino = e.attr.ino;
        let copied = self.contents(path, &mut src, ino, fh);
        self.fs.release(ino, fh);
        let res = copied.and_then(|(len, written)| {
            self.finish(path, meta, ino, (written < len).then_some(len))
        });
        if matches!(res, Err(ItemError::Source { .. })) {
            // Best effort: if this fails too, the volume error that follows
            // ends the import anyway.
            let _ = self.fs.unlink(&self.ctx, parent, name);
        }
        self.fs.forget(ino, 1);
        res?;
        self.report.files += 1;
        Ok(ino)
    }

    /// Copies `src` into `ino` through `fh` and returns how many bytes it
    /// read and where the last write ended. Blocks of [`FILE_BLOCK`] zeros (on the volume's block grid) are
    /// not written, so they stay holes; the caller sets the final size.
    fn contents(
        &mut self,
        path: &Path,
        src: &mut File,
        ino: Ino,
        fh: chonkfs_vfs::Fh,
    ) -> ItemResult<(u64, u64)> {
        let block = FILE_BLOCK as usize;
        let mut offset = 0u64;
        let mut written = 0u64;
        loop {
            let n = read_full(src, &mut self.buf).map_err(|e| ItemError::reading(path, e))?;
            if n == 0 {
                return Ok((offset, written));
            }
            // `buf` is a whole number of blocks and `offset` stays on the
            // block grid until the last (short) read.
            let mut run: Option<usize> = None;
            for start in (0..n).step_by(block) {
                let end = (start + block).min(n);
                let zero = self.buf[start..end].iter().all(|&b| b == 0);
                match (zero, run) {
                    (false, None) => run = Some(start),
                    (true, Some(s)) => {
                        self.write(path, ino, fh, offset, s, start)?;
                        written = offset + start as u64;
                        run = None;
                    }
                    _ => {}
                }
                if zero {
                    self.report.hole_bytes += (end - start) as u64;
                }
            }
            if let Some(s) = run {
                self.write(path, ino, fh, offset, s, n)?;
                written = offset + n as u64;
            }
            offset += n as u64;
            self.report.bytes += n as u64;
            self.progress.add_done(n as u64);
        }
    }

    /// Writes `buf[start..end]` at `base + start`.
    fn write(
        &self,
        path: &Path,
        ino: Ino,
        fh: chonkfs_vfs::Fh,
        base: u64,
        start: usize,
        end: usize,
    ) -> ItemResult<()> {
        let mut at = start;
        while at < end {
            let n = self
                .fs
                .write(ino, Some(fh), base + at as u64, &self.buf[at..end])
                .map_err(|e| ItemError::from_volume(path, e))?;
            if n == 0 {
                return Err(ItemError::from_volume(path, VfsError::InvalidArgument));
            }
            at += n as usize;
        }
        Ok(())
    }

    /// Copies `path`'s extended attributes, then its attributes (and `size`,
    /// to extend a file whose last blocks were holes) onto the new item `ino`.
    fn finish(
        &mut self,
        path: &Path,
        meta: &Metadata,
        ino: Ino,
        size: Option<u64>,
    ) -> ItemResult<()> {
        self.xattrs(path, ino)?;
        let owner = platform::owner_of(meta);
        let set = SetAttr {
            perm: Some(platform::mode(meta)),
            uid: Some(owner.uid),
            gid: Some(owner.gid),
            size,
            atime: platform::atime(meta).map(TimeSet::At),
            mtime: platform::mtime(meta).map(TimeSet::At),
            ctime: None,
            btime: meta.created().ok().and_then(system_ts),
            flags: Some(platform::bsd_flags(meta)),
        };
        self.fs
            .setattr(&self.ctx, ino, None, &set)
            .map_err(|err| ItemError::from_volume(path, err))?;
        Ok(())
    }

    /// Copies the extended attributes of `path` (not following a symlink).
    fn xattrs(&mut self, path: &Path, ino: Ino) -> ItemResult<()> {
        for name in platform::xattr_names(path).map_err(|e| ItemError::reading(path, e))? {
            let value = match platform::xattr_value(path, &name, MAX_XATTR_VALUE) {
                Ok(Some(v)) => v,
                // Removed since it was listed.
                Ok(None) => continue,
                Err(e) if platform::xattr_too_large(&e) => {
                    self.skip_xattr(path, &name);
                    continue;
                }
                Err(e) => return Err(ItemError::reading(path, e)),
            };
            match self
                .fs
                .setxattr(&self.ctx, ino, &name, &value, XattrMode::Upsert)
            {
                Ok(()) => self.report.xattrs += 1,
                Err(VfsError::AttributeTooLarge | VfsError::NameTooLong) => {
                    self.skip_xattr(path, &name);
                }
                Err(e) => return Err(ItemError::from_volume(path, e)),
            }
        }
        Ok(())
    }

    fn skip_xattr(&mut self, path: &Path, name: &[u8]) {
        tracing::warn!(
            "skipped extended attribute {} of {}: larger than the volume stores",
            String::from_utf8_lossy(name),
            path.display()
        );
        self.report.xattrs_skipped += 1;
    }
}

/// Reads until `buf` is full or the file ends; returns the bytes read.
fn read_full(src: &mut File, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match src.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

fn print(r: &Report) {
    crate::out!(
        "imported  {} files, {} folders, {} symlinks, {} hard links, {} other",
        r.files,
        r.dirs,
        r.symlinks,
        r.hard_links,
        r.specials
    );
    crate::out!(
        "data      {} ({} of zeros left as holes)",
        ui::bytes(r.bytes),
        ui::bytes(r.hole_bytes)
    );
    crate::out!("xattrs    {} copied", r.xattrs);
    if r.skipped + r.xattrs_skipped > 0 {
        crate::out!(
            "skipped   {} items, {} extended attributes (see the warnings above)",
            r.skipped,
            r.xattrs_skipped
        );
    }
}

#[cfg(test)]
mod tests {
    use chonkfs_core::testing::{fixture, mappings, verify_image};

    use super::*;

    /// Imports `src` as `name` into the root of `fs`.
    fn import_into(fs: &dyn Filesystem, src: &Path, image_id: Option<FileId>) -> Report {
        let progress = Progress::new();
        let mut importer = Importer::new(fs, image_id, &progress);
        let meta = std::fs::symlink_metadata(src).unwrap();
        importer
            .import(src, &meta, Ino::ROOT, &entry_name(src).unwrap())
            .unwrap();
        importer.report
    }

    fn find(fs: &dyn Filesystem, path: &str) -> chonkfs_vfs::Attr {
        let mut ino = Ino::ROOT;
        let mut attr = fs.getattr(ino, None).unwrap();
        for part in path.split('/') {
            attr = fs.lookup(ino, part.as_bytes()).unwrap().attr;
            fs.forget(attr.ino, 1);
            ino = attr.ino;
        }
        attr
    }

    fn read_all(fs: &dyn Filesystem, ino: Ino) -> Vec<u8> {
        let fh = fs
            .open(
                &Ctx::default(),
                ino,
                OpenFlags {
                    read: true,
                    ..OpenFlags::default()
                },
            )
            .unwrap();
        let mut out = Vec::new();
        loop {
            let chunk = fs.read(ino, Some(fh), out.len() as u64, 1 << 20).unwrap();
            if chunk.is_empty() {
                break;
            }
            out.extend_from_slice(&chunk);
        }
        fs.release(ino, fh);
        out
    }

    /// Contents, holes and hard links: what every OS imports.
    #[test]
    fn contents_holes_and_hard_links_are_copied() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(src.join("sub")).unwrap();
        std::fs::write(src.join("a.txt"), b"hello").unwrap();
        std::fs::hard_link(src.join("a.txt"), src.join("sub/b.txt")).unwrap();
        // Two zero blocks, one byte, then a zero block at the end.
        let block = FILE_BLOCK as usize;
        let mut sparse = vec![0u8; 4 * block];
        sparse[2 * block] = 7;
        std::fs::write(src.join("sparse"), &sparse).unwrap();
        let rand: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8 | 1).collect();
        std::fs::write(src.join("big"), &rand).unwrap();

        let f = fixture(false);
        let r = import_into(&f.vol, &src, None);
        assert_eq!(
            (r.files, r.dirs, r.symlinks, r.hard_links, r.skipped),
            (3, 2, 0, 1, 0)
        );
        assert_eq!(r.hole_bytes, 3 * block as u64);

        let a = find(&f.vol, "src/a.txt");
        assert_eq!(read_all(&f.vol, a.ino), b"hello");
        assert_eq!(a.nlink, 2);
        assert_eq!(find(&f.vol, "src/sub/b.txt").ino, a.ino);
        let s = find(&f.vol, "src/sparse");
        assert_eq!(s.size, sparse.len() as u64);
        assert_eq!(read_all(&f.vol, s.ino), sparse);
        // Only the block with the byte is stored.
        assert_eq!(mappings(&f.vol, s.ino.0).len(), 1);
        assert_eq!(read_all(&f.vol, find(&f.vol, "src/big").ino), rand);
        f.vol.close().unwrap();
        let fsck = verify_image(f.disk.image());
        assert!(fsck.is_ok(), "{:?}", fsck.problems);
    }

    #[test]
    fn the_image_itself_is_not_imported() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("s");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("x.chonk"), b"image").unwrap();
        let image = src.join("x.chonk");
        let id = platform::identity(&image, &std::fs::metadata(&image).unwrap())
            .unwrap()
            .id;

        let f = fixture(false);
        let r = import_into(&f.vol, &src, Some(id));
        assert_eq!((r.files, r.skipped), (0, 1));
    }

    #[test]
    fn only_names_the_volume_refuses_are_skippable() {
        let p = Path::new("x");
        for e in [
            VfsError::InvalidName,
            VfsError::NameTooLong,
            VfsError::Exists,
        ] {
            assert!(matches!(
                ItemError::from_volume(p, e),
                ItemError::Refused { .. }
            ));
        }
        for e in [
            VfsError::NoSpace,
            VfsError::ReadOnly,
            VfsError::InvalidArgument,
        ] {
            assert!(matches!(
                ItemError::from_volume(p, e),
                ItemError::Volume { .. }
            ));
        }
    }

    /// What only a Unix host has: modes, owners, nanosecond times, xattrs,
    /// symlinks, sockets.
    // only-on: macos, linux: a Unix host's modes, owners, xattrs, symlinks and sockets; Windows has its own tests in platform/windows.rs
    #[cfg(unix)]
    mod unix_host {
        use std::fs::FileTimes;
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        use std::time::{Duration, UNIX_EPOCH};

        use chonkfs_vfs::Timestamp;

        use super::*;

        #[test]
        fn copies_attributes_xattrs_and_symlinks() {
            let dir = tempfile::tempdir().unwrap();
            let src = dir.path().join("src");
            std::fs::create_dir_all(src.join("sub")).unwrap();
            std::fs::write(src.join("a.txt"), b"hello").unwrap();
            std::fs::set_permissions(src.join("a.txt"), std::fs::Permissions::from_mode(0o640))
                .unwrap();
            let mtime = UNIX_EPOCH + Duration::new(1_000_000_000, 123_456_789);
            File::options()
                .write(true)
                .open(src.join("a.txt"))
                .unwrap()
                .set_times(FileTimes::new().set_modified(mtime).set_accessed(mtime))
                .unwrap();
            rustix::fs::lsetxattr(
                src.join("a.txt"),
                "user.k",
                b"v",
                rustix::fs::XattrFlags::empty(),
            )
            .unwrap();
            std::os::unix::fs::symlink("../a.txt", src.join("sub/link")).unwrap();

            let f = fixture(false);
            let r = import_into(&f.vol, &src, None);
            assert_eq!(
                (r.files, r.dirs, r.symlinks, r.hard_links, r.skipped),
                (1, 2, 1, 0, 0)
            );
            assert_eq!(r.xattrs, 1);

            let a = find(&f.vol, "src/a.txt");
            let host = std::fs::metadata(src.join("a.txt")).unwrap();
            assert_eq!(a.perm, 0o640);
            assert_eq!((a.uid, a.gid), (host.uid(), host.gid()));
            assert_eq!(
                a.mtime,
                Timestamp {
                    secs: 1_000_000_000,
                    nanos: 123_456_789
                }
            );
            assert_eq!(a.atime, a.mtime);
            assert_eq!(f.vol.getxattr(a.ino, b"user.k").unwrap(), b"v");
            let link = find(&f.vol, "src/sub/link");
            assert_eq!(f.vol.readlink(link.ino).unwrap(), b"../a.txt");
        }

        #[test]
        fn unreadable_items_and_sockets_are_skipped_and_the_rest_imported() {
            let dir = tempfile::tempdir().unwrap();
            let src = dir.path().join("s");
            std::fs::create_dir(&src).unwrap();
            std::fs::write(src.join("ok"), b"fine").unwrap();
            std::fs::write(src.join("locked"), b"secret").unwrap();
            std::fs::set_permissions(src.join("locked"), std::fs::Permissions::from_mode(0o000))
                .unwrap();
            let _sock = std::os::unix::net::UnixListener::bind(src.join("sock")).unwrap();
            if File::open(src.join("locked")).is_ok() {
                // Running as root: nothing is unreadable.
                return;
            }

            let f = fixture(false);
            let r = import_into(&f.vol, &src, None);
            assert_eq!((r.files, r.skipped), (1, 2));
            assert_eq!(read_all(&f.vol, find(&f.vol, "s/ok").ino), b"fine");
            for gone in ["locked", "sock"] {
                assert_eq!(
                    f.vol.lookup(find(&f.vol, "s").ino, gone.as_bytes()),
                    Err(VfsError::NotFound),
                    "{gone}"
                );
            }
        }

        // only-on: macos: Linux caps every xattr value at 64 KiB (`XATTR_SIZE_MAX`), so the oversized source value can't be created there
        #[cfg(target_os = "macos")]
        #[test]
        fn values_larger_than_the_volume_stores_are_skipped() {
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("f");
            std::fs::write(&file, b"x").unwrap();
            let big = vec![b'q'; MAX_XATTR_VALUE + 1];
            rustix::fs::lsetxattr(&file, "user.big", &big, rustix::fs::XattrFlags::empty())
                .unwrap();
            rustix::fs::lsetxattr(&file, "user.small", b"s", rustix::fs::XattrFlags::empty())
                .unwrap();

            let f = fixture(false);
            let r = import_into(&f.vol, &file, None);
            assert_eq!((r.files, r.xattrs, r.xattrs_skipped), (1, 1, 1));
            let ino = find(&f.vol, "f").ino;
            assert_eq!(f.vol.listxattr(ino).unwrap(), vec![b"user.small".to_vec()]);
        }
    }
}
