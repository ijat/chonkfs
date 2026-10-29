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

use std::collections::HashMap;
use std::fs::{File, Metadata};
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use anyhow::{Context, Result, anyhow, bail};
use chonkfs_core::{FILE_BLOCK, InheritedXattrs, MAX_IO, Progress, Unit, Volume, VolumeOptions};
use chonkfs_vfs::{
    Ctx, FileKind, Filesystem, Ino, OpenFlags, SetAttr, TimeSet, Timestamp, VfsError, XattrMode,
};

use crate::{mount, preflight, ui};

/// Largest extended-attribute value the volume stores; larger ones are
/// skipped with a warning.
const MAX_XATTR_VALUE: usize = 64 * 1024;

#[cfg(target_os = "macos")]
/// `UF_COMPRESSED`: the file's data is in APFS/HFS+ transparent compression
/// (`decmpfs`). Reading it returns the plain bytes, which is what is
/// imported, so the flag would claim a compression that isn't there.
const UF_COMPRESSED: u32 = 0x20;

#[cfg(target_os = "macos")]
/// The user-settable half of the BSD flags. The system half (`SF_*`) needs
/// root on the host, so a copy through a mount by the user drops it too.
const USER_FLAGS: u32 = 0x0000_ffff;

pub(crate) fn run(image: &Path, source: &Path, dest: &str) -> Result<u8> {
    let name = entry_name(source)?;
    let top = std::fs::symlink_metadata(source)
        .with_context(|| format!("can't read {}", source.display()))?;
    let image_id = std::fs::metadata(image)
        .map(|m| (m.dev(), m.ino()))
        .with_context(|| format!("can't open {}", image.display()))?;
    if (top.dev(), top.ino()) == image_id {
        bail!("{} is the image itself", source.display());
    }

    preflight::screen(image, true)?;
    // Refuse before any writable open (see `preflight`), including a name
    // that is taken.
    let (probe, _) = preflight::open_read_only(image)?;
    target(&probe, dest, &name)?;
    drop(probe);
    let inherited = mount::inherited_xattrs(image)?;
    let volume = Arc::new(preflight::open_writable(image, VolumeOptions::default())?);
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
    if let Some(n) = source.file_name() {
        return Ok(n.as_bytes().to_vec());
    }
    // `.`, `..` or `/`: name it after what it resolves to.
    let real = std::fs::canonicalize(source)
        .with_context(|| format!("can't read {}", source.display()))?;
    real.file_name()
        .map(|n| n.as_bytes().to_vec())
        .ok_or_else(|| anyhow!("{} has no name to import it under", source.display()))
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
    /// Source `(dev, ino)` → imported inode, for files with more than one
    /// link, so later names become links to it.
    links: HashMap<(u64, u64), Ino>,
    /// The image file, never copied into itself.
    image_id: Option<(u64, u64)>,
    progress: &'a Progress,
    report: Report,
    buf: Vec<u8>,
}

impl<'a> Importer<'a> {
    fn new(fs: &'a dyn Filesystem, image_id: Option<(u64, u64)>, progress: &'a Progress) -> Self {
        Self {
            fs,
            ctx: Ctx {
                uid: rustix::process::geteuid().as_raw(),
                gid: rustix::process::getegid().as_raw(),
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
        let id = (meta.dev(), meta.ino());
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
                .mkdir(&self.ctx, parent, name, perm(meta))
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
        if meta.nlink() > 1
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
            let target = std::fs::read_link(path).map_err(|e| ItemError::reading(path, e))?;
            let e = self
                .fs
                .symlink(&self.ctx, parent, name, target.as_os_str().as_bytes())
                .map_err(vol)?;
            let res = self.finish(path, meta, e.attr.ino, None);
            self.fs.forget(e.attr.ino, 1);
            res?;
            self.report.symlinks += 1;
            e.attr.ino
        } else if let Some(kind) = special_kind(&ft) {
            let e = self
                .fs
                .mknod(&self.ctx, parent, name, kind, perm(meta), meta.rdev())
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
        if meta.nlink() > 1 {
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
            self.import(&child, &meta, ino, entry.file_name().as_bytes())?;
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
            .create(&self.ctx, parent, name, perm(meta), flags, true)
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
        let set = SetAttr {
            perm: Some(perm(meta)),
            uid: Some(meta.uid()),
            gid: Some(meta.gid()),
            size,
            atime: Some(TimeSet::At(ts(meta.atime(), meta.atime_nsec()))),
            mtime: Some(TimeSet::At(ts(meta.mtime(), meta.mtime_nsec()))),
            ctime: None,
            btime: meta.created().ok().and_then(system_ts),
            flags: Some(flags(meta)),
        };
        self.fs
            .setattr(&self.ctx, ino, None, &set)
            .map_err(|err| ItemError::from_volume(path, err))?;
        Ok(())
    }

    /// Copies the extended attributes of `path` (not following a symlink).
    fn xattrs(&mut self, path: &Path, ino: Ino) -> ItemResult<()> {
        for name in xattr_names(path).map_err(|e| ItemError::reading(path, e))? {
            let value = match xattr_value(path, &name) {
                Ok(Some(v)) => v,
                // Removed since it was listed.
                Ok(None) => continue,
                Err(e) if e.raw_os_error() == Some(rustix::io::Errno::RANGE.raw_os_error()) => {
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

/// The names of `path`'s extended attributes, not following a symlink.
fn xattr_names(path: &Path) -> io::Result<Vec<Vec<u8>>> {
    let mut cap = 4096;
    loop {
        let mut list = Vec::with_capacity(cap);
        match rustix::fs::llistxattr(path, rustix::buffer::spare_capacity(&mut list)) {
            Ok(_) => {
                return Ok(list
                    .split(|&b| b == 0)
                    .filter(|n| !n.is_empty())
                    .map(<[u8]>::to_vec)
                    .collect());
            }
            Err(rustix::io::Errno::RANGE) if cap < (1 << 24) => cap *= 16,
            // A file system without extended attributes.
            Err(rustix::io::Errno::NOTSUP) => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        }
    }
}

/// The value of extended attribute `name` of `path`, not following a
/// symlink; `None` if it is gone. A value larger than the volume stores
/// fails with `ERANGE`.
fn xattr_value(path: &Path, name: &[u8]) -> io::Result<Option<Vec<u8>>> {
    let name = std::ffi::OsStr::from_bytes(name);
    let mut value = Vec::with_capacity(MAX_XATTR_VALUE);
    match rustix::fs::lgetxattr(path, name, rustix::buffer::spare_capacity(&mut value)) {
        Ok(_) => Ok(Some(value)),
        Err(e) if e == mount::NO_ATTRIBUTE => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn perm(meta: &Metadata) -> u16 {
    // The mask leaves 12 bits.
    (meta.mode() & 0o7777) as u16
}

fn special_kind(ft: &std::fs::FileType) -> Option<FileKind> {
    if ft.is_fifo() {
        Some(FileKind::Fifo)
    } else if ft.is_char_device() {
        Some(FileKind::CharDevice)
    } else if ft.is_block_device() {
        Some(FileKind::BlockDevice)
    } else {
        None
    }
}

fn ts(secs: i64, nanos: i64) -> Timestamp {
    Timestamp {
        secs,
        // `stat` keeps nanoseconds in 0..1e9.
        nanos: nanos.clamp(0, 999_999_999) as u32,
    }
}

fn system_ts(t: SystemTime) -> Option<Timestamp> {
    match t.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(d) => Some(Timestamp {
            secs: i64::try_from(d.as_secs()).ok()?,
            nanos: d.subsec_nanos(),
        }),
        Err(before) => {
            let d = before.duration();
            let secs = -i64::try_from(d.as_secs()).ok()?;
            Some(match d.subsec_nanos() {
                0 => Timestamp { secs, nanos: 0 },
                n => Timestamp {
                    secs: secs - 1,
                    nanos: 1_000_000_000 - n,
                },
            })
        }
    }
}

/// The BSD flags to carry over: the user half, without `UF_COMPRESSED`.
#[cfg(target_os = "macos")]
fn flags(meta: &Metadata) -> u32 {
    use std::os::macos::fs::MetadataExt as _;
    meta.st_flags() & USER_FLAGS & !UF_COMPRESSED
}

/// The BSD flags to carry over: other systems have none in `stat`.
#[cfg(not(target_os = "macos"))]
fn flags(_meta: &Metadata) -> u32 {
    0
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
    use std::fs::FileTimes;
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, UNIX_EPOCH};

    use chonkfs_core::testing::{fixture, mappings, verify_image};

    use super::*;

    /// Imports `src` as `name` into the root of `fs`.
    fn import_into(fs: &dyn Filesystem, src: &Path, image_id: Option<(u64, u64)>) -> Report {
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

    #[test]
    fn copies_contents_attributes_links_and_holes() {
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
        std::fs::hard_link(src.join("a.txt"), src.join("sub/b.txt")).unwrap();
        std::os::unix::fs::symlink("../a.txt", src.join("sub/link")).unwrap();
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
            (3, 2, 1, 1, 0)
        );
        assert_eq!(r.xattrs, 1);
        assert_eq!(r.hole_bytes, 3 * block as u64);

        let a = find(&f.vol, "src/a.txt");
        let host = std::fs::metadata(src.join("a.txt")).unwrap();
        assert_eq!(read_all(&f.vol, a.ino), b"hello");
        assert_eq!((a.perm, a.nlink), (0o640, 2));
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
        assert_eq!(find(&f.vol, "src/sub/b.txt").ino, a.ino);
        let link = find(&f.vol, "src/sub/link");
        assert_eq!(f.vol.readlink(link.ino).unwrap(), b"../a.txt");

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

    #[test]
    fn the_image_itself_is_not_imported() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("s");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("x.chonk"), b"image").unwrap();
        let m = std::fs::metadata(src.join("x.chonk")).unwrap();

        let f = fixture(false);
        let r = import_into(&f.vol, &src, Some((m.dev(), m.ino())));
        assert_eq!((r.files, r.skipped), (0, 1));
    }

    // macOS only: Linux caps every xattr value at 64 KiB (`XATTR_SIZE_MAX`),
    // so the oversized source value can't be created there.
    #[cfg(target_os = "macos")]
    #[test]
    fn values_larger_than_the_volume_stores_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("f");
        std::fs::write(&file, b"x").unwrap();
        let big = vec![b'q'; MAX_XATTR_VALUE + 1];
        rustix::fs::lsetxattr(&file, "user.big", &big, rustix::fs::XattrFlags::empty()).unwrap();
        rustix::fs::lsetxattr(&file, "user.small", b"s", rustix::fs::XattrFlags::empty()).unwrap();

        let f = fixture(false);
        let r = import_into(&f.vol, &file, None);
        assert_eq!((r.files, r.xattrs, r.xattrs_skipped), (1, 1, 1));
        let ino = find(&f.vol, "f").ino;
        assert_eq!(f.vol.listxattr(ino).unwrap(), vec![b"user.small".to_vec()]);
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

    #[test]
    fn timestamps_before_the_epoch_keep_nanoseconds_positive() {
        let t = UNIX_EPOCH - Duration::new(1, 250_000_000);
        assert_eq!(
            system_ts(t),
            Some(Timestamp {
                secs: -2,
                nanos: 750_000_000
            })
        );
    }
}
