//! Cross-OS image check (plan C4): an image written on one OS reads back
//! unchanged on the other.
//!
//! Gated: `#[ignore]`, `CHONKFS_MOUNT_TESTS=1` and `CHONKFS_CROSS_DIR=<dir>`.
//! On each OS run `cross_os_write`, which leaves `cross-<os>-import.chonk`
//! (made by `chonkfs import`), `cross-<os>-mount.chonk` (the same tree
//! written through a mount) and `cross-<os>-encrypted.chonk` (the same, on an
//! encrypted volume, with its `.key` file and its recovery code in `.code`;
//! both are for this test only) in the directory; copy those files across,
//! then run `cross_os_verify` on the other OS, which checks every
//! `cross-<other os>-*.chonk` in its directory against the tree this file
//! generates, an encrypted one once with its key file and once with its
//! code. It fails if it finds no image of each kind from the other OS (a
//! verifier that checks nothing would pass). Safety rules are in
//! `common/mod.rs`.
//!
//! ```text
//! CHONKFS_MOUNT_TESTS=1 CHONKFS_CROSS_DIR=<dir> cargo test -p chonkfs-cli \
//!     --test cross_os -- --ignored --test-threads=1 cross_os_write
//! ```
//!
//! Windows (M6) writes and verifies the part of the tree its mount can
//! carry: no symlink, no hard link and no extended attribute (Dokany's
//! mapping has no operation for them), so the tree an image holds depends on
//! the OS that wrote it ([`spec`]), and a Windows reader checks names,
//! kinds, sizes and contents of the files, and that the link names are there,
//! not what they point at.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, symlink};
use std::path::{Path, PathBuf};
use std::time::Duration;

use common::{Env, enabled, guarded, run_input, text};
#[cfg(unix)]
use rustix::fs::XattrFlags;

/// This OS's name in the image file names (`linux`, `macos`).
const THIS_OS: &str = std::env::consts::OS;

/// The name of the generated tree's folder inside each image.
const TREE: &str = "tree";

/// An extended attribute on `nested/deep/file.txt` (macOS and Linux writers).
#[cfg(unix)]
const XATTR_NAME: &str = "user.k";
#[cfg(unix)]
const XATTR_VALUE: &[u8] = b"cross-os value";

/// Bound for writing or reading the whole tree through a mount.
const TREE_BOUND: Duration = Duration::from_secs(120);

enum Kind {
    Dir,
    File(Vec<u8>),
    #[cfg_attr(windows, allow(dead_code))]
    Symlink(&'static str),
    /// A second name for the file at this path (a hard link).
    Hard(&'static str),
}

struct Item {
    path: String,
    kind: Kind,
}

/// Deterministic bytes (SplitMix64 from a fixed seed): incompressible, so
/// the image really holds them.
fn random_bytes(len: usize) -> Vec<u8> {
    let mut state: u64 = 0x5eed_c0de_cafe_f00d;
    let mut out = Vec::with_capacity(len + 8);
    while out.len() < len {
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        out.extend_from_slice(&(z ^ (z >> 31)).to_le_bytes());
    }
    out.truncate(len);
    out
}

/// The tree the writer on OS `writer` (`std::env::consts::OS`) builds and the
/// verifier expects of its images, parents before children. No two names in
/// one folder are the same name on a case-insensitive volume (the NFC and NFD
/// spellings sit in two folders). Windows leaves out the symlink and the hard
/// link pair, which it can't create.
fn spec(writer: &str) -> Vec<Item> {
    let file = |path: &str, data: &[u8]| Item {
        path: path.to_owned(),
        kind: Kind::File(data.to_vec()),
    };
    let dir = |path: &str| Item {
        path: path.to_owned(),
        kind: Kind::Dir,
    };
    let mut items = vec![
        file("MiXeD-Case.TxT", b"mixed case"),
        file("two  spaces in a name.txt", b"spaces"),
        dir("nfc"),
        file("nfc/caf\u{e9}.txt", b"precomposed"),
        dir("nfd"),
        file("nfd/cafe\u{301}.txt", b"decomposed"),
        dir("long"),
        file(&format!("long/{}", "n".repeat(255)), b"255 bytes"),
        file("empty", b""),
        file("random.bin", &random_bytes(3 << 20)),
        dir("nested"),
        dir("nested/deep"),
        file("nested/deep/file.txt", b"nested"),
    ];
    if writer != "windows" {
        items.extend([
            Item {
                path: "link".to_owned(),
                kind: Kind::Symlink("nested/deep/file.txt"),
            },
            file("hard-a", b"two names"),
            Item {
                path: "hard-b".to_owned(),
                kind: Kind::Hard("hard-a"),
            },
        ]);
    }
    items
}

/// Writes this OS's spec tree into `root` (created if missing).
fn build_tree(root: &Path) {
    fs::create_dir_all(root).unwrap();
    for item in spec(THIS_OS) {
        let at = root.join(&item.path);
        match &item.kind {
            Kind::Dir => fs::create_dir(&at).unwrap(),
            Kind::File(data) => fs::write(&at, data).unwrap(),
            #[cfg(unix)]
            Kind::Symlink(target) => symlink(target, &at).unwrap(),
            #[cfg(unix)]
            Kind::Hard(to) => fs::hard_link(root.join(to), &at).unwrap(),
            #[cfg(windows)]
            Kind::Symlink(_) | Kind::Hard(_) => unreachable!("no link in a Windows tree"),
        }
    }
    #[cfg(unix)]
    rustix::fs::setxattr(
        root.join("nested/deep/file.txt"),
        XATTR_NAME,
        XATTR_VALUE,
        XattrFlags::empty(),
    )
    .unwrap();
}

/// Every path under `dir` (relative, as bytes), links not followed.
fn walk(dir: &Path, rel: &[u8], out: &mut BTreeSet<Vec<u8>>) -> std::io::Result<()> {
    #[cfg(unix)]
    fn name_bytes(name: &OsStr) -> Vec<u8> {
        std::os::unix::ffi::OsStrExt::as_bytes(name).to_vec()
    }
    // Windows names are UTF-16; the spec's are all valid Unicode.
    #[cfg(windows)]
    fn name_bytes(name: &OsStr) -> Vec<u8> {
        name.to_str().expect("a Unicode name").as_bytes().to_vec()
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let mut path = rel.to_vec();
        if !path.is_empty() {
            path.push(b'/');
        }
        path.extend_from_slice(&name_bytes(&entry.file_name()));
        if entry.file_type()?.is_dir() {
            walk(&entry.path(), &path, out)?;
        }
        out.insert(path);
    }
    Ok(())
}

/// The bytes the spec gives `item`: its own, or those of the file a hard
/// link points at.
fn contents(specs: &[Item], item: &Item) -> Vec<u8> {
    match &item.kind {
        Kind::File(data) => data.clone(),
        Kind::Hard(to) => specs
            .iter()
            .find(|i| i.path == *to)
            .map(|i| contents(specs, i))
            .unwrap_or_default(),
        Kind::Dir | Kind::Symlink(_) => Vec::new(),
    }
}

/// Every way `root` differs from the tree the OS `writer` builds; empty when
/// it is exactly that tree: names byte for byte, kinds, sizes, contents, link
/// targets, link counts and the extended attribute (a Windows reader checks
/// only that the link names are there, and files' sizes and contents).
fn differences(root: &Path, writer: &str) -> Vec<String> {
    let mut bad = Vec::new();
    let mut actual = BTreeSet::new();
    if let Err(e) = walk(root, &[], &mut actual) {
        return vec![format!("listing {}: {e}", root.display())];
    }
    let specs = spec(writer);
    let items = &specs;
    let expected: BTreeSet<Vec<u8>> = items.iter().map(|i| i.path.clone().into_bytes()).collect();
    for extra in actual.difference(&expected) {
        bad.push(format!(
            "unexpected name {:?}",
            String::from_utf8_lossy(extra)
        ));
    }
    for missing in expected.difference(&actual) {
        bad.push(format!(
            "missing name {:?}",
            String::from_utf8_lossy(missing)
        ));
    }
    #[cfg(unix)]
    let hard_pair = |path: &str| path == "hard-a" || path == "hard-b";
    for item in items {
        let at = root.join(&item.path);
        let Ok(meta) = fs::symlink_metadata(&at) else {
            continue; // reported as missing above
        };
        let p = &item.path;
        match &item.kind {
            Kind::Dir => {
                if !meta.is_dir() {
                    bad.push(format!("{p}: not a directory"));
                }
            }
            Kind::File(_) | Kind::Hard(_) if meta.is_file() => {
                let want = contents(&specs, item);
                let got = fs::read(&at).unwrap_or_default();
                if meta.len() != want.len() as u64 {
                    bad.push(format!(
                        "{p}: size {} instead of {}",
                        meta.len(),
                        want.len()
                    ));
                }
                if got != want {
                    bad.push(format!("{p}: contents differ"));
                }
                #[cfg(unix)]
                {
                    let links = if hard_pair(p) { 2 } else { 1 };
                    if meta.nlink() != links {
                        bad.push(format!("{p}: {} links instead of {links}", meta.nlink()));
                    }
                }
            }
            Kind::File(_) | Kind::Hard(_) => bad.push(format!("{p}: not a regular file")),
            // Windows shows a link as a file; the name is all it can check.
            #[cfg(windows)]
            Kind::Symlink(_) => {}
            #[cfg(unix)]
            Kind::Symlink(target) => match fs::read_link(&at) {
                Ok(t)
                    if std::os::unix::ffi::OsStrExt::as_bytes(t.as_os_str())
                        == target.as_bytes() => {}
                Ok(t) => bad.push(format!("{p}: points to {t:?} instead of {target:?}")),
                Err(e) => bad.push(format!("{p}: not a symlink ({e})")),
            },
        }
    }
    #[cfg(unix)]
    {
        let (a, b) = (root.join("hard-a"), root.join("hard-b"));
        if let (Ok(a), Ok(b)) = (fs::symlink_metadata(a), fs::symlink_metadata(b))
            && a.ino() != b.ino()
        {
            bad.push("hard-a and hard-b are not the same file".to_owned());
        }
        // A Windows writer's tree carries no attribute.
        if writer != "windows" {
            let mut buf = [0u8; 64];
            match rustix::fs::getxattr(root.join("nested/deep/file.txt"), XATTR_NAME, &mut buf[..])
            {
                Ok(n) if &buf[..n] == XATTR_VALUE => {}
                Ok(n) => bad.push(format!("{XATTR_NAME}: {:?} instead", &buf[..n])),
                Err(e) => bad.push(format!("{XATTR_NAME}: {e}")),
            }
        }
    }
    bad
}

fn assert_tree(root: PathBuf, writer: &str) {
    let bad = differences(&root, writer);
    assert!(
        bad.is_empty(),
        "{} differs from the generated tree:\n{}",
        root.display(),
        bad.join("\n")
    );
}

/// The directory the images are written to and read from.
fn cross_dir() -> PathBuf {
    let dir = std::env::var_os("CHONKFS_CROSS_DIR")
        .expect("set CHONKFS_CROSS_DIR to a directory for the cross-<os>-*.chonk images");
    let dir = PathBuf::from(dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
#[ignore = "mounts volumes: CHONKFS_MOUNT_TESTS=1, CHONKFS_CROSS_DIR, --ignored --test-threads=1"]
fn cross_os_write() {
    if !enabled() {
        return;
    }
    let out = cross_dir();
    let env = Env::new();

    // The tree through `chonkfs import`: it lands as /tree.
    let src = env.dir().join(TREE);
    build_tree(&src);
    let img = env.image("import");
    let o = env.chonkfs(&["import".as_ref(), img.as_os_str(), src.as_os_str()]);
    assert_eq!(o.status.code(), Some(0), "import: {o:?}");
    env.assert_check_clean(&img);
    let target = out.join(format!("cross-{THIS_OS}-import.chonk"));
    fs::copy(&img, &target).unwrap();
    eprintln!(
        "wrote {} ({} bytes)",
        target.display(),
        fs::metadata(&target).unwrap().len()
    );

    // The same tree through a mount.
    let img = env.image("mount");
    let mp = env.mountpoint();
    env.mount_bg(&img, &mp, &[]);
    let root = mp.join(TREE);
    guarded("write the tree through the mount", TREE_BOUND, move || {
        build_tree(&root)
    });
    let o = env.eject(&mp);
    assert_eq!(o.status.code(), Some(0), "eject: {o:?}");
    env.assert_check_clean(&img);
    let target = out.join(format!("cross-{THIS_OS}-mount.chonk"));
    fs::copy(&img, &target).unwrap();
    eprintln!(
        "wrote {} ({} bytes)",
        target.display(),
        fs::metadata(&target).unwrap().len()
    );

    write_encrypted(&env, &out);
}

/// The tree through a mount of a new encrypted volume, left in `out` with the
/// key file and the recovery code that open it.
fn write_encrypted(env: &Env, out: &Path) {
    let target = out.join(format!("cross-{THIS_OS}-encrypted.chonk"));
    let key = target.with_extension("key");
    // Its own file from an earlier run: a new key file replaces nothing.
    if let Err(e) = fs::remove_file(&key) {
        assert_eq!(e.kind(), std::io::ErrorKind::NotFound, "{e}");
    }
    let img = env.dir().join("encrypted.chonk");
    let o = env.chonkfs(&[
        "create".as_ref(),
        "--encrypt".as_ref(),
        "--new-key-file".as_ref(),
        key.as_os_str(),
        img.as_os_str(),
    ]);
    assert_eq!(o.status.code(), Some(0), "create: {o:?}");
    let code = text(&o.stdout)
        .lines()
        .skip_while(|l| !l.starts_with("recovery code, shown only now"))
        .nth(1)
        .expect("create prints the recovery code")
        .trim()
        .to_owned();
    fs::write(target.with_extension("code"), &code).unwrap();

    let mp = env.mountpoint();
    env.mount_bg(&img, &mp, &["--key-file", key.to_str().unwrap()]);
    let root = mp.join(TREE);
    guarded("write the tree through the mount", TREE_BOUND, move || {
        build_tree(&root)
    });
    let o = env.eject(&mp);
    assert_eq!(o.status.code(), Some(0), "eject: {o:?}");
    assert_check_clean_with_key(env, &img, &key);
    fs::copy(&img, &target).unwrap();
    eprintln!(
        "wrote {} ({} bytes)",
        target.display(),
        fs::metadata(&target).unwrap().len()
    );
}

/// [`Env::assert_check_clean`] for an encrypted volume and its key file.
fn assert_check_clean_with_key(env: &Env, image: &Path, key: &Path) {
    let o = env.chonkfs(&[
        "check".as_ref(),
        "--key-file".as_ref(),
        key.as_os_str(),
        image.as_os_str(),
    ]);
    let out = text(&o.stdout);
    assert_eq!(o.status.code(), Some(0), "check: {out}{}", text(&o.stderr));
    assert!(out.contains("state     closed cleanly"), "{out}");
    assert!(out.ends_with("OK\n"), "{out}");
}

/// One way in to an encrypted volume.
enum Way<'a> {
    KeyFile(&'a Path),
    Code(&'a str),
}

/// Checks and reads the encrypted `image` another OS wrote, by one way in.
fn verify_encrypted(env: &Env, image: &Path, way: &Way, writer: &str) {
    let mount_point = env.mountpoint();
    let with_way = |args: &[&str], after: &[&Path]| {
        let mut cmd = env.command();
        cmd.args(args);
        match way {
            Way::KeyFile(key) => cmd.arg("--key-file").arg(key),
            Way::Code(_) => cmd.arg("--recovery-code"),
        };
        cmd.arg(image).args(after);
        let typed = match way {
            Way::KeyFile(_) => "",
            Way::Code(code) => code,
        };
        run_input(&mut cmd, typed.as_bytes())
    };

    let o = with_way(&["check"], &[]);
    let out = text(&o.stdout);
    assert_eq!(o.status.code(), Some(0), "check: {out}{}", text(&o.stderr));
    assert!(out.ends_with("OK\n"), "{out}");

    let o = with_way(&["mount", "--readonly"], &[&mount_point]);
    assert_eq!(o.status.code(), Some(0), "mount: {o:?}");
    let root = mount_point.join(TREE);
    let writer = writer.to_owned();
    guarded("read the tree through the mount", TREE_BOUND, move || {
        assert_tree(root, &writer)
    });
    let o = env.eject(&mount_point);
    assert_eq!(o.status.code(), Some(0), "eject: {o:?}");
}

/// The OS that wrote `image` (`cross-<os>-<kind>.chonk`).
fn writer_of(image: &Path) -> String {
    let name = image.file_name().unwrap().to_string_lossy().into_owned();
    name.strip_prefix("cross-")
        .and_then(|n| n.split_once('-'))
        .map(|(os, _)| os.to_owned())
        .unwrap_or_else(|| panic!("{name} is not a cross-<os>-<kind>.chonk image"))
}

/// The `cross-<os>-<kind>.chonk` files in `dir` from an OS other than this
/// one.
fn other_os_images(dir: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            let name = p.file_name().unwrap().to_string_lossy().into_owned();
            name.strip_prefix("cross-")
                .and_then(|n| n.strip_suffix(".chonk"))
                .and_then(|n| n.split_once('-'))
                .is_some_and(|(os, _)| os != THIS_OS)
        })
        .collect();
    found.sort();
    found
}

#[test]
#[ignore = "mounts volumes: CHONKFS_MOUNT_TESTS=1, CHONKFS_CROSS_DIR, --ignored --test-threads=1"]
fn cross_os_verify() {
    if !enabled() {
        return;
    }
    let dir = cross_dir();
    let images = other_os_images(&dir);
    for kind in ["import", "mount", "encrypted"] {
        assert!(
            images
                .iter()
                .any(|p| p.to_string_lossy().ends_with(&format!("-{kind}.chonk"))),
            "no cross-<other os>-{kind}.chonk in {}: run cross_os_write on the other OS and copy \
             its images here (found {images:?})",
            dir.display()
        );
    }
    let env = Env::new();
    for image in images {
        // Work on a copy: the transported file stays as it came.
        let copy = env.dir().join(image.file_name().unwrap());
        fs::copy(&image, &copy).unwrap();
        let writer = writer_of(&image);
        if image.to_string_lossy().ends_with("-encrypted.chonk") {
            // Without a way in it stays closed: exit 20, "a key is needed".
            assert_eq!(env.check(&copy).status.code(), Some(20));
            let key = image.with_extension("key");
            let code = fs::read_to_string(image.with_extension("code")).unwrap();
            for way in [Way::KeyFile(&key), Way::Code(&code)] {
                verify_encrypted(&env, &copy, &way, &writer);
            }
            eprintln!(
                "verified {} with its key file and its code",
                image.display()
            );
            continue;
        }
        env.assert_check_clean(&copy);
        let mp = env.mountpoint();
        env.mount_bg(&copy, &mp, &["--readonly"]);
        let root = mp.join(TREE);
        guarded("read the tree through the mount", TREE_BOUND, move || {
            assert_tree(root, &writer)
        });
        let o = env.eject(&mp);
        assert_eq!(o.status.code(), Some(0), "eject: {o:?}");
        eprintln!("verified {}", image.display());
    }
}

/// A named change to a tree and the text its report must mention.
type Mutation<'a> = (&'a str, Box<dyn Fn(&Path)>, &'a str);

/// The verifier is an instrument: it must report each kind of difference,
/// and nothing for the tree itself.
#[test]
fn the_verifier_reports_every_kind_of_difference() {
    let probe = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    {
        let root = probe.path().join("probe");
        fs::create_dir(&root).unwrap();
        if let Err(e) = rustix::fs::setxattr(&root, XATTR_NAME, b"x", XattrFlags::empty()) {
            eprintln!("skipped: this temp dir takes no {XATTR_NAME} attribute ({e})");
            return;
        }
    }

    let fresh = |name: &str| {
        let root = probe.path().join(name);
        build_tree(&root);
        root
    };
    assert_eq!(differences(&fresh("exact"), THIS_OS), Vec::<String>::new());

    #[cfg_attr(windows, allow(unused_mut))]
    let mut cases: Vec<Mutation> = vec![
        (
            "extra name",
            Box::new(|r| fs::write(r.join("extra"), b"x").unwrap()),
            "unexpected name",
        ),
        (
            "missing name",
            Box::new(|r| fs::remove_file(r.join("empty")).unwrap()),
            "missing name",
        ),
        (
            "one byte",
            Box::new(|r| {
                let at = r.join("random.bin");
                let mut data = fs::read(&at).unwrap();
                data[1 << 20] ^= 1;
                fs::write(at, data).unwrap();
            }),
            "random.bin: contents differ",
        ),
        (
            "size",
            Box::new(|r| fs::write(r.join("MiXeD-Case.TxT"), b"mixed").unwrap()),
            "size",
        ),
        (
            "case",
            Box::new(|r| fs::rename(r.join("MiXeD-Case.TxT"), r.join("mixed-case.txt")).unwrap()),
            "missing name",
        ),
        (
            "normalization",
            Box::new(|r| {
                fs::rename(r.join("nfc/caf\u{e9}.txt"), r.join("nfc/cafe\u{301}.txt")).unwrap()
            }),
            "missing name",
        ),
    ];
    // only-on: macos, linux: links and extended attributes exist only in the trees macOS and Linux write
    #[cfg(unix)]
    cases.extend([
        (
            "link target",
            Box::new(|r: &Path| {
                fs::remove_file(r.join("link")).unwrap();
                symlink("nested", r.join("link")).unwrap();
            }) as Box<dyn Fn(&Path)>,
            "link: points to",
        ),
        (
            "hard link",
            Box::new(|r: &Path| {
                fs::remove_file(r.join("hard-b")).unwrap();
                fs::write(r.join("hard-b"), b"two names").unwrap();
            }),
            "links instead of 2",
        ),
        (
            "attribute",
            Box::new(|r: &Path| {
                rustix::fs::removexattr(r.join("nested/deep/file.txt"), XATTR_NAME).unwrap()
            }),
            "user.k",
        ),
    ]);
    for (name, mutate, expect) in cases {
        let root = fresh(name);
        mutate(&root);
        let bad = differences(&root, THIS_OS);
        assert!(
            bad.iter().any(|b| b.contains(expect)),
            "{name}: expected a difference mentioning {expect:?}, got {bad:?}"
        );
    }
}
