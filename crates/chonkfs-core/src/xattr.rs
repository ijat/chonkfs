//! Extended attributes: values live inline in `fs.xattr` rows.

use chonkfs_format::{XattrValue, xattr_key};
use chonkfs_vfs::{Ctx, Ino, VfsError, XattrMode};
use redb::ReadableTable;

use crate::checked::{Checked, KeyOrder};
use crate::error::{CoreError, Result, vfs};
use crate::inode::Working;
use crate::schema::{View, bounds, get_inode};
use crate::volume::Shared;

/// Longest attribute name, in bytes.
const MAX_NAME: usize = 255;
/// Largest attribute value; bigger ones (resource forks) are refused.
const MAX_VALUE: usize = 64 * 1024;

fn check_name(name: &[u8]) -> Result<()> {
    if name.is_empty() {
        return vfs(VfsError::InvalidArgument);
    }
    if name.len() > MAX_NAME {
        return vfs(VfsError::NameTooLong);
    }
    Ok(())
}

impl Shared {
    pub(crate) fn setxattr(
        &self,
        _ctx: &Ctx,
        ino: Ino,
        name: &[u8],
        value: &[u8],
        mode: XattrMode,
    ) -> Result<()> {
        check_name(name)?;
        if value.len() > MAX_VALUE {
            return vfs(VfsError::AttributeTooLarge);
        }
        let now = self.now()?;
        self.mutate(|t| {
            let mut w = Working::default();
            // The inode comes first, so a missing one is NotFound, not NoAttribute.
            w.edit(&t.inode, ino.0)?.ctime = now;
            let key = xattr_key(ino.0, name);
            let exists = t.xattr.get(key.as_slice())?.is_some();
            match mode {
                XattrMode::CreateOnly if exists => return vfs(VfsError::Exists),
                XattrMode::ReplaceOnly if !exists => return vfs(VfsError::NoAttribute),
                _ => {}
            }
            t.xattr.insert(
                key.as_slice(),
                XattrValue::Inline(value.to_vec()).encode().as_slice(),
            )?;
            w.flush(&mut t.inode)
        })
    }

    pub(crate) fn getxattr(&self, ino: Ino, name: &[u8]) -> Result<Vec<u8>> {
        check_name(name)?;
        let txn = self.read_txn()?;
        let v = View::open(&txn)?;
        get_inode(&v.inode, ino.0)?;
        let Some(row) = v.xattr.get(xattr_key(ino.0, name).as_slice())? else {
            return vfs(VfsError::NoAttribute);
        };
        let XattrValue::Inline(bytes) = XattrValue::decode(row.value())?;
        Ok(bytes)
    }

    pub(crate) fn listxattr(&self, ino: Ino) -> Result<Vec<Vec<u8>>> {
        let txn = self.read_txn()?;
        let v = View::open(&txn)?;
        get_inode(&v.inode, ino.0)?;
        let range = chonkfs_format::inode_range(ino.0);
        let mut names = Vec::new();
        let order = KeyOrder::new(format!("inode {}: xattr scan", ino.0), bounds(&range));
        for item in Checked::new(v.xattr.range::<&[u8]>(bounds(&range))?, order) {
            let (k, _) = item?;
            let (owner, name) = chonkfs_format::decode_xattr_key(k.value())?;
            if owner != ino.0 {
                return Err(CoreError::Corrupt(
                    "xattr row outside its inode range".into(),
                ));
            }
            names.push(name.to_vec());
        }
        Ok(names)
    }

    pub(crate) fn removexattr(&self, _ctx: &Ctx, ino: Ino, name: &[u8]) -> Result<()> {
        check_name(name)?;
        let now = self.now()?;
        self.mutate(|t| {
            let mut w = Working::default();
            w.edit(&t.inode, ino.0)?.ctime = now;
            if t.xattr.remove(xattr_key(ino.0, name).as_slice())?.is_none() {
                return vfs(VfsError::NoAttribute);
            }
            w.flush(&mut t.inode)
        })
    }
}
