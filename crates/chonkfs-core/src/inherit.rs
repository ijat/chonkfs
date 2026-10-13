//! [`InheritedXattrs`]: extended attributes every item of a mount inherits,
//! used to carry a downloaded image's `com.apple.quarantine` onto its
//! contents. A [`Filesystem`] decorator, so every mount backend serves the
//! same rules (FUSE today; a native FSKit extension would wrap its volume the
//! same way) and no adapter carries quarantine logic of its own.
//!
//! Invariant (security reviews S4, S5): for an inherited name, every item
//! that exists reports a value, and it is the inherited one or one set
//! through this mount during this mount; listxattr names it. The image's
//! rows under that name are never read (the image's author controls them,
//! so honouring one, or failing on a damaged one, would let a crafted image
//! pick or hide the quarantine Gatekeeper sees); only a missing or
//! unreadable inode is an error.
//!
//! Sets of the name go to an in-memory table that lives as long as the mount
//! and is what this mount reports, so Gatekeeper's own updates (e.g. after
//! "Open Anyway") work for this mount. They are also written to the image
//! (security review S6), where they are ignored while it stays quarantined
//! and honoured once its owner trusts it, so a download saved into the
//! volume keeps its own quarantine then, as on APFS. Removals only drop this
//! mount's value (the item reports the inherited one again) and leave the
//! image alone. With no inherited attributes (an image that isn't
//! quarantined) nothing here applies and every call goes to the volume.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use chonkfs_vfs::{
    Attr, Ctx, DirEntry, Entry, Fh, FileKind, Filesystem, FsProperties, Ino, OpenFlags,
    RenameFlags, Result, SetAttr, StatFs, VfsError, XattrMode,
};
use tracing::warn;

/// Largest value accepted for an inherited name, as for stored attributes.
const MAX_VALUE: usize = 64 * 1024;

/// `(ino, name)` → value set through this mount.
type SetHere = HashMap<(u64, Vec<u8>), Vec<u8>>;

/// A volume whose items all report the given extended attributes; see the
/// module docs.
pub struct InheritedXattrs {
    inner: Arc<dyn Filesystem>,
    inherited: Vec<(Vec<u8>, Vec<u8>)>,
    read_only: bool,
    /// The lock is held only for a map lookup or update, never across a
    /// call into the volume.
    set_here: Mutex<SetHere>,
}

impl InheritedXattrs {
    /// Wraps `inner` so every item reports `inherited` (`(name, value)`
    /// pairs). `read_only`: the mount refuses changes, so sets and removals
    /// of an inherited name fail with `ReadOnly` like any other change.
    pub fn new(
        inner: Arc<dyn Filesystem>,
        inherited: Vec<(Vec<u8>, Vec<u8>)>,
        read_only: bool,
    ) -> Self {
        Self {
            inner,
            inherited,
            read_only,
            set_here: Mutex::new(HashMap::new()),
        }
    }

    /// Whether `name` is inherited, i.e. handled here instead of by the volume.
    fn covers(&self, name: &[u8]) -> bool {
        self.inherited.iter().any(|(n, _)| n == name)
    }

    fn table(&self) -> MutexGuard<'_, SetHere> {
        // A panic while holding the lock can't leave the map half-updated
        // (each critical section is one insert, remove or clone).
        self.set_here.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The value `ino` reports for `name`: the one set through this mount,
    /// else the inherited one.
    fn effective(&self, ino: Ino, name: &[u8]) -> Option<Vec<u8>> {
        if let Some(v) = self.table().get(&(ino.0, name.to_vec())) {
            return Some(v.clone());
        }
        self.inherited
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.clone())
    }
}

impl Filesystem for InheritedXattrs {
    /// An inherited name is answered from here after checking only that the
    /// inode exists; other names go to the volume.
    fn getxattr(&self, ino: Ino, name: &[u8]) -> Result<Vec<u8>> {
        if !self.covers(name) {
            return self.inner.getxattr(ino, name);
        }
        self.inner.getattr(ino, None)?;
        self.effective(ino, name).ok_or(VfsError::NoAttribute)
    }

    /// The item's own names, then each inherited name it doesn't have (every
    /// item reports every inherited name exactly once). If the volume can't
    /// list the item's names but the inode exists, the inherited names alone
    /// are the answer, not an error.
    fn listxattr(&self, ino: Ino) -> Result<Vec<Vec<u8>>> {
        if self.inherited.is_empty() {
            return self.inner.listxattr(ino);
        }
        let mut names = match self.inner.listxattr(ino) {
            Ok(names) => names,
            Err(e) => {
                self.inner.getattr(ino, None)?;
                warn!(ino = ino.0, error = %e, "can't list stored xattrs; listing only the inherited ones");
                Vec::new()
            }
        };
        for (name, _) in &self.inherited {
            if !names.contains(name) {
                names.push(name.clone());
            }
        }
        Ok(names)
    }

    /// For an inherited name: this mount's value, also stored in the image.
    /// `mode` is judged against the effective value, so `ReplaceOnly` on an
    /// item that only inherits the name succeeds; the image is written with
    /// `Upsert` whatever it holds. If the image write fails, nothing changes.
    fn setxattr(
        &self,
        ctx: &Ctx,
        ino: Ino,
        name: &[u8],
        value: &[u8],
        mode: XattrMode,
    ) -> Result<()> {
        if !self.covers(name) {
            return self.inner.setxattr(ctx, ino, name, value, mode);
        }
        if self.read_only {
            return Err(VfsError::ReadOnly);
        }
        if value.len() > MAX_VALUE {
            return Err(VfsError::AttributeTooLarge);
        }
        self.inner.getattr(ino, None)?;
        let exists = self.effective(ino, name).is_some();
        match mode {
            XattrMode::CreateOnly if exists => return Err(VfsError::Exists),
            XattrMode::ReplaceOnly if !exists => return Err(VfsError::NoAttribute),
            _ => {}
        }
        self.inner
            .setxattr(ctx, ino, name, value, XattrMode::Upsert)?;
        self.table().insert((ino.0, name.to_vec()), value.to_vec());
        Ok(())
    }

    /// For an inherited name: drops the value set through this mount, so the
    /// item reports the inherited one again. The inherited value itself can't
    /// be removed (`NoAttribute`), so nothing inside the volume can shed the
    /// image's quarantine. The image isn't touched: a value stored there
    /// stays for when the image is trusted.
    fn removexattr(&self, ctx: &Ctx, ino: Ino, name: &[u8]) -> Result<()> {
        if !self.covers(name) {
            return self.inner.removexattr(ctx, ino, name);
        }
        if self.read_only {
            return Err(VfsError::ReadOnly);
        }
        self.inner.getattr(ino, None)?;
        match self.table().remove(&(ino.0, name.to_vec())) {
            Some(_) => Ok(()),
            None => Err(VfsError::NoAttribute),
        }
    }

    // Everything else is the volume's.

    fn properties(&self) -> FsProperties {
        self.inner.properties()
    }
    fn init(&self) -> Result<()> {
        self.inner.init()
    }
    fn destroy(&self) {
        self.inner.destroy();
    }
    fn statfs(&self) -> Result<StatFs> {
        self.inner.statfs()
    }
    fn lookup(&self, parent: Ino, name: &[u8]) -> Result<Entry> {
        self.inner.lookup(parent, name)
    }
    fn forget(&self, ino: Ino, count: u64) {
        self.inner.forget(ino, count);
    }
    fn getattr(&self, ino: Ino, fh: Option<Fh>) -> Result<Attr> {
        self.inner.getattr(ino, fh)
    }
    fn setattr(&self, ctx: &Ctx, ino: Ino, fh: Option<Fh>, set: &SetAttr) -> Result<Attr> {
        self.inner.setattr(ctx, ino, fh, set)
    }
    fn readlink(&self, ino: Ino) -> Result<Vec<u8>> {
        self.inner.readlink(ino)
    }
    fn mknod(
        &self,
        ctx: &Ctx,
        parent: Ino,
        name: &[u8],
        kind: FileKind,
        perm: u16,
        rdev: u64,
    ) -> Result<Entry> {
        self.inner.mknod(ctx, parent, name, kind, perm, rdev)
    }
    fn mkdir(&self, ctx: &Ctx, parent: Ino, name: &[u8], perm: u16) -> Result<Entry> {
        self.inner.mkdir(ctx, parent, name, perm)
    }
    fn symlink(&self, ctx: &Ctx, parent: Ino, name: &[u8], target: &[u8]) -> Result<Entry> {
        self.inner.symlink(ctx, parent, name, target)
    }
    fn link(&self, ctx: &Ctx, ino: Ino, new_parent: Ino, new_name: &[u8]) -> Result<Entry> {
        self.inner.link(ctx, ino, new_parent, new_name)
    }
    fn unlink(&self, ctx: &Ctx, parent: Ino, name: &[u8]) -> Result<()> {
        self.inner.unlink(ctx, parent, name)
    }
    fn rmdir(&self, ctx: &Ctx, parent: Ino, name: &[u8]) -> Result<()> {
        self.inner.rmdir(ctx, parent, name)
    }
    fn rename(
        &self,
        ctx: &Ctx,
        parent: Ino,
        name: &[u8],
        new_parent: Ino,
        new_name: &[u8],
        flags: RenameFlags,
    ) -> Result<()> {
        self.inner
            .rename(ctx, parent, name, new_parent, new_name, flags)
    }
    fn open(&self, ctx: &Ctx, ino: Ino, flags: OpenFlags) -> Result<Fh> {
        self.inner.open(ctx, ino, flags)
    }
    fn create(
        &self,
        ctx: &Ctx,
        parent: Ino,
        name: &[u8],
        perm: u16,
        flags: OpenFlags,
        exclusive: bool,
    ) -> Result<(Entry, Fh)> {
        self.inner.create(ctx, parent, name, perm, flags, exclusive)
    }
    fn read(&self, ino: Ino, fh: Option<Fh>, offset: u64, size: u32) -> Result<Vec<u8>> {
        self.inner.read(ino, fh, offset, size)
    }
    fn write(&self, ino: Ino, fh: Option<Fh>, offset: u64, data: &[u8]) -> Result<u32> {
        self.inner.write(ino, fh, offset, data)
    }
    fn flush(&self, ino: Ino, fh: Option<Fh>) -> Result<()> {
        self.inner.flush(ino, fh)
    }
    fn release(&self, ino: Ino, fh: Fh) {
        self.inner.release(ino, fh);
    }
    fn fsync(&self, ino: Ino, fh: Option<Fh>, datasync: bool) -> Result<()> {
        self.inner.fsync(ino, fh, datasync)
    }
    fn opendir(&self, ctx: &Ctx, ino: Ino) -> Result<Fh> {
        self.inner.opendir(ctx, ino)
    }
    fn readdir(
        &self,
        ino: Ino,
        fh: Option<Fh>,
        offset: u64,
        sink: &mut dyn FnMut(&DirEntry) -> bool,
    ) -> Result<()> {
        self.inner.readdir(ino, fh, offset, sink)
    }
    fn releasedir(&self, ino: Ino, fh: Fh) {
        self.inner.releasedir(ino, fh);
    }
    fn fsyncdir(&self, ino: Ino, fh: Option<Fh>, datasync: bool) -> Result<()> {
        self.inner.fsyncdir(ino, fh, datasync)
    }
    fn access(&self, ctx: &Ctx, ino: Ino, mask: u32) -> Result<()> {
        self.inner.access(ctx, ino, mask)
    }
}

#[cfg(test)]
mod tests {
    use crate::Volume;
    use crate::testing::{fixture, set_xattr_row};
    use chonkfs_format::{XattrValue, xattr_key};
    use chonkfs_vfs::OpenFlags;

    use super::*;

    const Q: &[u8] = b"com.apple.quarantine";
    const INHERITED: &[u8] = b"0081;1;x;";
    const CTX: Ctx = Ctx {
        uid: 501,
        gid: 20,
        pid: 0,
    };
    /// An inode number no item has.
    const MISSING: Ino = Ino(999_999);

    fn quarantined(vol: &Arc<Volume>) -> InheritedXattrs {
        InheritedXattrs::new(vol.clone(), vec![(Q.to_vec(), INHERITED.to_vec())], false)
    }

    fn plain(vol: &Arc<Volume>) -> InheritedXattrs {
        InheritedXattrs::new(vol.clone(), Vec::new(), false)
    }

    /// A volume with files `a` and `b`; their inode numbers.
    fn volume() -> (Arc<Volume>, Ino, Ino) {
        let fx = fixture(true);
        let flags = OpenFlags {
            read: true,
            write: true,
            append: false,
            truncate: false,
        };
        let mut inos = [0; 2];
        for (ino, name) in inos.iter_mut().zip([b"a", b"b"]) {
            let (e, fh) = fx
                .vol
                .create(&CTX, Ino::ROOT, name, 0o644, flags, false)
                .unwrap();
            fx.vol.release(e.attr.ino, fh);
            *ino = e.attr.ino.0;
        }
        (Arc::new(fx.vol), Ino(inos[0]), Ino(inos[1]))
    }

    #[test]
    fn a_stored_value_never_overrides_the_inherited_one() {
        let (vol, a, _) = volume();
        let fs: &dyn Filesystem = &*vol;
        let o = quarantined(&vol);
        // S4: the attacker's stored value (user-approved flags) is ignored.
        fs.setxattr(&CTX, a, Q, b"00c1;1;Safari;", XattrMode::Upsert)
            .unwrap();
        fs.setxattr(&CTX, a, b"user.x", b"own", XattrMode::Upsert)
            .unwrap();
        assert_eq!(o.getxattr(a, Q), Ok(INHERITED.to_vec()));
        assert_eq!(o.getxattr(Ino::ROOT, Q), Ok(INHERITED.to_vec()));
        assert_eq!(
            o.getxattr(MISSING, Q),
            Err(VfsError::NotFound),
            "a missing inode stays missing"
        );
        assert_eq!(o.getxattr(a, b"user.x"), Ok(b"own".to_vec()));
        assert_eq!(o.getxattr(a, b"user.y"), Err(VfsError::NoAttribute));
    }

    /// S5: a stored row under the inherited name that doesn't decode can't
    /// turn the inherited value into an error.
    #[test]
    fn an_undecodable_stored_value_still_reports_the_inherited_one() {
        let (vol, a, _) = volume();
        let fs: &dyn Filesystem = &*vol;
        set_xattr_row(&vol, &xattr_key(a.0, Q), &[2, b'x']);
        assert!(
            matches!(fs.getxattr(a, Q), Err(VfsError::Io(_))),
            "the crafted row must fail to decode"
        );
        let o = quarantined(&vol);
        assert_eq!(o.getxattr(a, Q), Ok(INHERITED.to_vec()));
        assert_eq!(o.listxattr(a), Ok(vec![Q.to_vec()]));
    }

    /// S5: an xattr key that is only its inode prefix (no name) makes the
    /// volume's listxattr fail; the item still lists the inherited name.
    #[test]
    fn an_unlistable_item_still_lists_the_inherited_name() {
        let (vol, a, b) = volume();
        let fs: &dyn Filesystem = &*vol;
        fs.setxattr(&CTX, a, b"user.x", b"own", XattrMode::Upsert)
            .unwrap();
        let v = XattrValue::Inline(b"v".to_vec()).encode();
        set_xattr_row(&vol, &a.0.to_be_bytes(), &v);
        assert!(
            matches!(fs.listxattr(a), Err(VfsError::Io(_))),
            "the crafted key must fail to decode"
        );
        let o = quarantined(&vol);
        assert_eq!(o.listxattr(a), Ok(vec![Q.to_vec()]));
        assert_eq!(o.getxattr(a, Q), Ok(INHERITED.to_vec()));
        assert_eq!(o.listxattr(b), Ok(vec![Q.to_vec()]), "b is unaffected");
        assert_eq!(o.listxattr(MISSING), Err(VfsError::NotFound));
        let plain = plain(&vol);
        assert!(
            matches!(plain.listxattr(a), Err(VfsError::Io(_))),
            "an image that isn't quarantined reports its own damage"
        );
    }

    #[test]
    fn values_set_through_the_mount_win_and_stay_per_item() {
        let (vol, a, b) = volume();
        let o = quarantined(&vol);
        // Gatekeeper-style update: REPLACE on an item that only inherits.
        o.setxattr(&CTX, a, Q, b"00c1;2;gk;", XattrMode::ReplaceOnly)
            .unwrap();
        assert_eq!(o.getxattr(a, Q), Ok(b"00c1;2;gk;".to_vec()));
        assert_eq!(o.getxattr(b, Q), Ok(INHERITED.to_vec()));
        assert_eq!(
            o.setxattr(&CTX, b, Q, b"x", XattrMode::CreateOnly),
            Err(VfsError::Exists),
            "the inherited value exists"
        );
        o.setxattr(&CTX, b, Q, b"y", XattrMode::Upsert).unwrap();
        assert_eq!(o.getxattr(b, Q), Ok(b"y".to_vec()));
        // Removing reverts to the inherited value; it can't remove that.
        o.removexattr(&CTX, a, Q).unwrap();
        assert_eq!(o.getxattr(a, Q), Ok(INHERITED.to_vec()));
        assert_eq!(o.removexattr(&CTX, a, Q), Err(VfsError::NoAttribute));
        assert_eq!(
            o.setxattr(&CTX, a, Q, &vec![0; MAX_VALUE + 1], XattrMode::Upsert),
            Err(VfsError::AttributeTooLarge)
        );
        assert_eq!(
            o.setxattr(&CTX, MISSING, Q, b"x", XattrMode::Upsert),
            Err(VfsError::NotFound)
        );
        assert_eq!(o.removexattr(&CTX, MISSING, Q), Err(VfsError::NotFound));
    }

    /// S6: a set through a quarantined mount is stored in the image too
    /// (honoured once the image is trusted); a removal leaves the image alone.
    #[test]
    fn sets_are_stored_in_the_image_and_removals_are_not() {
        let (vol, a, b) = volume();
        let fs: &dyn Filesystem = &*vol;
        let o = quarantined(&vol);
        o.setxattr(&CTX, a, Q, b"0083;2;Safari;", XattrMode::Upsert)
            .unwrap();
        o.setxattr(&CTX, b, Q, b"00c1;2;gk;", XattrMode::ReplaceOnly)
            .unwrap();
        assert_eq!(fs.getxattr(a, Q), Ok(b"0083;2;Safari;".to_vec()));
        assert_eq!(fs.getxattr(b, Q), Ok(b"00c1;2;gk;".to_vec()));
        o.removexattr(&CTX, a, Q).unwrap();
        assert_eq!(o.getxattr(a, Q), Ok(INHERITED.to_vec()));
        assert_eq!(fs.getxattr(a, Q), Ok(b"0083;2;Safari;".to_vec()));
        // A refused set stores nothing.
        assert_eq!(
            o.setxattr(&CTX, b, Q, b"x", XattrMode::CreateOnly),
            Err(VfsError::Exists)
        );
        assert_eq!(fs.getxattr(b, Q), Ok(b"00c1;2;gk;".to_vec()));
    }

    #[test]
    fn a_read_only_mount_refuses_changes() {
        let (vol, a, _) = volume();
        let fs: &dyn Filesystem = &*vol;
        let o = InheritedXattrs::new(vol.clone(), vec![(Q.to_vec(), INHERITED.to_vec())], true);
        assert_eq!(
            o.setxattr(&CTX, a, Q, b"x", XattrMode::Upsert),
            Err(VfsError::ReadOnly)
        );
        assert_eq!(o.removexattr(&CTX, a, Q), Err(VfsError::ReadOnly));
        assert_eq!(o.getxattr(a, Q), Ok(INHERITED.to_vec()));
        assert_eq!(fs.getxattr(a, Q), Err(VfsError::NoAttribute));
    }

    #[test]
    fn other_names_go_straight_to_the_volume() {
        let (vol, a, _) = volume();
        let fs: &dyn Filesystem = &*vol;
        let o = quarantined(&vol);
        o.setxattr(&CTX, a, b"user.x", b"1", XattrMode::Upsert)
            .unwrap();
        assert_eq!(fs.getxattr(a, b"user.x"), Ok(b"1".to_vec()));
        assert_eq!(
            o.setxattr(&CTX, a, b"user.x", b"2", XattrMode::CreateOnly),
            Err(VfsError::Exists),
            "the volume judges the mode"
        );
        o.removexattr(&CTX, a, b"user.x").unwrap();
        assert_eq!(fs.getxattr(a, b"user.x"), Err(VfsError::NoAttribute));
        assert_eq!(
            o.removexattr(&CTX, a, b"user.x"),
            Err(VfsError::NoAttribute)
        );
    }

    #[test]
    fn names_list_each_inherited_name_once() {
        let (vol, a, b) = volume();
        let fs: &dyn Filesystem = &*vol;
        fs.setxattr(&CTX, a, b"user.x", b"1", XattrMode::Upsert)
            .unwrap();
        fs.setxattr(&CTX, b, Q, b"stored", XattrMode::Upsert)
            .unwrap();
        let o = quarantined(&vol);
        assert_eq!(o.listxattr(a), Ok(vec![b"user.x".to_vec(), Q.to_vec()]));
        assert_eq!(o.listxattr(b), Ok(vec![Q.to_vec()]));
        let plain = plain(&vol);
        assert!(!plain.covers(Q));
        assert_eq!(plain.listxattr(a), Ok(vec![b"user.x".to_vec()]));
        assert_eq!(plain.getxattr(b, Q), Ok(b"stored".to_vec()));
    }
}
