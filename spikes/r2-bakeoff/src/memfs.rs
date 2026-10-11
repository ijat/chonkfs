//! In-memory POSIX-ish file system shared by every bake-off adapter, so the
//! benchmark measures mount-layer overhead only.

use std::collections::{BTreeMap, HashMap};
use std::sync::RwLock;
use std::time::SystemTime;

pub const ROOT: u64 = 1;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    File,
    Dir,
    Symlink,
}

#[derive(Clone, Copy, Debug)]
pub struct Attr {
    pub ino: u64,
    pub kind: Kind,
    pub mode: u32, // permission bits only
    pub nlink: u32,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    pub atime: SystemTime,
    pub mtime: SystemTime,
    pub ctime: SystemTime,
    pub crtime: SystemTime,
}

#[derive(Debug, Clone, Copy)]
pub enum Error {
    NoEnt,
    Exist,
    NotDir,
    IsDir,
    NotEmpty,
    Inval,
}

impl Error {
    pub fn errno(self) -> i32 {
        match self {
            Error::NoEnt => libc_errno::ENOENT,
            Error::Exist => libc_errno::EEXIST,
            Error::NotDir => libc_errno::ENOTDIR,
            Error::IsDir => libc_errno::EISDIR,
            Error::NotEmpty => libc_errno::ENOTEMPTY,
            Error::Inval => libc_errno::EINVAL,
        }
    }
}

mod libc_errno {
    pub const ENOENT: i32 = 2;
    pub const EEXIST: i32 = 17;
    pub const ENOTDIR: i32 = 20;
    pub const EISDIR: i32 = 21;
    pub const EINVAL: i32 = 22;
    pub const ENOTEMPTY: i32 = 66; // macOS value
}

pub type Result<T> = std::result::Result<T, Error>;

enum Content {
    File(Vec<u8>),
    Dir(BTreeMap<Vec<u8>, u64>),
    Symlink(Vec<u8>),
}

struct Node {
    attr: Attr,
    parent: u64,
    content: Content,
}

struct State {
    nodes: HashMap<u64, Node>,
    next: u64,
}

pub struct MemFs {
    s: RwLock<State>,
    uid: u32,
    gid: u32,
}

#[derive(Default)]
pub struct SetAttr {
    pub mode: Option<u32>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub size: Option<u64>,
    pub atime: Option<SystemTime>,
    pub mtime: Option<SystemTime>,
}

impl MemFs {
    pub fn new(uid: u32, gid: u32) -> Self {
        let now = SystemTime::now();
        let root = Node {
            attr: Attr { ino: ROOT, kind: Kind::Dir, mode: 0o755, nlink: 2, uid, gid, size: 0,
                         atime: now, mtime: now, ctime: now, crtime: now },
            parent: ROOT,
            content: Content::Dir(BTreeMap::new()),
        };
        let mut nodes = HashMap::new();
        nodes.insert(ROOT, root);
        Self { s: RwLock::new(State { nodes, next: ROOT + 1 }), uid, gid }
    }

    pub fn getattr(&self, ino: u64) -> Result<Attr> {
        self.s.read().unwrap().nodes.get(&ino).map(|n| n.attr).ok_or(Error::NoEnt)
    }

    pub fn parent(&self, ino: u64) -> Result<u64> {
        self.s.read().unwrap().nodes.get(&ino).map(|n| n.parent).ok_or(Error::NoEnt)
    }

    pub fn lookup(&self, dir: u64, name: &[u8]) -> Result<Attr> {
        let s = self.s.read().unwrap();
        if name == b"." {
            return s.nodes.get(&dir).map(|n| n.attr).ok_or(Error::NoEnt);
        }
        let d = s.nodes.get(&dir).ok_or(Error::NoEnt)?;
        if name == b".." {
            return Ok(s.nodes[&d.parent].attr);
        }
        let Content::Dir(ents) = &d.content else { return Err(Error::NotDir) };
        let ino = ents.get(name).ok_or(Error::NoEnt)?;
        Ok(s.nodes[ino].attr)
    }

    pub fn setattr(&self, ino: u64, sa: SetAttr) -> Result<Attr> {
        let mut s = self.s.write().unwrap();
        let n = s.nodes.get_mut(&ino).ok_or(Error::NoEnt)?;
        let now = SystemTime::now();
        if let Some(m) = sa.mode { n.attr.mode = m & 0o7777; }
        if let Some(u) = sa.uid { n.attr.uid = u; }
        if let Some(g) = sa.gid { n.attr.gid = g; }
        if let Some(sz) = sa.size {
            let Content::File(data) = &mut n.content else { return Err(Error::IsDir) };
            data.resize(sz as usize, 0);
            n.attr.size = sz;
            n.attr.mtime = now;
        }
        if let Some(t) = sa.atime { n.attr.atime = t; }
        if let Some(t) = sa.mtime { n.attr.mtime = t; }
        n.attr.ctime = now;
        Ok(n.attr)
    }

    pub fn read(&self, ino: u64, off: u64, len: usize) -> Result<(Vec<u8>, bool)> {
        let s = self.s.read().unwrap();
        let n = s.nodes.get(&ino).ok_or(Error::NoEnt)?;
        let Content::File(data) = &n.content else { return Err(Error::IsDir) };
        let start = (off as usize).min(data.len());
        let end = start.saturating_add(len).min(data.len());
        Ok((data[start..end].to_vec(), end == data.len()))
    }

    pub fn write(&self, ino: u64, off: u64, buf: &[u8]) -> Result<Attr> {
        let mut s = self.s.write().unwrap();
        let n = s.nodes.get_mut(&ino).ok_or(Error::NoEnt)?;
        let Content::File(data) = &mut n.content else { return Err(Error::IsDir) };
        let off = off as usize;
        if data.len() < off + buf.len() {
            data.resize(off + buf.len(), 0);
        }
        data[off..off + buf.len()].copy_from_slice(buf);
        let now = SystemTime::now();
        n.attr.size = data.len() as u64;
        n.attr.mtime = now;
        n.attr.ctime = now;
        Ok(n.attr)
    }

    pub fn create(&self, dir: u64, name: &[u8], kind: Kind, mode: u32, target: &[u8]) -> Result<Attr> {
        let mut s = self.s.write().unwrap();
        let ino = s.next;
        let d = s.nodes.get_mut(&dir).ok_or(Error::NoEnt)?;
        let Content::Dir(ents) = &mut d.content else { return Err(Error::NotDir) };
        if ents.contains_key(name) {
            return Err(Error::Exist);
        }
        ents.insert(name.to_vec(), ino);
        let now = SystemTime::now();
        d.attr.mtime = now;
        d.attr.ctime = now;
        if kind == Kind::Dir {
            d.attr.nlink += 1;
        }
        let (content, size, nlink) = match kind {
            Kind::File => (Content::File(Vec::new()), 0, 1),
            Kind::Dir => (Content::Dir(BTreeMap::new()), 0, 2),
            Kind::Symlink => (Content::Symlink(target.to_vec()), target.len() as u64, 1),
        };
        let attr = Attr { ino, kind, mode: mode & 0o7777, nlink, uid: self.uid, gid: self.gid, size,
                          atime: now, mtime: now, ctime: now, crtime: now };
        s.nodes.insert(ino, Node { attr, parent: dir, content });
        s.next += 1;
        Ok(attr)
    }

    /// `dir_only`: Some(true) = rmdir, Some(false) = unlink, None = either.
    pub fn remove(&self, dir: u64, name: &[u8], dir_only: Option<bool>) -> Result<()> {
        let mut s = self.s.write().unwrap();
        let ino = {
            let d = s.nodes.get(&dir).ok_or(Error::NoEnt)?;
            let Content::Dir(ents) = &d.content else { return Err(Error::NotDir) };
            *ents.get(name).ok_or(Error::NoEnt)?
        };
        Self::check_removable(&s, ino, dir_only)?;
        let is_dir = s.nodes[&ino].attr.kind == Kind::Dir;
        let d = s.nodes.get_mut(&dir).unwrap();
        if let Content::Dir(ents) = &mut d.content {
            ents.remove(name);
        }
        let now = SystemTime::now();
        d.attr.mtime = now;
        d.attr.ctime = now;
        if is_dir {
            d.attr.nlink -= 1;
        }
        s.nodes.remove(&ino);
        Ok(())
    }

    fn check_removable(s: &State, ino: u64, dir_only: Option<bool>) -> Result<()> {
        let n = &s.nodes[&ino];
        match (&n.content, dir_only) {
            (Content::Dir(_), Some(false)) => Err(Error::IsDir),
            (Content::Dir(e), _) if !e.is_empty() => Err(Error::NotEmpty),
            (Content::File(_) | Content::Symlink(_), Some(true)) => Err(Error::NotDir),
            _ => Ok(()),
        }
    }

    pub fn rename(&self, from_dir: u64, from: &[u8], to_dir: u64, to: &[u8]) -> Result<()> {
        let mut s = self.s.write().unwrap();
        let ino = match &s.nodes.get(&from_dir).ok_or(Error::NoEnt)?.content {
            Content::Dir(e) => *e.get(from).ok_or(Error::NoEnt)?,
            _ => return Err(Error::NotDir),
        };
        let moving_dir = s.nodes[&ino].attr.kind == Kind::Dir;
        let existing = match &s.nodes.get(&to_dir).ok_or(Error::NoEnt)?.content {
            Content::Dir(e) => e.get(to).copied(),
            _ => return Err(Error::NotDir),
        };
        if let Some(old) = existing {
            if old == ino {
                return Ok(());
            }
            Self::check_removable(&s, old, Some(moving_dir))?;
            if s.nodes[&old].attr.kind == Kind::Dir {
                s.nodes.get_mut(&to_dir).unwrap().attr.nlink -= 1;
            }
            s.nodes.remove(&old);
        }
        let now = SystemTime::now();
        for (d, add) in [(from_dir, false), (to_dir, true)] {
            let n = s.nodes.get_mut(&d).unwrap();
            if let Content::Dir(e) = &mut n.content {
                if add { e.insert(to.to_vec(), ino); } else { e.remove(from); }
            }
            if moving_dir && from_dir != to_dir {
                if add { n.attr.nlink += 1 } else { n.attr.nlink -= 1 }
            }
            n.attr.mtime = now;
            n.attr.ctime = now;
        }
        let n = s.nodes.get_mut(&ino).unwrap();
        n.parent = to_dir;
        n.attr.ctime = now;
        Ok(())
    }

    /// Entries in name order (no "." / "..").
    pub fn readdir(&self, dir: u64) -> Result<Vec<(Vec<u8>, Attr)>> {
        let s = self.s.read().unwrap();
        let d = s.nodes.get(&dir).ok_or(Error::NoEnt)?;
        let Content::Dir(ents) = &d.content else { return Err(Error::NotDir) };
        Ok(ents.iter().map(|(n, i)| (n.clone(), s.nodes[i].attr)).collect())
    }

    pub fn readlink(&self, ino: u64) -> Result<Vec<u8>> {
        let s = self.s.read().unwrap();
        match &s.nodes.get(&ino).ok_or(Error::NoEnt)?.content {
            Content::Symlink(t) => Ok(t.clone()),
            _ => Err(Error::Inval),
        }
    }
}
