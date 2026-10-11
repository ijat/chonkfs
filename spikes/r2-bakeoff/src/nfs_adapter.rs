//! NFSv3 loopback adapter (nfsserve) over MemFs.

use crate::memfs::{self, Attr, Kind, MemFs, SetAttr};
use async_trait::async_trait;
use nfsserve::nfs::*;
use nfsserve::vfs::{DirEntry, NFSFileSystem, ReadDirResult, VFSCapabilities};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub struct NfsFs(pub MemFs);

fn t3(t: SystemTime) -> nfstime3 {
    let d = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    nfstime3 { seconds: d.as_secs() as u32, nseconds: d.subsec_nanos() }
}

fn from_t3(t: &nfstime3) -> SystemTime {
    UNIX_EPOCH + Duration::new(t.seconds as u64, t.nseconds)
}

fn fattr(a: &Attr) -> fattr3 {
    fattr3 {
        ftype: match a.kind { Kind::File => ftype3::NF3REG, Kind::Dir => ftype3::NF3DIR, Kind::Symlink => ftype3::NF3LNK },
        mode: a.mode,
        nlink: a.nlink,
        uid: a.uid,
        gid: a.gid,
        size: a.size,
        used: a.size,
        rdev: specdata3::default(),
        fsid: 0,
        fileid: a.ino,
        atime: t3(a.atime),
        mtime: t3(a.mtime),
        ctime: t3(a.ctime),
    }
}

fn err(e: memfs::Error) -> nfsstat3 {
    match e {
        memfs::Error::NoEnt => nfsstat3::NFS3ERR_NOENT,
        memfs::Error::Exist => nfsstat3::NFS3ERR_EXIST,
        memfs::Error::NotDir => nfsstat3::NFS3ERR_NOTDIR,
        memfs::Error::IsDir => nfsstat3::NFS3ERR_ISDIR,
        memfs::Error::NotEmpty => nfsstat3::NFS3ERR_NOTEMPTY,
        memfs::Error::Inval => nfsstat3::NFS3ERR_INVAL,
    }
}

fn setattr_of(s: &sattr3) -> SetAttr {
    SetAttr {
        mode: match s.mode { set_mode3::mode(m) => Some(m), _ => None },
        uid: match s.uid { set_uid3::uid(u) => Some(u), _ => None },
        gid: match s.gid { set_gid3::gid(g) => Some(g), _ => None },
        size: match s.size { set_size3::size(z) => Some(z), _ => None },
        atime: match &s.atime {
            set_atime::SET_TO_CLIENT_TIME(t) => Some(from_t3(t)),
            set_atime::SET_TO_SERVER_TIME => Some(SystemTime::now()),
            _ => None,
        },
        mtime: match &s.mtime {
            set_mtime::SET_TO_CLIENT_TIME(t) => Some(from_t3(t)),
            set_mtime::SET_TO_SERVER_TIME => Some(SystemTime::now()),
            _ => None,
        },
    }
}

#[async_trait]
impl NFSFileSystem for NfsFs {
    fn capabilities(&self) -> VFSCapabilities { VFSCapabilities::ReadWrite }
    fn root_dir(&self) -> fileid3 { memfs::ROOT }

    async fn lookup(&self, dirid: fileid3, filename: &filename3) -> Result<fileid3, nfsstat3> {
        self.0.lookup(dirid, filename).map(|a| a.ino).map_err(err)
    }
    async fn getattr(&self, id: fileid3) -> Result<fattr3, nfsstat3> {
        self.0.getattr(id).map(|a| fattr(&a)).map_err(err)
    }
    async fn setattr(&self, id: fileid3, s: sattr3) -> Result<fattr3, nfsstat3> {
        self.0.setattr(id, setattr_of(&s)).map(|a| fattr(&a)).map_err(err)
    }
    async fn read(&self, id: fileid3, offset: u64, count: u32) -> Result<(Vec<u8>, bool), nfsstat3> {
        self.0.read(id, offset, count as usize).map_err(err)
    }
    async fn write(&self, id: fileid3, offset: u64, data: &[u8]) -> Result<fattr3, nfsstat3> {
        self.0.write(id, offset, data).map(|a| fattr(&a)).map_err(err)
    }
    async fn create(&self, dirid: fileid3, filename: &filename3, attr: sattr3) -> Result<(fileid3, fattr3), nfsstat3> {
        let mode = match attr.mode { set_mode3::mode(m) => m, _ => 0o644 };
        let a = self.0.create(dirid, filename, Kind::File, mode, b"").map_err(err)?;
        let a = self.0.setattr(a.ino, SetAttr { mode: None, ..setattr_of(&attr) }).map_err(err)?;
        Ok((a.ino, fattr(&a)))
    }
    async fn create_exclusive(&self, dirid: fileid3, filename: &filename3) -> Result<fileid3, nfsstat3> {
        self.0.create(dirid, filename, Kind::File, 0o644, b"").map(|a| a.ino).map_err(err)
    }
    async fn mkdir(&self, dirid: fileid3, dirname: &filename3) -> Result<(fileid3, fattr3), nfsstat3> {
        let a = self.0.create(dirid, dirname, Kind::Dir, 0o755, b"").map_err(err)?;
        Ok((a.ino, fattr(&a)))
    }
    async fn remove(&self, dirid: fileid3, filename: &filename3) -> Result<(), nfsstat3> {
        self.0.remove(dirid, filename, None).map_err(err)
    }
    async fn rename(&self, fd: fileid3, ff: &filename3, td: fileid3, tf: &filename3) -> Result<(), nfsstat3> {
        self.0.rename(fd, ff, td, tf).map_err(err)
    }
    async fn readdir(&self, dirid: fileid3, start_after: fileid3, max_entries: usize) -> Result<ReadDirResult, nfsstat3> {
        let all = self.0.readdir(dirid).map_err(err)?;
        let start = if start_after == 0 {
            0
        } else {
            all.iter().position(|(_, a)| a.ino == start_after).map(|p| p + 1).ok_or(nfsstat3::NFS3ERR_BAD_COOKIE)?
        };
        let entries: Vec<DirEntry> = all[start..].iter().take(max_entries)
            .map(|(n, a)| DirEntry { fileid: a.ino, name: n.clone().into(), attr: fattr(a) })
            .collect();
        let end = start + entries.len() >= all.len();
        Ok(ReadDirResult { entries, end })
    }
    async fn symlink(&self, dirid: fileid3, linkname: &filename3, target: &nfspath3, _attr: &sattr3) -> Result<(fileid3, fattr3), nfsstat3> {
        let a = self.0.create(dirid, linkname, Kind::Symlink, 0o755, target).map_err(err)?;
        Ok((a.ino, fattr(&a)))
    }
    async fn readlink(&self, id: fileid3) -> Result<nfspath3, nfsstat3> {
        self.0.readlink(id).map(|t| t.into()).map_err(err)
    }
}
