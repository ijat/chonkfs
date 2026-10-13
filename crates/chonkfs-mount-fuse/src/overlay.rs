//! The mount's inherited extended attributes
//! ([`MountOptions::inherited_xattrs`](chonkfs_vfs::MountOptions)), used to
//! carry a downloaded image's `com.apple.quarantine` onto its contents.
//!
//! Invariant (security review S4): for an inherited name, the only value an
//! item can report is the inherited one or one set through this mount during
//! this mount. Values stored in the image under that name are ignored (the
//! image's author controls them, so honouring one would let a crafted image
//! pick the quarantine Gatekeeper sees). Sets and removals of the name go to
//! an in-memory table that lives as long as the mount and is never written to
//! the image, so Gatekeeper's own updates (e.g. after "Open Anyway") still
//! work for this mount. With no inherited attributes (an image that isn't
//! quarantined) nothing here applies and every call goes to the volume.
//!
//! Nothing here is unsafe or needs libfuse, so it is tested in the stub build.

#![cfg_attr(not(chonkfs_fuse), allow(dead_code))]

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use chonkfs_vfs::{VfsError, XattrMode};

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

    /// `getxattr`: `stored` is the volume's answer. For an inherited name its
    /// value is ignored and only its errors other than `NoAttribute` (a
    /// missing inode, say) pass through; other names get `stored` as is.
    pub(crate) fn value(
        &self,
        ino: u64,
        name: &[u8],
        stored: Result<Vec<u8>, VfsError>,
    ) -> Result<Vec<u8>, VfsError> {
        if !self.covers(name) {
            return stored;
        }
        match stored {
            Ok(_) | Err(VfsError::NoAttribute) => {
                self.effective(ino, name).ok_or(VfsError::NoAttribute)
            }
            Err(e) => Err(e),
        }
    }

    /// `listxattr`: the item's own names, then each inherited name it
    /// doesn't have (every item reports every inherited name exactly once).
    pub(crate) fn names(&self, mut names: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
        for (name, _) in &self.inherited {
            if !names.contains(name) {
                names.push(name.clone());
            }
        }
        names
    }

    /// `setxattr` of an inherited name on an inode the caller has checked
    /// exists. `mode` is judged against the effective value, so
    /// `XATTR_REPLACE` on an item that only inherits the name succeeds.
    pub(crate) fn set(
        &self,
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
        let exists = self.effective(ino, name).is_some();
        match mode {
            XattrMode::CreateOnly if exists => return Err(VfsError::Exists),
            XattrMode::ReplaceOnly if !exists => return Err(VfsError::NoAttribute),
            _ => {}
        }
        self.table().insert((ino, name.to_vec()), value.to_vec());
        Ok(())
    }

    /// `removexattr` of an inherited name on an inode the caller has checked
    /// exists: drops the value set through this mount, so the item reports
    /// the inherited one again. The inherited value itself can't be removed
    /// (`NoAttribute`), so nothing inside the volume can shed the image's
    /// quarantine.
    pub(crate) fn remove(&self, ino: u64, name: &[u8]) -> Result<(), VfsError> {
        if self.read_only {
            return Err(VfsError::ReadOnly);
        }
        match self.table().remove(&(ino, name.to_vec())) {
            Some(_) => Ok(()),
            None => Err(VfsError::NoAttribute),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const Q: &[u8] = b"com.apple.quarantine";
    const INHERITED: &[u8] = b"0081;1;x;";

    fn quarantined() -> InheritedXattrs {
        InheritedXattrs::new(vec![(Q.to_vec(), INHERITED.to_vec())], false)
    }

    #[test]
    fn a_stored_value_never_overrides_the_inherited_one() {
        let o = quarantined();
        // S4: the attacker's stored value (user-approved flags) is ignored.
        assert_eq!(
            o.value(1, Q, Ok(b"00c1;1;Safari;".to_vec())),
            Ok(INHERITED.to_vec())
        );
        assert_eq!(
            o.value(1, Q, Err(VfsError::NoAttribute)),
            Ok(INHERITED.to_vec())
        );
        assert_eq!(
            o.value(1, Q, Err(VfsError::NotFound)),
            Err(VfsError::NotFound),
            "a missing inode stays missing"
        );
        assert_eq!(
            o.value(1, b"user.x", Ok(b"own".to_vec())),
            Ok(b"own".to_vec())
        );
        assert_eq!(
            o.value(1, b"user.x", Err(VfsError::NoAttribute)),
            Err(VfsError::NoAttribute)
        );
    }

    #[test]
    fn values_set_through_the_mount_win_and_stay_per_item() {
        let o = quarantined();
        // Gatekeeper-style update: REPLACE on an item that only inherits.
        o.set(1, Q, b"00c1;2;gk;", XattrMode::ReplaceOnly).unwrap();
        assert_eq!(
            o.value(1, Q, Ok(b"stored".to_vec())),
            Ok(b"00c1;2;gk;".to_vec())
        );
        assert_eq!(
            o.value(2, Q, Ok(b"stored".to_vec())),
            Ok(INHERITED.to_vec())
        );
        assert_eq!(
            o.set(2, Q, b"x", XattrMode::CreateOnly),
            Err(VfsError::Exists),
            "the inherited value exists"
        );
        o.set(2, Q, b"y", XattrMode::Upsert).unwrap();
        assert_eq!(o.value(2, Q, Err(VfsError::NoAttribute)), Ok(b"y".to_vec()));
        // Removing reverts to the inherited value; it can't remove that.
        o.remove(1, Q).unwrap();
        assert_eq!(
            o.value(1, Q, Ok(b"stored".to_vec())),
            Ok(INHERITED.to_vec())
        );
        assert_eq!(o.remove(1, Q), Err(VfsError::NoAttribute));
        assert_eq!(
            o.set(3, Q, &vec![0; MAX_VALUE + 1], XattrMode::Upsert),
            Err(VfsError::AttributeTooLarge)
        );
    }

    #[test]
    fn a_read_only_mount_refuses_changes() {
        let o = InheritedXattrs::new(vec![(Q.to_vec(), INHERITED.to_vec())], true);
        assert_eq!(
            o.set(1, Q, b"x", XattrMode::Upsert),
            Err(VfsError::ReadOnly)
        );
        assert_eq!(o.remove(1, Q), Err(VfsError::ReadOnly));
        assert_eq!(o.value(1, Q, Ok(b"s".to_vec())), Ok(INHERITED.to_vec()));
    }

    #[test]
    fn names_list_each_inherited_name_once() {
        let o = quarantined();
        assert_eq!(
            o.names(vec![b"a".to_vec()]),
            vec![b"a".to_vec(), Q.to_vec()]
        );
        assert_eq!(
            o.names(vec![Q.to_vec(), b"a".to_vec()]),
            vec![Q.to_vec(), b"a".to_vec()]
        );
        let plain = InheritedXattrs::new(Vec::new(), false);
        assert!(!plain.covers(Q));
        assert_eq!(plain.names(vec![]), Vec::<Vec<u8>>::new());
        assert_eq!(plain.value(1, Q, Ok(b"s".to_vec())), Ok(b"s".to_vec()));
    }
}
