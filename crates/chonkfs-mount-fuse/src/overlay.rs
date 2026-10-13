//! The mount's inherited extended attributes
//! ([`MountOptions::inherited_xattrs`](chonkfs_vfs::MountOptions)), used to
//! carry a downloaded image's `com.apple.quarantine` onto its contents.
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
//!
//! Nothing here is unsafe or needs libfuse, so it is tested in the stub build.

#![cfg_attr(not(chonkfs_fuse), allow(dead_code))]

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use chonkfs_vfs::{Ctx, Filesystem, Ino, VfsError, XattrMode};
use tracing::warn;

/// Largest value accepted for an inherited name, as for stored attributes.
const MAX_VALUE: usize = 64 * 1024;

/// `(ino, name)` → value set through this mount.
type SetHere = HashMap<(u64, Vec<u8>), Vec<u8>>;

/// Inherited attributes plus the values set for their names through this mount.
pub(crate) struct InheritedXattrs {
    inherited: Vec<(Vec<u8>, Vec<u8>)>,
    read_only: bool,
    /// The lock is held only for a map lookup or update, never across a
    /// call into the volume.
    set_here: Mutex<SetHere>,
}

impl InheritedXattrs {
    /// `read_only`: the mount refuses changes, so sets and removals of an
    /// inherited name fail with `ReadOnly` like any other change.
    pub(crate) fn new(inherited: Vec<(Vec<u8>, Vec<u8>)>, read_only: bool) -> Self {
        Self {
            inherited,
            read_only,
            set_here: Mutex::new(HashMap::new()),
        }
    }

    /// Whether `name` is inherited, i.e. handled here instead of by the volume.
    pub(crate) fn covers(&self, name: &[u8]) -> bool {
        self.inherited.iter().any(|(n, _)| n == name)
    }

    fn table(&self) -> MutexGuard<'_, SetHere> {
        // A panic while holding the lock can't leave the map half-updated
        // (each critical section is one insert, remove or clone).
        self.set_here.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The value `ino` reports for `name`: the one set through this mount,
    /// else the inherited one.
    fn effective(&self, ino: u64, name: &[u8]) -> Option<Vec<u8>> {
        if let Some(v) = self.table().get(&(ino, name.to_vec())) {
            return Some(v.clone());
        }
        self.inherited
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.clone())
    }

    /// `getxattr` on `fs`. An inherited name is answered from here after
    /// checking only that the inode exists; other names go to `fs`.
    pub(crate) fn getxattr(
        &self,
        fs: &dyn Filesystem,
        ino: u64,
        name: &[u8],
    ) -> Result<Vec<u8>, VfsError> {
        if !self.covers(name) {
            return fs.getxattr(Ino(ino), name);
        }
        fs.getattr(Ino(ino), None)?;
        self.effective(ino, name).ok_or(VfsError::NoAttribute)
    }

    /// `listxattr` on `fs`: the item's own names, then each inherited name it
    /// doesn't have (every item reports every inherited name exactly once).
    /// If `fs` can't list the item's names but the inode exists, the
    /// inherited names alone are the answer, not an error.
    pub(crate) fn listxattr(
        &self,
        fs: &dyn Filesystem,
        ino: u64,
    ) -> Result<Vec<Vec<u8>>, VfsError> {
        if self.inherited.is_empty() {
            return fs.listxattr(Ino(ino));
        }
        let mut names = match fs.listxattr(Ino(ino)) {
            Ok(names) => names,
            Err(e) => {
                fs.getattr(Ino(ino), None)?;
                warn!(ino, error = %e, "can't list stored xattrs; listing only the inherited ones");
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

    /// `setxattr` of an inherited name: this mount's value, also stored in
    /// the image through `fs`. `mode` is judged against the effective value,
    /// so `XATTR_REPLACE` on an item that only inherits the name succeeds;
    /// the image is written with `Upsert` whatever it holds. If the image
    /// write fails, nothing changes.
    pub(crate) fn set(
        &self,
        fs: &dyn Filesystem,
        ctx: &Ctx,
        ino: u64,
        name: &[u8],
        value: &[u8],
        mode: XattrMode,
    ) -> Result<(), VfsError> {
        if self.read_only {
            return Err(VfsError::ReadOnly);
        }
        if value.len() > MAX_VALUE {
            return Err(VfsError::AttributeTooLarge);
        }
        fs.getattr(Ino(ino), None)?;
        let exists = self.effective(ino, name).is_some();
        match mode {
            XattrMode::CreateOnly if exists => return Err(VfsError::Exists),
            XattrMode::ReplaceOnly if !exists => return Err(VfsError::NoAttribute),
            _ => {}
        }
        fs.setxattr(ctx, Ino(ino), name, value, XattrMode::Upsert)?;
        self.table().insert((ino, name.to_vec()), value.to_vec());
        Ok(())
    }

    /// `removexattr` of an inherited name: drops the value set through this
    /// mount, so the item reports the inherited one again. The inherited
    /// value itself can't be removed (`NoAttribute`), so nothing inside the
    /// volume can shed the image's quarantine. The image isn't touched: a
    /// value stored there stays for when the image is trusted.
    pub(crate) fn remove(
        &self,
        fs: &dyn Filesystem,
        ino: u64,
        name: &[u8],
    ) -> Result<(), VfsError> {
        if self.read_only {
            return Err(VfsError::ReadOnly);
        }
        fs.getattr(Ino(ino), None)?;
        match self.table().remove(&(ino, name.to_vec())) {
            Some(_) => Ok(()),
            None => Err(VfsError::NoAttribute),
        }
    }
}

#[cfg(test)]
mod tests {
    use chonkfs_core::testing::{Fixture, fixture, set_xattr_row};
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
    const MISSING: u64 = 999_999;

    fn quarantined() -> InheritedXattrs {
        InheritedXattrs::new(vec![(Q.to_vec(), INHERITED.to_vec())], false)
    }

    /// A volume with files `a` and `b`; their inode numbers.
    fn volume() -> (Fixture, u64, u64) {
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
        (fx, inos[0], inos[1])
    }

    #[test]
    fn a_stored_value_never_overrides_the_inherited_one() {
        let (fx, a, _) = volume();
        let fs: &dyn Filesystem = &fx.vol;
        let o = quarantined();
        // S4: the attacker's stored value (user-approved flags) is ignored.
        fs.setxattr(&CTX, Ino(a), Q, b"00c1;1;Safari;", XattrMode::Upsert)
            .unwrap();
        fs.setxattr(&CTX, Ino(a), b"user.x", b"own", XattrMode::Upsert)
            .unwrap();
        assert_eq!(o.getxattr(fs, a, Q), Ok(INHERITED.to_vec()));
        assert_eq!(o.getxattr(fs, Ino::ROOT.0, Q), Ok(INHERITED.to_vec()));
        assert_eq!(
            o.getxattr(fs, MISSING, Q),
            Err(VfsError::NotFound),
            "a missing inode stays missing"
        );
        assert_eq!(o.getxattr(fs, a, b"user.x"), Ok(b"own".to_vec()));
        assert_eq!(o.getxattr(fs, a, b"user.y"), Err(VfsError::NoAttribute));
    }

    /// S5: a stored row under the inherited name that doesn't decode can't
    /// turn the inherited value into an error.
    #[test]
    fn an_undecodable_stored_value_still_reports_the_inherited_one() {
        let (fx, a, _) = volume();
        let fs: &dyn Filesystem = &fx.vol;
        set_xattr_row(&fx.vol, &xattr_key(a, Q), &[2, b'x']);
        assert!(
            matches!(fs.getxattr(Ino(a), Q), Err(VfsError::Io(_))),
            "the crafted row must fail to decode"
        );
        let o = quarantined();
        assert_eq!(o.getxattr(fs, a, Q), Ok(INHERITED.to_vec()));
        assert_eq!(o.listxattr(fs, a), Ok(vec![Q.to_vec()]));
    }

    /// S5: an xattr key that is only its inode prefix (no name) makes the
    /// volume's listxattr fail; the item still lists the inherited name.
    #[test]
    fn an_unlistable_item_still_lists_the_inherited_name() {
        let (fx, a, b) = volume();
        let fs: &dyn Filesystem = &fx.vol;
        fs.setxattr(&CTX, Ino(a), b"user.x", b"own", XattrMode::Upsert)
            .unwrap();
        let v = XattrValue::Inline(b"v".to_vec()).encode();
        set_xattr_row(&fx.vol, &a.to_be_bytes(), &v);
        assert!(
            matches!(fs.listxattr(Ino(a)), Err(VfsError::Io(_))),
            "the crafted key must fail to decode"
        );
        let o = quarantined();
        assert_eq!(o.listxattr(fs, a), Ok(vec![Q.to_vec()]));
        assert_eq!(o.getxattr(fs, a, Q), Ok(INHERITED.to_vec()));
        assert_eq!(o.listxattr(fs, b), Ok(vec![Q.to_vec()]), "b is unaffected");
        assert_eq!(o.listxattr(fs, MISSING), Err(VfsError::NotFound));
        let plain = InheritedXattrs::new(Vec::new(), false);
        assert!(
            matches!(plain.listxattr(fs, a), Err(VfsError::Io(_))),
            "an image that isn't quarantined reports its own damage"
        );
    }

    #[test]
    fn values_set_through_the_mount_win_and_stay_per_item() {
        let (fx, a, b) = volume();
        let fs: &dyn Filesystem = &fx.vol;
        let o = quarantined();
        // Gatekeeper-style update: REPLACE on an item that only inherits.
        o.set(fs, &CTX, a, Q, b"00c1;2;gk;", XattrMode::ReplaceOnly)
            .unwrap();
        assert_eq!(o.getxattr(fs, a, Q), Ok(b"00c1;2;gk;".to_vec()));
        assert_eq!(o.getxattr(fs, b, Q), Ok(INHERITED.to_vec()));
        assert_eq!(
            o.set(fs, &CTX, b, Q, b"x", XattrMode::CreateOnly),
            Err(VfsError::Exists),
            "the inherited value exists"
        );
        o.set(fs, &CTX, b, Q, b"y", XattrMode::Upsert).unwrap();
        assert_eq!(o.getxattr(fs, b, Q), Ok(b"y".to_vec()));
        // Removing reverts to the inherited value; it can't remove that.
        o.remove(fs, a, Q).unwrap();
        assert_eq!(o.getxattr(fs, a, Q), Ok(INHERITED.to_vec()));
        assert_eq!(o.remove(fs, a, Q), Err(VfsError::NoAttribute));
        assert_eq!(
            o.set(fs, &CTX, a, Q, &vec![0; MAX_VALUE + 1], XattrMode::Upsert),
            Err(VfsError::AttributeTooLarge)
        );
        assert_eq!(
            o.set(fs, &CTX, MISSING, Q, b"x", XattrMode::Upsert),
            Err(VfsError::NotFound)
        );
        assert_eq!(o.remove(fs, MISSING, Q), Err(VfsError::NotFound));
    }

    /// S6: a set through a quarantined mount is stored in the image too
    /// (honoured once the image is trusted); a removal leaves the image alone.
    #[test]
    fn sets_are_stored_in_the_image_and_removals_are_not() {
        let (fx, a, b) = volume();
        let fs: &dyn Filesystem = &fx.vol;
        let o = quarantined();
        o.set(fs, &CTX, a, Q, b"0083;2;Safari;", XattrMode::Upsert)
            .unwrap();
        o.set(fs, &CTX, b, Q, b"00c1;2;gk;", XattrMode::ReplaceOnly)
            .unwrap();
        assert_eq!(fs.getxattr(Ino(a), Q), Ok(b"0083;2;Safari;".to_vec()));
        assert_eq!(fs.getxattr(Ino(b), Q), Ok(b"00c1;2;gk;".to_vec()));
        o.remove(fs, a, Q).unwrap();
        assert_eq!(o.getxattr(fs, a, Q), Ok(INHERITED.to_vec()));
        assert_eq!(fs.getxattr(Ino(a), Q), Ok(b"0083;2;Safari;".to_vec()));
        // A refused set stores nothing.
        assert_eq!(
            o.set(fs, &CTX, b, Q, b"x", XattrMode::CreateOnly),
            Err(VfsError::Exists)
        );
        assert_eq!(fs.getxattr(Ino(b), Q), Ok(b"00c1;2;gk;".to_vec()));
    }

    #[test]
    fn a_read_only_mount_refuses_changes() {
        let (fx, a, _) = volume();
        let fs: &dyn Filesystem = &fx.vol;
        let o = InheritedXattrs::new(vec![(Q.to_vec(), INHERITED.to_vec())], true);
        assert_eq!(
            o.set(fs, &CTX, a, Q, b"x", XattrMode::Upsert),
            Err(VfsError::ReadOnly)
        );
        assert_eq!(o.remove(fs, a, Q), Err(VfsError::ReadOnly));
        assert_eq!(o.getxattr(fs, a, Q), Ok(INHERITED.to_vec()));
        assert_eq!(fs.getxattr(Ino(a), Q), Err(VfsError::NoAttribute));
    }

    #[test]
    fn names_list_each_inherited_name_once() {
        let (fx, a, b) = volume();
        let fs: &dyn Filesystem = &fx.vol;
        fs.setxattr(&CTX, Ino(a), b"user.x", b"1", XattrMode::Upsert)
            .unwrap();
        fs.setxattr(&CTX, Ino(b), Q, b"stored", XattrMode::Upsert)
            .unwrap();
        let o = quarantined();
        assert_eq!(o.listxattr(fs, a), Ok(vec![b"user.x".to_vec(), Q.to_vec()]));
        assert_eq!(o.listxattr(fs, b), Ok(vec![Q.to_vec()]));
        let plain = InheritedXattrs::new(Vec::new(), false);
        assert!(!plain.covers(Q));
        assert_eq!(plain.listxattr(fs, a), Ok(vec![b"user.x".to_vec()]));
        assert_eq!(plain.getxattr(fs, b, Q), Ok(b"stored".to_vec()));
    }
}
