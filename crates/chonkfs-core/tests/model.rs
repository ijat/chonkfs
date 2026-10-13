//! Namespace model test: random operations over a small name alphabet
//! (case, `ß`/`ss`, and NFC/NFD twins) run against `Volume` and against a
//! simple in-memory tree that uses the same name-key function. After every
//! operation and again after a commit and reopen, listings, kinds, link
//! counts, sizes and `..` must agree.

#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::collections::BTreeMap;

use chonkfs_core::Volume;
use chonkfs_core::testing::reopen;
use chonkfs_format::name_key;
use chonkfs_vfs::{FileKind, Filesystem, Ino, RenameFlags, VfsError};
use common::*;
use proptest::prelude::*;

const NAMES: [&str; 9] = [
    "a", "A", "b", "\u{e9}", "e\u{301}", "\u{df}", "SS", "ss", "c",
];

type Id = usize;

#[derive(Clone, Debug)]
struct MNode {
    dir: bool,
    parent: Id,
    /// name key → (stored spelling, node)
    kids: BTreeMap<Vec<u8>, (String, Id)>,
}

struct Model {
    nodes: Vec<MNode>,
    case_sensitive: bool,
}

impl Model {
    fn new(case_sensitive: bool) -> Self {
        Self {
            nodes: vec![MNode {
                dir: true,
                parent: 0,
                kids: BTreeMap::new(),
            }],
            case_sensitive,
        }
    }

    fn key(&self, name: &str) -> Vec<u8> {
        name_key(name, self.case_sensitive)
    }

    fn live_dirs(&self) -> Vec<Id> {
        let mut out = vec![0];
        let mut i = 0;
        while i < out.len() {
            for (_, kid) in self.nodes[out[i]].kids.values() {
                if self.nodes[*kid].dir {
                    out.push(*kid);
                }
            }
            i += 1;
        }
        out.sort_unstable();
        out
    }

    fn inside(&self, moved: Id, mut cur: Id) -> bool {
        loop {
            if cur == moved {
                return true;
            }
            if cur == 0 {
                return false;
            }
            cur = self.nodes[cur].parent;
        }
    }

    fn add(&mut self, dir: Id, name: &str, node: Id) {
        let key = self.key(name);
        self.nodes[dir].kids.insert(key, (name.to_owned(), node));
    }

    fn create(&mut self, d: Id, name: &str, dir: bool) -> Result<Id, VfsError> {
        if self.nodes[d].kids.contains_key(&self.key(name)) {
            return Err(VfsError::Exists);
        }
        let id = self.nodes.len();
        self.nodes.push(MNode {
            dir,
            parent: if dir { d } else { 0 },
            kids: BTreeMap::new(),
        });
        self.add(d, name, id);
        Ok(id)
    }

    fn unlink(&mut self, d: Id, name: &str) -> Result<(), VfsError> {
        let key = self.key(name);
        let Some((_, id)) = self.nodes[d].kids.get(&key) else {
            return Err(VfsError::NotFound);
        };
        if self.nodes[*id].dir {
            return Err(VfsError::IsDir);
        }
        self.nodes[d].kids.remove(&key);
        Ok(())
    }

    fn rmdir(&mut self, d: Id, name: &str) -> Result<(), VfsError> {
        let key = self.key(name);
        let Some((_, id)) = self.nodes[d].kids.get(&key) else {
            return Err(VfsError::NotFound);
        };
        if !self.nodes[*id].dir {
            return Err(VfsError::NotDir);
        }
        if !self.nodes[*id].kids.is_empty() {
            return Err(VfsError::NotEmpty);
        }
        self.nodes[d].kids.remove(&key);
        Ok(())
    }

    fn link(&mut self, src: Id, dd: Id, name: &str) -> Result<(), VfsError> {
        if self.nodes[src].dir {
            return Err(VfsError::NotPermitted);
        }
        if self.nodes[dd].kids.contains_key(&self.key(name)) {
            return Err(VfsError::Exists);
        }
        self.add(dd, name, src);
        Ok(())
    }

    fn rename(
        &mut self,
        sd: Id,
        sn: &str,
        dd: Id,
        dn: &str,
        flags: RenameFlags,
    ) -> Result<(), VfsError> {
        let (skey, dkey) = (self.key(sn), self.key(dn));
        let Some((_, s)) = self.nodes[sd].kids.get(&skey).cloned() else {
            return Err(VfsError::NotFound);
        };
        let dst = self.nodes[dd].kids.get(&dkey).cloned();
        if flags.no_replace && dst.is_some() {
            return Err(VfsError::Exists);
        }
        if flags.exchange && dst.is_none() {
            return Err(VfsError::NotFound);
        }
        if let Some((dspell, d)) = &dst
            && *d == s
        {
            if sd == dd && skey == dkey && *dspell != dn {
                self.nodes[dd].kids.get_mut(&dkey).unwrap().0 = dn.to_owned();
            }
            return Ok(());
        }
        if flags.exchange {
            let (sspell, _) = self.nodes[sd].kids[&skey].clone();
            let (dspell, d) = dst.unwrap();
            if self.nodes[s].dir && self.inside(s, dd) {
                return Err(VfsError::InvalidArgument);
            }
            if self.nodes[d].dir && self.inside(d, sd) {
                return Err(VfsError::InvalidArgument);
            }
            self.nodes[sd].kids.insert(skey, (sspell, d));
            self.nodes[dd].kids.insert(dkey, (dspell, s));
            if self.nodes[s].dir {
                self.nodes[s].parent = dd;
            }
            if self.nodes[d].dir {
                self.nodes[d].parent = sd;
            }
            return Ok(());
        }
        let s_dir = self.nodes[s].dir;
        if let Some((_, d)) = &dst {
            match (s_dir, self.nodes[*d].dir) {
                (true, false) => return Err(VfsError::NotDir),
                (false, true) => return Err(VfsError::IsDir),
                (true, true) if !self.nodes[*d].kids.is_empty() => {
                    return Err(VfsError::NotEmpty);
                }
                _ => {}
            }
        }
        if s_dir && self.inside(s, dd) {
            return Err(VfsError::InvalidArgument);
        }
        self.nodes[sd].kids.remove(&skey);
        self.nodes[dd].kids.remove(&dkey);
        self.add(dd, dn, s);
        if s_dir {
            self.nodes[s].parent = dd;
        }
        Ok(())
    }

    fn file_links(&self, id: Id) -> u32 {
        self.live_dirs()
            .iter()
            .flat_map(|d| self.nodes[*d].kids.values())
            .filter(|(_, kid)| *kid == id)
            .count() as u32
    }
}

#[derive(Debug, Clone)]
enum Op {
    Create {
        d: usize,
        n: usize,
    },
    Mkdir {
        d: usize,
        n: usize,
    },
    Unlink {
        d: usize,
        n: usize,
    },
    Rmdir {
        d: usize,
        n: usize,
    },
    Link {
        sd: usize,
        sn: usize,
        dd: usize,
        dn: usize,
    },
    Rename {
        sd: usize,
        sn: usize,
        dd: usize,
        dn: usize,
        mode: u8,
    },
}

fn op() -> impl Strategy<Value = Op> {
    let (d, n) = (0..64usize, 0..NAMES.len());
    prop_oneof![
        3 => (d.clone(), n.clone()).prop_map(|(d, n)| Op::Create { d, n }),
        3 => (d.clone(), n.clone()).prop_map(|(d, n)| Op::Mkdir { d, n }),
        2 => (d.clone(), n.clone()).prop_map(|(d, n)| Op::Unlink { d, n }),
        2 => (d.clone(), n.clone()).prop_map(|(d, n)| Op::Rmdir { d, n }),
        2 => (d.clone(), n.clone(), d.clone(), n.clone())
            .prop_map(|(sd, sn, dd, dn)| Op::Link { sd, sn, dd, dn }),
        6 => (d.clone(), n.clone(), d, n, 0..3u8)
            .prop_map(|(sd, sn, dd, dn, mode)| Op::Rename { sd, sn, dd, dn, mode }),
    ]
}

struct Harness {
    model: Model,
    /// model node → inode
    ino: Vec<Ino>,
}

impl Harness {
    fn new(case_sensitive: bool) -> Self {
        Self {
            model: Model::new(case_sensitive),
            ino: vec![Ino::ROOT],
        }
    }

    fn pick_dir(&self, i: usize) -> Id {
        let dirs = self.model.live_dirs();
        dirs[i % dirs.len()]
    }

    fn apply(&mut self, v: &Volume, op: &Op) {
        match *op {
            Op::Create { d, n } => {
                let (d, name) = (self.pick_dir(d), NAMES[n % NAMES.len()]);
                let want = self.model.create(d, name, false);
                let got = v
                    .create(&CTX, self.ino[d], name.as_bytes(), 0o644, rw(), true)
                    .map(|(e, fh)| {
                        v.release(e.attr.ino, fh);
                        v.forget(e.attr.ino, 1);
                        e.attr.ino
                    });
                self.check_new(want, got, op);
            }
            Op::Mkdir { d, n } => {
                let (d, name) = (self.pick_dir(d), NAMES[n % NAMES.len()]);
                let want = self.model.create(d, name, true);
                let got = v.mkdir(&CTX, self.ino[d], name.as_bytes(), 0o755).map(|e| {
                    v.forget(e.attr.ino, 1);
                    e.attr.ino
                });
                self.check_new(want, got, op);
            }
            Op::Unlink { d, n } => {
                let (d, name) = (self.pick_dir(d), NAMES[n % NAMES.len()]);
                let want = self.model.unlink(d, name);
                let got = v.unlink(&CTX, self.ino[d], name.as_bytes());
                assert_eq!(got, want, "{op:?}");
            }
            Op::Rmdir { d, n } => {
                let (d, name) = (self.pick_dir(d), NAMES[n % NAMES.len()]);
                let want = self.model.rmdir(d, name);
                let got = v.rmdir(&CTX, self.ino[d], name.as_bytes());
                assert_eq!(got, want, "{op:?}");
            }
            Op::Link { sd, sn, dd, dn } => {
                let (sd, sname) = (self.pick_dir(sd), NAMES[sn % NAMES.len()]);
                let (dd, dname) = (self.pick_dir(dd), NAMES[dn % NAMES.len()]);
                let Some((_, src)) = self.model.nodes[sd]
                    .kids
                    .get(&self.model.key(sname))
                    .cloned()
                else {
                    return;
                };
                let want = self.model.link(src, dd, dname);
                let got = v
                    .link(&CTX, self.ino[src], self.ino[dd], dname.as_bytes())
                    .map(|e| v.forget(e.attr.ino, 1));
                assert_eq!(got, want, "{op:?}");
            }
            Op::Rename {
                sd,
                sn,
                dd,
                dn,
                mode,
            } => {
                let (sd, sname) = (self.pick_dir(sd), NAMES[sn % NAMES.len()]);
                let (dd, dname) = (self.pick_dir(dd), NAMES[dn % NAMES.len()]);
                let flags = RenameFlags {
                    no_replace: mode == 1,
                    exchange: mode == 2,
                };
                let want = self.model.rename(sd, sname, dd, dname, flags);
                let got = v.rename(
                    &CTX,
                    self.ino[sd],
                    sname.as_bytes(),
                    self.ino[dd],
                    dname.as_bytes(),
                    flags,
                );
                assert_eq!(got, want, "{op:?}");
            }
        }
    }

    fn check_new(&mut self, want: Result<Id, VfsError>, got: Result<Ino, VfsError>, op: &Op) {
        match (want, got) {
            (Ok(id), Ok(ino)) => {
                assert_eq!(id, self.ino.len());
                self.ino.push(ino);
            }
            (Err(w), Err(g)) => assert_eq!(g, w, "{op:?}"),
            (w, g) => panic!("{op:?}: model {w:?}, volume {g:?}"),
        }
    }

    fn compare(&self, v: &Volume, when: &str) {
        for d in self.model.live_dirs() {
            let node = &self.model.nodes[d];
            let want: Vec<(String, FileKind, Ino)> = node
                .kids
                .values()
                .map(|(name, id)| {
                    let kind = if self.model.nodes[*id].dir {
                        FileKind::Dir
                    } else {
                        FileKind::File
                    };
                    (name.clone(), kind, self.ino[*id])
                })
                .collect();
            let mut got = Vec::new();
            v.readdir(self.ino[d], None, 0, &mut |e| {
                got.push((String::from_utf8(e.name.clone()).unwrap(), e.kind, e.ino));
                true
            })
            .unwrap();
            assert_eq!(got[0].2, self.ino[d], "{when}: '.' of dir {d}");
            assert_eq!(got[1].2, self.ino[node.parent], "{when}: '..' of dir {d}");
            assert_eq!(&got[2..], &want[..], "{when}: listing of dir {d}");

            let a = attr(v, self.ino[d]);
            let child_dirs = node
                .kids
                .values()
                .filter(|(_, id)| self.model.nodes[*id].dir)
                .count() as u32;
            assert_eq!(a.nlink, 2 + child_dirs, "{when}: nlink of dir {d}");
            assert_eq!(a.size, node.kids.len() as u64, "{when}: size of dir {d}");
            assert_eq!(
                v.lookup(self.ino[d], b"..").unwrap().attr.ino,
                self.ino[node.parent],
                "{when}: lookup .. of dir {d}"
            );
            v.forget(self.ino[node.parent], 1);

            for (name, id) in node.kids.values() {
                let a = attr(v, self.ino[*id]);
                if self.model.nodes[*id].dir {
                    assert_eq!(a.kind, FileKind::Dir);
                } else {
                    assert_eq!(a.kind, FileKind::File);
                    assert_eq!(
                        a.nlink,
                        self.model.file_links(*id),
                        "{when}: nlink of file {id} ({name})"
                    );
                }
                assert_eq!(find(v, self.ino[d], name).unwrap().ino, self.ino[*id]);
            }
        }
    }
}

fn run(case_sensitive: bool, ops: &[Op]) {
    let f = fixture(case_sensitive);
    let mut h = Harness::new(case_sensitive);
    for (i, o) in ops.iter().enumerate() {
        h.apply(&f.vol, o);
        h.compare(&f.vol, &format!("after op {i} ({o:?})"));
    }
    f.vol.commit_now().unwrap();
    let (_, reopened) = reopen(f.disk.image(), &f.clock);
    h.compare(&reopened, "after reopen");
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(200))]

    #[test]
    fn case_insensitive_namespace_matches_the_model(ops in proptest::collection::vec(op(), 1..60)) {
        run(false, &ops);
    }

    #[test]
    fn case_sensitive_namespace_matches_the_model(ops in proptest::collection::vec(op(), 1..60)) {
        run(true, &ops);
    }
}
