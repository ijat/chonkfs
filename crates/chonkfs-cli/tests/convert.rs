//! `chonkfs encrypt` and `chonkfs decrypt`: whatever happens to a conversion,
//! the image's name leads to the whole old volume or the whole new one.
//!
//! Debug builds of chonkfs stop or fail a conversion at a named stage when
//! `CHONKFS_TEST_CONVERT` asks for it (`src/convert/stage.rs`). Nothing here
//! serves a mount but the one gated test, so the processes may be killed.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Output, Stdio};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use chonkfs_core::{Volume, VolumeOptions};
use chonkfs_crypt::{KeyFile, Unlock};
use chonkfs_meta::Meta;
use chonkfs_store::{FileBacking, OpenOptions, Store};
use chonkfs_vfs::{Ctx, Filesystem, Ino, OpenFlags};
use common::{BOUND, Env, POLL, run_bounded, run_input, text, wait_child};

const HOOK: &str = "CHONKFS_TEST_CONVERT";
/// What the rename of the swap does instead (same file).
const RENAME: &str = "CHONKFS_TEST_CONVERT_RENAME";
/// Every stage before the swap, in order, and the one after it.
const BEFORE: [&str; 7] = [
    "keyed", "created", "copying", "copied", "checked", "dressed", "swapping",
];
const AFTER: &str = "swapped";

/// Bytes that don't compress, the same each run.
fn noise(len: usize) -> Vec<u8> {
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    std::iter::repeat_with(|| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state.to_le_bytes()
    })
    .flatten()
    .take(len)
    .collect()
}

/// An image with one squeezed text file and one file as it was imported.
struct Fixture {
    env: Env,
    image: PathBuf,
    key: PathBuf,
    files: Vec<(&'static str, Vec<u8>)>,
}

impl Fixture {
    fn new() -> Self {
        Self::with(&[])
    }

    fn with(create: &[&str]) -> Self {
        let env = Env::new();
        let image = env.image_with("v", create);
        let keys = env.dir().join("keys");
        fs::create_dir(&keys).unwrap();
        let files = vec![
            ("text", b"the same words again and again\n".repeat(20_000)),
            ("noise", noise(700_000)),
        ];
        for (name, content) in &files {
            let source = env.dir().join(name);
            fs::write(&source, content).unwrap();
            let o = env.chonkfs(&["import".as_ref(), image.as_os_str(), source.as_os_str()]);
            assert_exit(&o, 0, "imported");
            if *name == "text" {
                assert_exit(&env.chonkfs(&[Path::new("squeeze"), &image]), 0, "squeezed");
            }
        }
        let key = keys.join("v.key");
        Self {
            env,
            image,
            key,
            files,
        }
    }

    fn temporary(&self) -> PathBuf {
        self.env.dir().join("v.chonk.converting")
    }

    /// `encrypt IMAGE` with a new key file and no recovery code.
    fn encrypt(&self) -> Command {
        let mut cmd = self.env.command();
        let how = if self.key.exists() {
            "--use-key-file"
        } else {
            "--new-key-file"
        };
        cmd.arg("encrypt")
            .arg(&self.image)
            .arg(how)
            .arg(&self.key)
            .arg("--no-recovery-code");
        cmd
    }

    fn decrypt(&self) -> Command {
        let mut cmd = self.env.command();
        cmd.arg("decrypt")
            .arg(&self.image)
            .arg("--key-file")
            .arg(&self.key);
        cmd
    }

    /// The command that turns the volume from `encrypted` or not into the
    /// other.
    fn convert(&self, encrypted: bool) -> Command {
        if encrypted {
            self.decrypt()
        } else {
            self.encrypt()
        }
    }

    /// The image opens as `encrypted` says and in no other way, is clean and
    /// holds every file; nothing else is left beside it.
    fn assert_whole(&self, encrypted: bool) {
        self.assert_opens(encrypted);
        assert!(!self.temporary().exists(), "a .converting file is left");
    }

    fn assert_opens(&self, encrypted: bool) {
        self.assert_holds_all(&self.image, encrypted);
    }

    fn assert_holds_all(&self, image: &Path, encrypted: bool) {
        let mut check = self.env.command();
        check.arg("check").arg(image);
        let bare = run_bounded(&mut check);
        if encrypted {
            assert_eq!(bare.status.code(), Some(20), "{bare:?}");
            check.arg("--key-file").arg(&self.key);
            assert_exit(&run_bounded(&mut check), 0, "\nOK\n");
        } else {
            assert_exit(&bare, 0, "\nOK\n");
        }
        for (name, content) in &self.files {
            let read = read_file(image, encrypted.then_some(&self.key), name);
            assert!(read == *content, "{name} differs");
        }
    }
}

/// A file this test has open and locked. Dropping it gives the lock up for
/// good: a process that another test is starting right now has a copy of every
/// open file until it runs its program, and closing this one alone would leave
/// the lock with that copy for as long.
struct Held(File);

impl Held {
    /// Opens and locks `path` as a writer or a reader of an image does.
    fn new(path: &Path, writable: bool) -> Self {
        let file = File::options().read(true).write(writable).open(path);
        let file = file.unwrap();
        if writable {
            file.try_lock().unwrap();
        } else {
            file.try_lock_shared().unwrap();
        }
        Self(file)
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        self.0.unlock().unwrap();
    }
}

/// The content of `/name`, read through the core.
fn read_file(image: &Path, key: Option<&PathBuf>, name: &str) -> Vec<u8> {
    let file = File::open(image).unwrap();
    let backing = FileBacking::from_file(file.try_clone().unwrap(), false).unwrap();
    // The lock is `file`'s now too, and goes with it.
    let _held = Held(file);
    let opts = OpenOptions {
        writable: false,
        rollback: 0,
    };
    let (store, _) = match key {
        Some(key) => {
            let way = Unlock::KeyFile(KeyFile::read(key).unwrap());
            Store::open_with(backing, opts, &way).unwrap()
        }
        None => Store::open(backing, opts).unwrap(),
    };
    let meta = Meta::open(Arc::new(store)).unwrap();
    let volume = Volume::open(meta, VolumeOptions::default()).unwrap();
    let ctx = Ctx::default();
    let entry = volume.lookup(Ino::ROOT, name.as_bytes()).unwrap();
    let flags = OpenFlags {
        read: true,
        ..OpenFlags::default()
    };
    let ino = entry.attr.ino;
    let fh = volume.open(&ctx, ino, flags).unwrap();
    let mut all = Vec::new();
    loop {
        let piece = volume
            .read(ino, Some(fh), all.len() as u64, 1 << 16)
            .unwrap();
        if piece.is_empty() {
            break;
        }
        all.extend_from_slice(&piece);
    }
    volume.release(ino, fh);
    all
}

fn assert_exit(o: &Output, code: i32, needle: &str) {
    assert_eq!(o.status.code(), Some(code), "{o:?}");
    let said = format!("{}{}", text(&o.stdout), text(&o.stderr));
    assert!(said.contains(needle), "no {needle:?} in {said}");
}

/// A conversion that runs beside the test. Dropping it ends it.
struct Running {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Receiver<String>,
    errors: Receiver<String>,
}

impl Running {
    fn start(mut cmd: Command) -> Self {
        // Its own group, so that nothing sent to the test's reaches it.
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        fn lines(from: impl std::io::Read + Send + 'static) -> Receiver<String> {
            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || {
                for line in BufReader::new(from).lines().map_while(Result::ok) {
                    if tx.send(line).is_err() {
                        break;
                    }
                }
            });
            rx
        }
        Self {
            stdin: child.stdin.take(),
            lines: lines(child.stdout.take().unwrap()),
            errors: lines(child.stderr.take().unwrap()),
            child,
        }
    }

    /// Starts `cmd` and returns once it is paused at `stage`.
    fn paused(mut cmd: Command, stage: &str, marker: &Path) -> Self {
        cmd.env(HOOK, format!("pause:{stage}:{}", marker.display()));
        let mut running = Self::start(cmd);
        running.wait_for(marker);
        running
    }

    /// Waits until it paused and made `marker`.
    fn wait_for(&mut self, marker: &Path) {
        let end = Instant::now() + BOUND;
        while !marker.exists() {
            if let Some(status) = self.child.try_wait().unwrap() {
                panic!("ended before it paused: {status}: {}", self.errors());
            }
            assert!(Instant::now() < end, "it never paused");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn line(&self) -> String {
        self.lines.recv_timeout(BOUND).expect("no line")
    }

    fn say(&mut self, line: &str) {
        writeln!(self.stdin.as_mut().unwrap(), "{line}").unwrap();
    }

    /// Ends its standard input.
    fn hang_up(&mut self) {
        self.stdin = None;
    }

    fn code(&mut self) -> Option<i32> {
        wait_child(&mut self.child).expect("still running").code()
    }

    /// What it wrote to standard error; call it once it ended.
    fn errors(&self) -> String {
        self.errors.iter().collect::<Vec<_>>().join("\n")
    }

    /// Ends it as a crash would.
    fn kill(mut self) {
        self.child.kill().unwrap();
        wait_child(&mut self.child).expect("killed and still there");
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn a_volume_is_encrypted_and_decrypted_under_its_name() {
    let f = Fixture::new();
    f.assert_whole(false);
    let o = run_bounded(&mut f.encrypt());
    assert_exit(&o, 0, "encrypted ");
    assert_exit(
        &o,
        0,
        "backups, snapshots, other copies and freed disk blocks",
    );
    assert_exit(&o, 0, "encrypt a volume before you store it there");
    assert!(!text(&o.stdout).contains("recovery code, shown"), "{o:?}");
    f.assert_whole(true);

    // Again: refused as it is, by either command, with nothing made.
    let other = f.env.dir().join("keys/other.key");
    let mut again = f.env.command();
    again
        .arg("encrypt")
        .arg(&f.image)
        .arg("--new-key-file")
        .arg(&other);
    assert_exit(&run_bounded(&mut again), 2, "is already encrypted");
    assert!(!other.exists());

    let o = run_bounded(f.env.command().arg("decrypt").arg(&f.image));
    assert_eq!(o.status.code(), Some(20), "{o:?}");
    assert_exit(&run_bounded(&mut f.decrypt()), 0, "decrypted ");
    f.assert_whole(false);
    assert_exit(&run_bounded(&mut f.decrypt()), 2, "is not encrypted");
    let o = run_bounded(f.env.command().arg("decrypt").arg(&f.image));
    assert_exit(&o, 2, "is not encrypted");
    f.assert_whole(false);
}

#[test]
fn the_recovery_code_is_shown_once_and_must_be_confirmed() {
    let f = Fixture::new();
    let before = fs::read(&f.image).unwrap();
    let mut cmd = f.env.command();
    cmd.arg("encrypt")
        .arg(&f.image)
        .arg("--new-key-file")
        .arg(&f.key);
    for answer in ["", "no\n"] {
        let o = run_input(&mut cmd, answer.as_bytes());
        assert_exit(&o, 2, "was not confirmed");
        assert_exit(&o, 2, "was made and is kept");
        assert_exit(&o, 2, "code just shown opens nothing");
        assert!(fs::read(&f.image).unwrap() == before);
        fs::remove_file(&f.key).unwrap();
    }
    let o = run_input(&mut cmd, b"yes\n");
    assert_exit(&o, 0, "encrypted ");
    let out = text(&o.stdout);
    let mut lines = out.lines();
    lines.find(|l| l.contains("shown only now")).unwrap();
    let code = lines.next().unwrap().trim();
    let mut check = f.env.command();
    check.args(["check", "--recovery-code"]).arg(&f.image);
    assert_exit(&run_input(&mut check, code.as_bytes()), 0, "\nOK\n");
    f.assert_whole(true);

    // And the code decrypts.
    let mut decrypt = f.env.command();
    decrypt.args(["decrypt", "--recovery-code"]).arg(&f.image);
    assert_exit(&run_input(&mut decrypt, code.as_bytes()), 0, "decrypted ");
    f.assert_whole(false);
}

#[test]
fn what_cannot_be_converted_is_refused_before_anything_is_made() {
    let f = Fixture::new();
    let before = fs::read(&f.image).unwrap();
    let refused = |needle: &str| {
        let o = run_bounded(&mut f.encrypt());
        assert_exit(&o, 2, needle);
        assert!(!f.key.exists(), "{needle}: a key file was made");
        assert!(fs::read(&f.image).unwrap() == before, "{needle}");
    };

    // In use, by a writer and by a reader.
    for writable in [true, false] {
        let held = Held::new(&f.image, writable);
        let o = run_bounded(&mut f.encrypt());
        assert_exit(&o, 2, "in use");
        drop(held);
        assert!(!f.key.exists());
    }

    let second = f.env.dir().join("second.chonk");
    fs::hard_link(&f.image, &second).unwrap();
    refused("has 2 names (hard links)");
    fs::remove_file(&second).unwrap();

    // Files under the temporary name that are not this volume's.
    let other = f.env.image("other");
    fs::copy(&other, f.temporary()).unwrap();
    refused("it is another volume");
    assert!(fs::read(f.temporary()).unwrap() == fs::read(&other).unwrap());
    for junk in [&b""[..], b"somebody's notes"] {
        fs::write(f.temporary(), junk).unwrap();
        refused("v.chonk.converting is in the way");
        assert_eq!(fs::read(f.temporary()).unwrap(), junk);
    }
    fs::remove_file(f.temporary()).unwrap();
    fs::create_dir(f.temporary()).unwrap();
    refused("is in the way");
    fs::remove_dir(f.temporary()).unwrap();

    // A copy of this volume, but one that is in use.
    fs::copy(&f.image, f.temporary()).unwrap();
    let held = Held::new(&f.temporary(), false);
    refused("in use");
    drop(held);
}

/// A name that a conversion's new file has can also be the volume's own, or a
/// copy's: somebody may have moved it there, and it has the same id. It isn't
/// deleted, whatever the direction, and once it has another name both files
/// are whole.
#[test]
fn a_copy_of_the_volume_under_the_new_files_name_is_never_deleted() {
    let f = Fixture::new();
    let older = f.env.dir().join("older");
    let newer = f.env.dir().join("newer.chonk");
    for encrypted in [false, true] {
        fs::copy(&f.image, &older).unwrap();
        // One more file, so the moved volume is the only one with it.
        let source = f.env.dir().join("text");
        let named = format!("late-{encrypted}");
        let late = f.env.dir().join(&named);
        fs::copy(&source, &late).unwrap();
        let mut import = f.env.command();
        import.arg("import").arg(&f.image).arg(&late);
        if encrypted {
            import.arg("--key-file").arg(&f.key);
        }
        assert_exit(&run_bounded(&mut import), 0, "imported");
        fs::rename(&f.image, f.temporary()).unwrap();
        fs::copy(&older, &f.image).unwrap();
        let moved = fs::read(f.temporary()).unwrap();
        let had_key = f.key.exists();

        let o = run_bounded(&mut f.convert(encrypted));
        assert_exit(&o, 2, "may be a whole copy of it");
        assert!(!text(&o.stderr).contains("removed"), "{o:?}");
        assert!(fs::read(f.temporary()).unwrap() == moved, "{encrypted}");
        assert!(fs::read(&f.image).unwrap() == fs::read(&older).unwrap());
        assert_eq!(f.key.exists(), had_key, "a key file was made");

        // What it says to do.
        fs::rename(f.temporary(), &newer).unwrap();
        assert_exit(&run_bounded(&mut f.convert(encrypted)), 0, "crypted ");
        f.assert_whole(!encrypted);
        let read = read_file(&newer, encrypted.then_some(&f.key), &named);
        assert!(read == fs::read(&late).unwrap());
    }
}

/// The refusals the App's words are tested with are the ones really said.
#[test]
fn the_refusals_the_app_is_tested_with_are_the_ones_said() {
    let f = Fixture::new();
    let listed: Vec<&str> = include_str!("refusals.txt")
        .lines()
        .filter(|l| !l.starts_with('#'))
        .map(|l| l.split_once('|').unwrap().1)
        .collect();
    let mut said = std::collections::BTreeSet::new();
    let mut dirs = vec![f.env.dir().canonicalize().unwrap(), f.env.dir().to_owned()];
    // Without the prefix Windows gives a canonical path.
    let bare = dirs[0].to_string_lossy().replace(r"\\?\", "");
    dirs.push(PathBuf::from(bare));
    let mut heard = |stderr: String| {
        let last = stderr.lines().last().unwrap();
        let mut line = last.strip_prefix("chonkfs: ").unwrap().to_owned();
        for dir in &dirs {
            line = line.replace(&*dir.to_string_lossy(), "{dir}");
        }
        let line = line.replace('\\', "/");
        assert!(listed.contains(&line.as_str()), "not listed: {line}");
        said.insert(line);
    };
    let mut refused = |mut cmd: Command| {
        let o = run_bounded(&mut cmd);
        assert!(!o.status.success(), "{o:?}");
        heard(text(&o.stderr));
    };

    fs::write(f.temporary(), "").unwrap();
    refused(f.encrypt());
    fs::copy(f.env.image("other"), f.temporary()).unwrap();
    refused(f.encrypt());
    let held = Held::new(&f.temporary(), false);
    refused(f.encrypt());
    drop(held);
    fs::copy(&f.image, f.temporary()).unwrap();
    refused(f.encrypt());
    fs::remove_file(f.temporary()).unwrap();
    fs::create_dir(f.temporary()).unwrap();
    refused(f.encrypt());
    fs::remove_dir(f.temporary()).unwrap();
    let second = f.env.dir().join("second.chonk");
    fs::hard_link(&f.image, &second).unwrap();
    refused(f.encrypt());
    fs::remove_file(&second).unwrap();

    let bare = |command: &str| {
        let mut cmd = f.env.command();
        cmd.arg(command).arg(&f.image);
        cmd
    };
    refused(bare("decrypt"));
    assert_exit(&run_bounded(&mut f.encrypt()), 0, "encrypted ");
    refused(bare("decrypt"));
    refused(f.encrypt());

    let marker = f.env.dir().join("paused");
    let mut running = Running::paused(f.decrypt(), "created", &marker);
    fs::remove_file(f.temporary()).unwrap();
    fs::write(f.temporary(), "").unwrap();
    fs::remove_file(&marker).unwrap();
    assert_eq!(running.code(), Some(2));
    heard(running.errors());

    let unsaid: Vec<_> = listed.iter().filter(|l| !said.contains(**l)).collect();
    assert!(unsaid.is_empty(), "nothing says {unsaid:?}");
}

// only-on: macos, linux: permission bits
#[cfg(unix)]
#[test]
fn a_folder_that_takes_no_new_file_is_refused() {
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new();
    let mode = |m| fs::set_permissions(f.env.dir(), fs::Permissions::from_mode(m)).unwrap();
    mode(0o500);
    if File::create(f.env.dir().join("probe")).is_ok() {
        // Running as root: no folder refuses a file.
        mode(0o700);
        return;
    }
    let o = run_bounded(&mut f.encrypt());
    mode(0o700);
    assert_exit(&o, 2, "can't write to the folder");
    assert!(!f.key.exists());
    f.assert_whole(false);
}

/// The crash test: killed at each stage, in both directions, the image's name
/// leads to a whole volume, and the next run finishes the job. It removes a new
/// file that was still being copied. One that was complete could be the only
/// volume with the latest files by then, so it is named and kept.
#[test]
fn killed_at_any_stage_the_image_is_the_old_volume_or_the_new_one() {
    let f = Fixture::new();
    let marker = f.env.dir().join("paused");
    let kept = f.env.dir().join("kept.chonk");
    let mut encrypted = false;
    for _ in 0..2 {
        for stage in BEFORE {
            let before = fs::read(&f.image).unwrap();
            Running::paused(f.convert(encrypted), stage, &marker).kill();
            fs::remove_file(&marker).unwrap();
            assert!(fs::read(&f.image).unwrap() == before, "{stage}");
            f.assert_opens(encrypted);
            assert_eq!(f.temporary().exists(), stage != "keyed", "{stage}");
            if stage == "keyed" {
                continue;
            }
            let left = fs::read(f.temporary()).unwrap();
            // Ends right after it has looked at what is left.
            let mut again = f.convert(encrypted);
            let o = run_bounded(again.env(HOOK, "fail:keyed"));
            match stage {
                // Empty: nothing says whose it is.
                "created" => assert_exit(&o, 2, "v.chonk.converting is in the way"),
                "copying" => {
                    assert_exit(&o, 2, "left by an interrupted conversion");
                    assert!(!f.temporary().exists());
                    continue;
                }
                _ => assert_exit(&o, 2, "it may be a whole copy of it"),
            }
            assert!(fs::read(f.temporary()).unwrap() == left, "{stage}");
            // What it says to do.
            fs::rename(f.temporary(), &kept).unwrap();
            if stage != "created" {
                f.assert_holds_all(&kept, !encrypted);
            }
        }
        // Nothing is in the way, and the run finishes.
        let running = Running::paused(f.convert(encrypted), AFTER, &marker);
        assert!(!f.temporary().exists());
        running.kill();
        fs::remove_file(&marker).unwrap();
        encrypted = !encrypted;
        f.assert_whole(encrypted);
    }
}

#[test]
fn a_failure_at_any_stage_leaves_the_image_and_nothing_else() {
    let f = Fixture::new();
    let mut encrypted = false;
    for _ in 0..2 {
        let before = fs::read(&f.image).unwrap();
        for stage in BEFORE {
            let mut cmd = f.convert(encrypted);
            cmd.env(HOOK, format!("fail:{stage}"));
            let o = run_bounded(&mut cmd);
            assert_exit(&o, 2, &format!("a test made it fail at {stage}"));
            assert_exit(&o, 2, "v.chonk is unchanged");
            assert!(fs::read(&f.image).unwrap() == before, "{stage}");
            assert!(!f.temporary().exists(), "{stage}");
        }
        // The folder can't be flushed after the swap: converted all the same,
        // and said so.
        let mut cmd = f.convert(encrypted);
        cmd.env(HOOK, format!("fail:{AFTER}"));
        let o = run_bounded(&mut cmd);
        assert_exit(&o, 0, "a power cut in the next moments");
        encrypted = !encrypted;
        f.assert_whole(encrypted);
    }
}

/// Real failed writes: the process may write no file longer than a few hundred
/// KiB.
// only-on: macos, linux: ulimit
#[cfg(unix)]
#[test]
fn a_write_that_fails_ends_the_conversion_with_the_image_as_it_was() {
    let f = Fixture::new();
    let before = fs::read(&f.image).unwrap();
    let inner = f.encrypt();
    let mut limited = Command::new("/bin/sh");
    for (name, value) in inner.get_envs() {
        match value {
            Some(value) => limited.env(name, value),
            None => limited.env_remove(name),
        };
    }
    limited
        .args(["-c", "trap '' XFSZ; ulimit -f 400 && exec \"$@\"", "sh"])
        .arg(inner.get_program())
        .args(inner.get_args());
    let o = run_bounded(&mut limited);
    assert_exit(&o, 2, "v.chonk is unchanged");
    assert_exit(&o, 2, "File too large");
    assert!(fs::read(&f.image).unwrap() == before);
    f.assert_whole(false);
}

/// A new file that comes out wrong is found by its check and not used.
#[test]
fn a_new_file_that_does_not_check_is_not_used() {
    let f = Fixture::new();
    let marker = f.env.dir().join("paused");
    let mut running = Running::paused(f.encrypt(), "copied", &marker);
    let mut bytes = fs::read(f.temporary()).unwrap();
    let middle = bytes.len() / 2;
    for b in &mut bytes[middle..middle + 8192] {
        *b ^= 0x55;
    }
    fs::write(f.temporary(), &bytes).unwrap();
    fs::remove_file(&marker).unwrap();
    assert_eq!(running.code(), Some(2));
    let said = running.errors();
    assert!(said.contains("didn't pass its check"), "{said}");
    assert!(said.contains("v.chonk is unchanged"), "{said}");
    f.assert_whole(false);
}

/// Somebody replaces the image while it is converted: theirs stays.
// only-on: macos, linux: a locked file is replaced by another process
#[cfg(unix)]
#[test]
fn an_image_replaced_meanwhile_is_not_overwritten() {
    let f = Fixture::new();
    let marker = f.env.dir().join("paused");
    let mut running = Running::paused(f.encrypt(), "dressed", &marker);
    let theirs = f.env.dir().join("theirs");
    fs::write(&theirs, "a newer state").unwrap();
    fs::rename(&theirs, &f.image).unwrap();
    fs::remove_file(&marker).unwrap();
    assert_eq!(running.code(), Some(2));
    let said = running.errors();
    assert!(said.contains("changed or replaced meanwhile"), "{said}");
    assert!(said.contains("v.chonk was not converted, and "), "{said}");
    assert!(!said.contains("unchanged"), "{said}");
    assert_eq!(fs::read(&f.image).unwrap(), b"a newer state");
    assert!(!f.temporary().exists());
}

#[test]
fn machine_mode_speaks_its_lines_and_waits_for_go() {
    let f = Fixture::new();
    let mut cmd = f.env.command();
    cmd.arg("encrypt")
        .arg(&f.image)
        .arg("--new-key-file")
        .arg(&f.key)
        .arg("--machine");
    let mut running = Running::start(cmd);
    assert_eq!(running.line(), "key-file");
    let first = running.line();
    let code = first.strip_prefix("recovery-code ").unwrap().to_owned();
    assert_eq!(code.len(), 39, "{code}");
    assert_eq!(running.line(), "ready");
    // Nothing starts before the word.
    std::thread::sleep(4 * POLL);
    assert!(!f.temporary().exists());
    assert!(f.key.exists());
    running.say("go");
    let rest: Vec<String> = running.lines.iter().collect();
    assert_eq!(running.code(), Some(0));
    let (last, progress) = rest.split_last().unwrap();
    assert_eq!(last, "done");
    let mut before = None;
    let mut end = (0, 1);
    for line in progress {
        let numbers = line.strip_prefix("progress ").unwrap();
        let (done, total) = numbers.split_once(' ').unwrap();
        end = (done.parse::<u64>().unwrap(), total.parse::<u64>().unwrap());
        assert!(before.is_none_or(|b| end.0 > b), "{progress:?}");
        before = Some(end.0);
    }
    assert_eq!(end.0, end.1, "{progress:?}");
    assert!(!running.errors().contains(&code));
    f.assert_whole(true);

    // Decrypting has no code to hand out, but waits all the same.
    let mut cmd = f.decrypt();
    cmd.arg("--machine");
    let mut running = Running::start(cmd);
    assert_eq!(running.line(), "ready");
    running.say("go");
    let rest: Vec<String> = running.lines.iter().collect();
    assert_eq!(rest.last().unwrap(), "done");
    assert_eq!(running.code(), Some(0));
    f.assert_whole(false);
}

/// Reads the lines a conversion says before `ready`; returns the recovery code
/// if one is among them.
fn wait_ready(running: &Running) -> Option<String> {
    let mut code = None;
    loop {
        let line = running.line();
        match line.strip_prefix("recovery-code ") {
            Some(shown) => code = Some(shown.to_owned()),
            None if line == "key-file" => {}
            None => {
                assert_eq!(line, "ready");
                return code;
            }
        }
    }
}

/// `unchanged` is the last line, though the copy still runs, and has something
/// to say, while a cancel ends the process.
#[test]
fn nothing_follows_the_line_that_says_unchanged() {
    let f = Fixture::new();
    let [copying, cancelled] = ["copying", "cancelled"].map(|s| f.env.dir().join(s));
    let mut cmd = f.encrypt();
    cmd.arg("--machine").env(
        HOOK,
        format!(
            "pause:copying:{}\npause:cancelled:{}",
            copying.display(),
            cancelled.display()
        ),
    );
    let mut running = Running::start(cmd);
    wait_ready(&running);
    running.say("go");
    running.wait_for(&copying);
    running.say("stop");
    running.wait_for(&cancelled);
    // The line is written, and the copy goes on to its end: whatever it says
    // by then would come after it.
    fs::remove_file(&copying).unwrap();
    std::thread::sleep(Duration::from_secs(1));
    fs::remove_file(&cancelled).unwrap();
    assert_eq!(running.code(), Some(2));
    assert_eq!(running.lines.iter().last().unwrap(), "unchanged");
    f.assert_whole(false);
}

/// A cancel that comes while the key file is being made waits for it, and names
/// it: a file nobody was told of would open nothing, and be in the way of the
/// next try.
#[test]
fn a_cancel_while_the_key_file_is_made_names_it() {
    for by_word in [true, false] {
        let f = Fixture::new();
        let marker = f.env.dir().join("paused");
        let mut cmd = f.encrypt();
        cmd.arg("--machine");
        let mut running = Running::paused(cmd, "keying", &marker);
        assert!(f.key.exists());
        if by_word {
            running.say("stop");
        } else {
            running.hang_up();
        }
        std::thread::sleep(4 * POLL);
        assert!(
            running.child.try_wait().unwrap().is_none(),
            "it didn't wait"
        );
        fs::remove_file(&marker).unwrap();
        assert_eq!(running.code(), Some(2));
        let said = running.errors();
        let last = said.lines().last().unwrap();
        for part in [
            "chonkfs: cancelled: ",
            "v.chonk is unchanged; the key file ",
            "v.key was made and is kept (--use-key-file takes it next time)",
        ] {
            assert!(last.contains(part), "no {part:?} in {last}");
        }
        let lines: Vec<String> = running.lines.iter().collect();
        // It may get as far as `ready` before the cancel has its turn.
        assert_eq!(lines.first().unwrap(), "key-file", "{lines:?}");
        assert_eq!(lines.last().unwrap(), "unchanged", "{lines:?}");
        // As the line says: the next try takes it.
        assert_exit(&run_bounded(&mut f.encrypt()), 0, "encrypted ");
        f.assert_whole(true);
    }
}

/// A key file that can't be made is not said to be kept.
#[test]
fn a_key_file_that_was_not_made_is_not_named_as_kept() {
    let mut f = Fixture::new();
    f.key = f.env.dir().join("missing/v.key");
    let mut cmd = f.encrypt();
    cmd.arg("--machine");
    let mut running = Running::start(cmd);
    assert_eq!(running.code(), Some(2));
    let said = running.errors();
    assert!(
        said.contains("v.chonk is unchanged: can't create the key file"),
        "{said}"
    );
    assert!(!said.contains("is kept"), "{said}");
    assert_eq!(running.lines.iter().collect::<Vec<_>>(), ["unchanged"]);
}

/// `stop` or the end of standard input before the swap undoes everything;
/// after it nothing does.
#[test]
fn machine_mode_is_cancelled_by_stop_and_by_the_end_of_input() {
    let f = Fixture::new();
    let marker = f.env.dir().join("paused");
    let cancel = |running: &mut Running, by_word: bool| {
        if by_word {
            running.say("stop");
        } else {
            running.hang_up();
        }
    };
    let machine = || {
        let mut cmd = f.encrypt();
        cmd.arg("--machine");
        cmd
    };
    for by_word in [true, false] {
        // Before go.
        let mut running = Running::start(machine());
        wait_ready(&running);
        cancel(&mut running, by_word);
        assert_eq!(running.code(), Some(2));
        assert!(running.errors().contains("cancelled: "));
        assert_eq!(running.lines.iter().last().unwrap(), "unchanged");
        f.assert_whole(false);

        for stage in ["created", "copying", "copied", "checked", "dressed"] {
            let mut cmd = machine();
            cmd.env(HOOK, format!("pause:{stage}:{}", marker.display()));
            let mut running = Running::start(cmd);
            wait_ready(&running);
            running.say("go");
            let end = Instant::now() + BOUND;
            while !marker.exists() {
                assert!(Instant::now() < end, "never got to {stage}");
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(f.temporary().exists());
            cancel(&mut running, by_word);
            assert_eq!(running.code(), Some(2), "{stage}");
            let said = running.errors();
            assert!(said.contains("v.chonk is unchanged"), "{stage}: {said}");
            assert_eq!(running.lines.iter().last().unwrap(), "unchanged", "{stage}");
            fs::remove_file(&marker).unwrap();
            f.assert_whole(false);
        }
    }

    let mut encrypted = false;
    for stage in ["swapping", AFTER] {
        let mut cmd = f.convert(encrypted);
        cmd.arg("--machine")
            .env(HOOK, format!("pause:{stage}:{}", marker.display()));
        let mut running = Running::start(cmd);
        running.say("go");
        let end = Instant::now() + BOUND;
        while !marker.exists() {
            assert!(Instant::now() < end, "never got to {stage}");
            std::thread::sleep(Duration::from_millis(5));
        }
        running.hang_up();
        std::thread::sleep(4 * POLL);
        assert!(running.child.try_wait().unwrap().is_none(), "{stage}");
        fs::remove_file(&marker).unwrap();
        assert_eq!(running.code(), Some(0), "{stage}");
        assert_eq!(running.lines.iter().last().unwrap(), "done");
        encrypted = !encrypted;
        f.assert_whole(encrypted);
    }
}

// only-on: macos, linux: a signal sent to one process
#[cfg(unix)]
#[test]
fn an_interrupt_undoes_everything_before_the_swap_and_nothing_after_it() {
    use rustix::process::{Pid, Signal, kill_process};
    let f = Fixture::new();
    let marker = f.env.dir().join("paused");
    let interrupt = |running: &Running, signal| {
        let pid = Pid::from_raw(i32::try_from(running.child.id()).unwrap()).unwrap();
        kill_process(pid, signal).unwrap();
    };
    for signal in [Signal::INT, Signal::TERM] {
        for stage in [
            "keyed", "created", "copying", "copied", "checked", "dressed",
        ] {
            let mut running = Running::paused(f.encrypt(), stage, &marker);
            interrupt(&running, signal);
            assert_eq!(running.code(), Some(2), "{stage}");
            let said = running.errors();
            assert!(said.contains("cancelled: "), "{stage}: {said}");
            fs::remove_file(&marker).unwrap();
            f.assert_whole(false);
        }
    }
    let mut encrypted = false;
    for stage in ["swapping", AFTER] {
        let mut running = Running::paused(f.convert(encrypted), stage, &marker);
        interrupt(&running, Signal::INT);
        std::thread::sleep(4 * POLL);
        assert!(running.child.try_wait().unwrap().is_none(), "{stage}");
        fs::remove_file(&marker).unwrap();
        assert_eq!(running.code(), Some(0), "{stage}");
        encrypted = !encrypted;
        f.assert_whole(encrypted);
    }
}

/// Damage names the files it is in and a command that lists all of it, which
/// exists and changes nothing.
#[test]
fn damage_is_refused_with_its_files_and_the_command_that_lists_it() {
    let f = Fixture::with(&["--recovery", "0"]);
    let mut bytes = fs::read(&f.image).unwrap();
    let (name, content) = &f.files[1];
    let at = bytes.windows(64).position(|w| w == &content[..64]).unwrap();
    bytes[at + 100] ^= 1;
    fs::write(&f.image, &bytes).unwrap();
    let o = run_bounded(&mut f.encrypt());
    assert_exit(&o, 2, "is damaged, so the volume can't be converted");
    assert_exit(&o, 2, &format!("/{name}"));
    assert!(!f.temporary().exists());
    assert!(fs::read(&f.image).unwrap() == bytes);

    let said = text(&o.stderr);
    let command = said.split('`').nth(1).unwrap();
    assert!(command.ends_with(&*f.image.to_string_lossy()), "{command}");
    let args = command
        .strip_prefix("chonkfs ")
        .unwrap()
        .strip_suffix(&*f.image.to_string_lossy())
        .unwrap();
    let mut cmd = f.env.command();
    cmd.args(args.split_whitespace()).arg(&f.image);
    assert_exit(&run_bounded(&mut cmd), 1, name);
    assert!(fs::read(&f.image).unwrap() == bytes, "it changed the image");
}

/// Somebody who may write to the folder puts a file of theirs under the new
/// file's name, to be given the plain volume or to become the image: it gets
/// nothing, and stays.
#[test]
fn a_file_planted_under_the_new_ones_name_is_not_filled_used_or_removed() {
    let f = Fixture::new();
    let marker = f.env.dir().join("paused");
    let link = f.env.dir().join("theirs");
    let mut encrypted = false;
    for _ in 0..2 {
        let before = fs::read(&f.image).unwrap();
        // Not `copying`: that one pauses again at every look.
        for stage in ["created", "copied", "checked", "dressed", "swapping"] {
            let mut running = Running::paused(f.convert(encrypted), stage, &marker);
            let theirs = f.env.dir().join("planted");
            fs::write(&theirs, "theirs").unwrap();
            fs::hard_link(&theirs, &link).unwrap();
            fs::rename(&theirs, f.temporary()).unwrap();
            fs::remove_file(&marker).unwrap();
            assert_eq!(running.code(), Some(2), "{stage}");
            let said = running.errors();
            assert!(
                said.contains("was replaced meanwhile by something else"),
                "{stage}: {said}"
            );
            assert!(said.contains("v.chonk is unchanged"), "{stage}: {said}");
            assert!(fs::read(&f.image).unwrap() == before, "{stage}");
            for path in [&f.temporary(), &link] {
                assert_eq!(fs::read(path).unwrap(), b"theirs", "{stage}");
                fs::remove_file(path).unwrap();
            }
        }
        assert_exit(&run_bounded(&mut f.convert(encrypted)), 0, "crypted ");
        encrypted = !encrypted;
        f.assert_whole(encrypted);
    }
}

/// The rename of the swap reports an error. What the names lead to afterwards
/// decides what is said and what is removed.
#[test]
fn a_swap_that_reports_an_error_is_judged_by_what_it_did() {
    let f = Fixture::new();
    let marker = f.env.dir().join("paused");
    let mut encrypted = false;
    for _ in 0..2 {
        let before = fs::read(&f.image).unwrap();
        let o = run_bounded(f.convert(encrypted).env(RENAME, "before"));
        assert_exit(&o, 2, "v.chonk is unchanged");
        assert_exit(&o, 2, "a test made it fail before the rename");
        assert!(fs::read(&f.image).unwrap() == before);
        f.assert_whole(encrypted);

        // Half way: the old volume is gone and the new one not renamed.
        let mut cmd = f.convert(encrypted);
        cmd.env(RENAME, "before");
        let mut running = Running::paused(cmd, "swapping", &marker);
        fs::remove_file(&f.image).unwrap();
        fs::remove_file(&marker).unwrap();
        assert_eq!(running.code(), Some(2));
        let said = running.errors();
        for part in [
            "chonkfs: keep ",
            "v.chonk.converting",
            ": it is the converted volume, complete, and nothing has the volume's own name any \
             more; give it that name once nothing else has it",
            "a test made it fail before the rename",
        ] {
            assert!(said.contains(part), "no {part:?} in {said}");
        }
        assert!(!said.contains("unchanged"), "{said}");
        let opens = "v.chonk.converting, which opens with the key file ";
        assert_eq!(said.contains(opens), !encrypted, "{said}");
        // As the message says.
        fs::rename(f.temporary(), &f.image).unwrap();
        encrypted = !encrypted;
        f.assert_whole(encrypted);

        // Done, and reported as failed.
        let o = run_bounded(f.convert(encrypted).env(RENAME, "after"));
        assert_exit(&o, 0, "crypted ");
        assert_exit(&o, 0, "the last step reported an error");
        encrypted = !encrypted;
        f.assert_whole(encrypted);

        // Somebody else did it.
        let mut running = Running::paused(f.convert(encrypted), "swapping", &marker);
        fs::rename(f.temporary(), &f.image).unwrap();
        fs::remove_file(&marker).unwrap();
        assert_eq!(running.code(), Some(0), "{}", running.errors());
        encrypted = !encrypted;
        f.assert_whole(encrypted);
    }
}

/// A conversion in machine mode, with a recovery code: what the App runs.
struct Machine {
    running: Running,
    /// The recovery code it handed out, if it made one.
    code: Option<String>,
    marker: PathBuf,
}

impl Machine {
    /// Starts `cmd` with `--machine`, says `go` at `ready`, and returns once
    /// it pauses at `stage` (at once without one).
    fn start(f: &Fixture, mut cmd: Command, stage: Option<&str>) -> Self {
        let marker = f.env.dir().join("paused");
        cmd.arg("--machine");
        if let Some(stage) = stage {
            cmd.env(HOOK, format!("pause:{stage}:{}", marker.display()));
        }
        let mut running = Running::start(cmd);
        let code = wait_ready(&running);
        running.say("go");
        if stage.is_some() {
            running.wait_for(&marker);
        }
        Self {
            running,
            code,
            marker,
        }
    }

    /// `encrypt IMAGE --machine` with a new key file at `key` and a recovery
    /// code.
    fn encrypt(f: &Fixture, key: &Path) -> Command {
        let mut cmd = f.env.command();
        cmd.arg("encrypt")
            .arg(&f.image)
            .arg("--new-key-file")
            .arg(key);
        cmd
    }

    /// Lets it go on from its pause and waits for its end.
    fn resume(&mut self) -> Option<i32> {
        fs::remove_file(&self.marker).unwrap();
        self.running.code()
    }

    /// The last line it wrote to standard output.
    fn last_line(&self) -> String {
        self.running.lines.iter().last().unwrap_or_default()
    }
}

/// Whether `chonkfs unlock-info` finds the image encrypted, plain, or finds
/// none: what the App asks when the CLI didn't say how it ended.
fn found(f: &Fixture) -> &'static str {
    use chonkfs_registry::unlock::UnlockInfo;
    let o = f
        .env
        .chonkfs(&["-q".as_ref(), "unlock-info".as_ref(), f.image.as_os_str()]);
    if o.status.code() != Some(0) {
        return "none";
    }
    match UnlockInfo::decode(&text(&o.stdout)).unwrap().encrypted {
        true => "encrypted",
        false => "plain",
    }
}

/// Provokes the outcome `name` of tests/outcomes.txt with the real CLI, and
/// returns how it ended, its last line on standard output (`-` unless it is
/// one that says how it ended), what the image is afterwards and its last
/// line on standard error.
fn provoke(name: &str) -> (&'static str, String, &'static str, String) {
    let f = Fixture::new();
    let beside = f.env.dir().join("v.key");
    let (stage, rename, key) = match name {
        "failed" | "decrypt-failed" => (None, None, &f.key),
        "stopped" | "stopped-left" | "image-moved" | "both-moved" => (Some("copied"), None, &f.key),
        "stopped-early" | "already" => return provoke_early(name, &f),
        "taken-over" => (Some("checked"), None, &f.key),
        "half-way" => (Some("swapping"), Some("before"), &f.key),
        "killed-swapped" | "decrypt-killed-swapped" => (Some(AFTER), Some("after"), &f.key),
        "killed-copied" => (Some("copied"), None, &beside),
        _ => panic!("no way to provoke {name}"),
    };
    let mut cmd = if name.starts_with("decrypt-") {
        assert_exit(&run_bounded(&mut f.encrypt()), 0, "encrypted ");
        f.decrypt()
    } else {
        Machine::encrypt(&f, key)
    };
    if let Some(rename) = rename {
        cmd.env(RENAME, rename);
    }
    if stage.is_none() {
        cmd.env(HOOK, "fail:checked");
    }
    let mut machine = Machine::start(&f, cmd, stage);
    let killed = name.starts_with("killed-") || name.starts_with("decrypt-killed-");
    match name {
        "stopped" => machine.running.say("stop"),
        "stopped-left" => {
            // Somebody else gives the new file a second name.
            fs::hard_link(f.temporary(), f.env.dir().join("second")).unwrap();
            machine.running.say("stop");
        }
        "taken-over" => fs::rename(f.temporary(), &f.image).unwrap(),
        "image-moved" => fs::rename(&f.image, f.temporary()).unwrap(),
        "both-moved" => {
            fs::rename(f.temporary(), f.env.dir().join("moved")).unwrap();
            fs::rename(&f.image, f.temporary()).unwrap();
        }
        "half-way" => fs::remove_file(&f.image).unwrap(),
        _ => {}
    }
    let end = if killed {
        machine.running.child.kill().unwrap();
        wait_child(&mut machine.running.child).expect("killed and still there");
        "killed"
    } else if name.starts_with("stopped") {
        assert_eq!(machine.running.code(), Some(2));
        "2"
    } else {
        let code = match stage {
            Some(_) => machine.resume(),
            None => machine.running.code(),
        };
        assert_eq!(code, Some(2), "{}", machine.running.errors());
        "2"
    };
    how_it_ended(end, &machine.running, &f)
}

/// [`provoke`] for the ends that come before `ready`.
fn provoke_early(name: &str, f: &Fixture) -> (&'static str, String, &'static str, String) {
    let mut cmd = Machine::encrypt(f, &f.key);
    if name == "already" {
        assert_exit(&run_bounded(&mut f.encrypt()), 0, "encrypted ");
        cmd = Machine::encrypt(f, &f.env.dir().join("keys/other.key"));
    }
    cmd.arg("--machine");
    let mut running = if name == "already" {
        Running::start(cmd)
    } else {
        // No code: whether it is shown before the cancel has its turn is chance.
        cmd.arg("--no-recovery-code");
        let marker = f.env.dir().join("paused");
        let mut running = Running::paused(cmd, "keying", &marker);
        running.say("stop");
        fs::remove_file(&marker).unwrap();
        running
    };
    assert_eq!(running.code(), Some(2));
    how_it_ended("2", &running, f)
}

/// What [`provoke`] returns of a process that ended with `end`.
fn how_it_ended(
    end: &'static str,
    running: &Running,
    f: &Fixture,
) -> (&'static str, String, &'static str, String) {
    let out = match running.lines.iter().last().as_deref() {
        Some(said @ ("done" | "unchanged" | "already-encrypted")) => said.to_owned(),
        _ => "-".to_owned(),
    };
    let after = found(f);
    let errors = running.errors();
    let last = errors.lines().last().unwrap();
    let mut err = last.strip_prefix("chonkfs: ").unwrap_or(last).to_owned();
    let mut dirs = vec![f.env.dir().canonicalize().unwrap(), f.env.dir().to_owned()];
    // Without the prefix Windows gives a canonical path.
    let bare = dirs[0].to_string_lossy().replace(r"\\?\", "");
    dirs.push(PathBuf::from(bare));
    for dir in &dirs {
        err = err.replace(&*dir.to_string_lossy(), "{dir}");
    }
    (end, out, after, err.replace('\\', "/"))
}

/// The ends of a conversion the App is tested with (tests/outcomes.txt) are
/// what the CLI really says and leaves in each of them.
#[test]
fn the_outcomes_the_app_is_tested_with_are_the_ones_said() {
    use chonkfs_registry::convert::{CODE_LEFT, CODE_VOID, NEW_ELSEWHERE};
    let listed = include_str!("outcomes.txt");
    let mut seen = 0;
    for line in listed.lines().filter(|l| !l.starts_with('#')) {
        let fields: Vec<&str> = line.splitn(5, '|').collect();
        let [name, end, out, after, err] = fields[..] else {
            panic!("five fields: {line}");
        };
        let mut got = provoke(name);
        if name == "image-moved" {
            // The new volume was replaced and has no name left. A system that
            // can't tell says so.
            let sure = got.3.replace(&format!("; {NEW_ELSEWHERE}"), "");
            got.3 = sure.replace(CODE_LEFT, CODE_VOID);
        }
        assert_eq!(
            (got.0, got.1.as_str(), got.2, got.3.as_str()),
            (end, out, after, err),
            "{name}"
        );
        // The line that lets the App say "as it was" comes with the proof only:
        // the image seen, and nothing left of the new volume.
        let proven = err.contains(" is unchanged") && !err.contains(CODE_LEFT);
        assert_eq!(out == "unchanged", proven, "{name}");
        seen += 1;
    }
    assert_eq!(seen, 13, "an outcome is gone from the list");
}

/// Before the swap is decided somebody moves the new file over the image. It
/// is the volume from then on, so the CLI must not say that nothing was
/// converted and that the code opens nothing: that very code opens it.
#[test]
fn a_new_file_moved_over_the_image_is_said_to_be_the_volume_and_what_opens_it() {
    for (stage, stop, checked) in [
        ("copied", false, false),
        ("checked", false, true),
        ("dressed", false, true),
        ("dressed", true, true),
    ] {
        let f = Fixture::new();
        let mut machine = Machine::start(&f, Machine::encrypt(&f, &f.key), Some(stage));
        fs::rename(f.temporary(), &f.image).unwrap();
        let code = if stop {
            machine.running.say("stop");
            machine.running.code()
        } else {
            machine.resume()
        };
        assert_eq!(code, Some(2), "{stage}");
        let said = machine.running.errors();
        let last = said.lines().last().unwrap();
        assert_eq!(last.starts_with("chonkfs: cancelled: "), stop, "{last}");
        let when = if checked {
            "under its name after it had passed its check; keep the key file "
        } else {
            "under its name before it was checked, so it may be incomplete; keep the key file "
        };
        for part in [
            "v.chonk was not converted as planned: something else put the new volume ",
            when,
            " and the recovery code just shown, which it opens with",
        ] {
            assert!(last.contains(part), "{stage}: no {part:?} in {last}");
        }
        for wrong in ["unchanged", "opens nothing", "what has its name now"] {
            assert!(!said.contains(wrong), "{stage}: {wrong} in {said}");
        }
        assert_ne!(machine.last_line(), "unchanged", "{stage}");
        // Nothing was removed, and what the line says opens it does.
        assert_eq!(found(&f), "encrypted", "{stage}");
        let mut check = f.env.command();
        check.arg("check").arg(&f.image).arg("--recovery-code");
        let o = run_input(&mut check, machine.code.as_ref().unwrap().as_bytes());
        assert_exit(&o, 0, "\nOK\n");
        f.assert_whole(true);
    }
}

/// A volume, and a place for its key file, with paths of 200 characters.
fn with_long_paths() -> (Fixture, PathBuf) {
    let mut f = Fixture::new();
    let base = f.env.dir().canonicalize().unwrap();
    let base = PathBuf::from(base.to_string_lossy().replace(r"\\?\", ""));
    // `<base>/<dir>/v.chonk` and `<base>/<dir>/v.key`, 200 characters each.
    let long = |first: char, name: &str| {
        let pad = 200 - base.to_string_lossy().chars().count() - name.len() - 2;
        let dir = base.join(first.to_string().repeat(pad));
        fs::create_dir(&dir).unwrap();
        dir.join(name)
    };
    let (image, key) = (long('i', "v.chonk"), long('k', "v.key"));
    assert_eq!(image.to_string_lossy().chars().count(), 200);
    assert_eq!(key.to_string_lossy().chars().count(), 200);
    fs::rename(&f.image, &image).unwrap();
    f.image = image;
    (f, key)
}

/// With long paths the App still gets the sentence that something may be left of
/// the new volume.
#[test]
fn what_is_left_of_the_new_volume_is_said_before_the_long_paths() {
    use chonkfs_registry::convert::{LINE_KEPT, NEW_ELSEWHERE};
    let (f, key) = with_long_paths();
    let cmd = Machine::encrypt(&f, &key);
    let mut machine = Machine::start(&f, cmd, Some("copied"));
    let made = f.image.with_extension("chonk.converting");
    fs::hard_link(made, f.env.dir().join("second")).unwrap();
    machine.running.say("stop");
    assert_eq!(machine.running.code(), Some(2));
    let said = machine.running.errors();
    let last = said.lines().last().unwrap();
    assert!(last.chars().count() > LINE_KEPT, "not a long one: {last}");
    let kept: String = last.chars().take(LINE_KEPT).collect();
    let sentence = format!(" is unchanged; {NEW_ELSEWHERE}; the key file ");
    assert!(kept.contains(&sentence), "{kept}");
}

/// The App keeps the first `LINE_KEPT` characters of the last line. With
/// paths of 200 characters the file to keep and what opens it are in them.
#[test]
fn a_half_way_line_with_long_paths_keeps_its_start_for_what_must_not_be_lost() {
    use chonkfs_registry::convert::LINE_KEPT;
    let (mut f, key) = with_long_paths();
    let mut cmd = Machine::encrypt(&f, &key);
    cmd.env(RENAME, "before");
    let mut machine = Machine::start(&f, cmd, Some("swapping"));
    fs::remove_file(&f.image).unwrap();
    assert_eq!(machine.resume(), Some(2));
    let said = machine.running.errors();
    let last = said.lines().last().unwrap();
    let kept: String = last.chars().take(LINE_KEPT).collect();
    let made = format!("{}.converting", f.image.display());
    assert!(kept.starts_with("chonkfs: keep "), "{kept}");
    for part in [
        format!("{made}, which opens with the key file {}", key.display()),
        " and the recovery code just shown: ".to_owned(),
    ] {
        assert!(kept.contains(&part), "no {part:?} in {kept}");
    }
    assert_eq!(
        last.matches(&*f.image.to_string_lossy()).count(),
        1,
        "the image is named once: {last}"
    );
    // As the line says.
    fs::rename(&made, &f.image).unwrap();
    f.key = key;
    f.assert_whole(true);
}

/// Access rules as the system's own tools set and show them.
mod access {
    use super::*;

    fn tool(command: &mut Command) -> String {
        let o = run_bounded(command);
        assert!(o.status.success(), "{command:?}: {o:?}");
        text(&o.stdout)
    }

    /// Makes `folder` hand a rule that lets others read to each new file.
    #[cfg(target_os = "macos")]
    pub fn open_folder(folder: &Path) {
        let rule = "everyone allow read,execute,file_inherit,directory_inherit";
        tool(Command::new("/bin/chmod").args(["+a", rule]).arg(folder));
    }

    /// Lets others read `file`.
    pub fn open_file(file: &Path) {
        let mut cmd;
        #[cfg(target_os = "macos")]
        {
            cmd = Command::new("/bin/chmod");
            cmd.args(["+a", "everyone allow read"]);
        }
        #[cfg(target_os = "linux")]
        {
            cmd = Command::new("setfacl");
            cmd.args(["-m", "u:65534:r"]);
        }
        #[cfg(windows)]
        {
            cmd = Command::new("icacls");
        }
        cmd.arg(file);
        #[cfg(windows)]
        cmd.args(["/grant", "*S-1-1-0:R"]);
        tool(&mut cmd);
    }

    /// Everything that says who may open `path`.
    #[cfg(target_os = "macos")]
    pub fn rules(path: &Path) -> String {
        let said = tool(Command::new("/bin/ls").arg("-le").arg(path));
        let (line, entries) = said.split_once('\n').unwrap();
        format!("{}\n{entries}", &line[..10])
    }

    #[cfg(target_os = "macos")]
    pub fn is_private(rules: &str) -> bool {
        rules == "-rw-------\n"
    }

    // `acl` is the package of both tools.
    #[cfg(target_os = "linux")]
    pub fn open_folder(folder: &Path) {
        tool(
            Command::new("setfacl")
                .args(["-d", "-m", "u:65534:rx,g::r"])
                .arg(folder),
        );
    }

    #[cfg(target_os = "linux")]
    pub fn rules(path: &Path) -> String {
        tool(
            Command::new("getfacl")
                .args(["-c", "-n", "-E", "-p"])
                .arg(path),
        )
    }

    #[cfg(target_os = "linux")]
    pub fn is_private(rules: &str) -> bool {
        rules.trim() == "user::rw-\ngroup::---\nother::---"
    }

    #[cfg(windows)]
    pub fn open_folder(folder: &Path) {
        let everyone = "*S-1-1-0:(OI)(CI)R";
        // The caller too: a folder may have no other rule to hand down, and
        // then the new files would be for reading only.
        let caller = format!("{}:(OI)(CI)F", std::env::var("USERNAME").unwrap());
        tool(
            Command::new("icacls")
                .arg(folder)
                .args(["/grant", everyone, &caller]),
        );
    }

    #[cfg(windows)]
    pub fn rules(path: &Path) -> String {
        let mut acl = Command::new("powershell");
        // One inherited from PowerShell 7 hides `Get-Acl` from this one.
        acl.env_remove("PSModulePath");
        acl.args([
            "-NoProfile",
            "-Command",
            "$a = Get-Acl -LiteralPath $env:OF; $a.Owner; \
             $a.GetSecurityDescriptorSddlForm('Access')",
        ])
        .env("OF", path);
        let said = tool(&mut acl);
        assert!(said.contains("D:"), "{said}");
        said
    }

    /// Protected, and one entry: a user's own (`LA` is the built-in
    /// administrator, who runs the tests on GitHub's machines).
    #[cfg(windows)]
    pub fn is_private(rules: &str) -> bool {
        let list = &rules[rules.find("D:").unwrap()..];
        list.starts_with("D:P")
            && list.matches('(').count() == 1
            && (list.contains("(A;;FA;;;S-1-5-21-") || list.contains("(A;;FA;;;LA)"))
    }
}

/// A folder may hand rules to each new file that let others read it. The new
/// volume and a new key file take none of them, from the start, and the
/// converted image has exactly the rules it had.
#[test]
fn private_files_take_nothing_from_a_folder_open_to_others() {
    use access::{is_private, open_folder, rules};
    let mut f = Fixture::new();
    // Made before the folder was opened, so it has none of its rules. On Linux
    // the group's bits are what brings a named reader's entry to life.
    #[cfg(unix)]
    fs::set_permissions(
        &f.image,
        std::os::unix::fs::PermissionsExt::from_mode(0o640),
    )
    .unwrap();
    open_folder(f.env.dir());
    let before = rules(&f.image);
    let ordinary = f.env.dir().join("ordinary");
    fs::write(&ordinary, "").unwrap();
    assert!(!is_private(&rules(&ordinary)), "{}", rules(&ordinary));
    f.key = f.env.dir().join("v.key");

    let marker = f.env.dir().join("paused");
    for encrypted in [false, true] {
        for stage in ["created", "checked"] {
            let mut running = Running::paused(f.convert(encrypted), stage, &marker);
            let made = [rules(&f.temporary()), rules(&f.key)];
            fs::remove_file(&marker).unwrap();
            if stage == "created" {
                // One conversion a stage; this one is not needed.
                running.child.kill().unwrap();
                running.code();
                let _ = fs::remove_file(f.temporary());
            } else {
                assert_eq!(running.code(), Some(0), "{}", running.errors());
            }
            for rules in made {
                assert!(is_private(&rules), "{stage}: {rules}");
            }
        }
        assert_eq!(rules(&f.image), before);
        f.assert_whole(!encrypted);
    }

    // An image that has the folder's rules keeps them all.
    f.image = f.env.image("w");
    f.files.clear();
    let before = rules(&f.image);
    assert!(!is_private(&before), "{before}");
    for encrypted in [false, true] {
        assert_exit(&run_bounded(&mut f.convert(encrypted)), 0, "crypted ");
        assert_eq!(rules(&f.image), before);
    }
}

/// Somebody who may write to the folder puts a file with rules of theirs under
/// the image's name, for the new volume to take them over: it takes the
/// image's.
#[test]
fn rules_planted_under_the_images_name_are_not_taken_over() {
    use access::{open_file, rules};
    let f = Fixture::new();
    // The group's bits are what would bring a planted entry to life on Linux.
    #[cfg(unix)]
    fs::set_permissions(
        &f.image,
        std::os::unix::fs::PermissionsExt::from_mode(0o640),
    )
    .unwrap();
    let theirs = f.env.dir().join("theirs");
    fs::write(&theirs, "theirs").unwrap();
    open_file(&theirs);
    // Something of its own that the new volume must have, and something of
    // theirs that it must not have.
    #[cfg(unix)]
    let (set, has) = {
        use rustix::fs::{XattrFlags, getxattr, setxattr};
        (
            |path: &Path, name: &str| {
                setxattr(path, format!("user.{name}"), b"x", XattrFlags::empty()).unwrap();
            },
            |path: &Path, name: &str| getxattr(path, format!("user.{name}"), &mut [0u8; 8]).is_ok(),
        )
    };
    #[cfg(windows)]
    let (set, has) = {
        let stream = |path: &Path| format!("{}:Zone.Identifier", path.display());
        (
            move |path: &Path, name: &str| fs::write(stream(path), name).unwrap(),
            move |path: &Path, name: &str| {
                fs::read_to_string(stream(path)).is_ok_and(|mark| mark == name)
            },
        )
    };
    set(&f.image, "own");
    set(&theirs, "theirs");
    let before = rules(&f.image);
    assert_ne!(rules(&theirs), before);

    let [checked, dressed] = ["checked", "dressed"].map(|s| f.env.dir().join(s));
    let aside = f.env.dir().join("aside");
    for encrypted in [false, true] {
        let mut cmd = f.convert(encrypted);
        cmd.env(
            HOOK,
            format!(
                "pause:checked:{}\npause:dressed:{}",
                checked.display(),
                dressed.display()
            ),
        );
        let mut running = Running::start(cmd);
        running.wait_for(&checked);
        fs::rename(&f.image, &aside).unwrap();
        fs::rename(&theirs, &f.image).unwrap();
        fs::remove_file(&checked).unwrap();
        running.wait_for(&dressed);
        assert_eq!(rules(&f.temporary()), before);
        assert!(has(&f.temporary(), "own") && !has(&f.temporary(), "theirs"));
        // Put back in time, nobody can tell.
        fs::rename(&f.image, &theirs).unwrap();
        fs::rename(&aside, &f.image).unwrap();
        fs::remove_file(&dressed).unwrap();
        assert_eq!(running.code(), Some(0), "{}", running.errors());
        assert_eq!(rules(&f.image), before);
        assert!(has(&f.image, "own") && !has(&f.image, "theirs"));
        f.assert_whole(!encrypted);
    }
}

// only-on: macos, linux: permission bits and extended attributes
#[cfg(unix)]
#[test]
fn the_image_keeps_its_permissions_and_attributes() {
    use rustix::fs::{XattrFlags, getxattr, setxattr};
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    // Linux takes only `user.*` from everybody.
    let mut wanted = vec![("user.chonkfs-test", noise(3000))];
    if cfg!(target_os = "macos") {
        wanted.push(("com.apple.quarantine", b"0083;5f000000;Safari;".to_vec()));
    }
    let f = Fixture::new();
    fs::set_permissions(&f.image, fs::Permissions::from_mode(0o640)).unwrap();
    for (name, value) in &wanted {
        setxattr(&f.image, *name, value, XattrFlags::empty()).unwrap();
    }
    let gid = fs::metadata(&f.image).unwrap().gid();

    // Its owner's alone while it is made.
    let marker = f.env.dir().join("paused");
    let mut running = Running::paused(f.encrypt(), "checked", &marker);
    let mode = |path: &Path| fs::metadata(path).unwrap().mode() & 0o7777;
    assert_eq!(mode(&f.temporary()), 0o600);
    fs::remove_file(&marker).unwrap();
    assert_eq!(running.code(), Some(0));
    let said = running.errors();
    assert!(!said.contains("warning"), "{said}");

    let assert_kept = || {
        assert_eq!(mode(&f.image), 0o640);
        assert_eq!(fs::metadata(&f.image).unwrap().gid(), gid);
        for (name, value) in &wanted {
            let mut got = Vec::with_capacity(4096);
            getxattr(&f.image, *name, rustix::buffer::spare_capacity(&mut got)).unwrap();
            assert!(got == *value, "{name}");
        }
    };
    assert_kept();
    assert_exit(&run_bounded(&mut f.decrypt()), 0, "decrypted ");
    assert_kept();
}

// only-on: macos: access control lists set with `chmod +a`
#[cfg(target_os = "macos")]
#[test]
fn the_image_keeps_its_access_control_list() {
    let f = Fixture::new();
    let chmod = |args: &[&str], path: &Path| {
        let o = run_bounded(Command::new("/bin/chmod").args(args).arg(path));
        assert!(o.status.success(), "{o:?}");
    };
    // The entries `ls -le` lists under the file's line.
    let rules = |path: &Path| -> Vec<String> {
        let o = run_bounded(Command::new("/bin/ls").arg("-le").arg(path));
        assert!(o.status.success(), "{o:?}");
        text(&o.stdout).lines().skip(1).map(str::to_owned).collect()
    };
    chmod(&["+a", "group:everyone deny execute"], &f.image);
    chmod(&["+a", "group:staff allow read"], &f.image);
    let before = rules(&f.image);
    assert_eq!(before.len(), 2, "{before:?}");

    let marker = f.env.dir().join("paused");
    let mut running = Running::paused(f.encrypt(), "dressed", &marker);
    assert_eq!(rules(&f.temporary()), before, "before the swap");
    fs::remove_file(&marker).unwrap();
    assert_eq!(running.code(), Some(0));
    assert_eq!(rules(&f.image), before);
    assert_exit(&run_bounded(&mut f.decrypt()), 0, "decrypted ");
    assert_eq!(rules(&f.image), before);

    // A rule that forbids replacing the image: it stays as it was, and the new
    // file, which took the rule over, is still removed.
    chmod(&["+a", "group:everyone deny delete"], &f.image);
    let bytes = fs::read(&f.image).unwrap();
    let o = run_bounded(&mut f.encrypt());
    let after = (fs::read(&f.image).unwrap(), f.temporary().exists());
    chmod(&["-N"], &f.image);
    assert_exit(&o, 2, "is unchanged");
    assert!(after.0 == bytes, "the image changed");
    assert!(!after.1, "a .converting file is left");
}

// only-on: windows: the Mark-of-the-Web stream and access lists
#[cfg(windows)]
#[test]
fn the_image_keeps_its_mark_and_its_access_rules() {
    let f = Fixture::new();
    let stream = |path: &Path| {
        let mut s = path.as_os_str().to_owned();
        s.push(":Zone.Identifier");
        PathBuf::from(s)
    };
    let mark = "[ZoneTransfer]\r\nZoneId=3\r\nHostUrl=https://example.test/\r\n";
    fs::write(stream(&f.image), mark).unwrap();
    let user = std::env::var("USERNAME").unwrap();
    let o = run_bounded(Command::new("icacls").arg(&f.image).args([
        "/inheritance:r",
        "/grant:r",
        &format!("{user}:F"),
    ]));
    assert!(o.status.success(), "{o:?}");
    let rules = |path: &Path| {
        let o = run_bounded(Command::new("icacls").arg(path));
        assert!(o.status.success(), "{o:?}");
        text(&o.stdout).replace(&*path.to_string_lossy(), "")
    };
    let before = rules(&f.image);

    assert_exit(&run_bounded(&mut f.encrypt()), 0, "encrypted ");
    assert_eq!(rules(&f.image), before);
    assert_eq!(fs::read_to_string(stream(&f.image)).unwrap(), mark);
    assert_exit(&run_bounded(&mut f.decrypt()), 0, "decrypted ");
    assert_eq!(rules(&f.image), before);
    assert_eq!(fs::read_to_string(stream(&f.image)).unwrap(), mark);
}

// only-on: macos, linux: making a symlink takes no privilege
#[cfg(unix)]
#[test]
fn a_symlink_stays_one_and_its_target_is_converted() {
    let f = Fixture::new();
    let folder = f.env.dir().join("links");
    fs::create_dir(&folder).unwrap();
    let link = folder.join("l.chonk");
    std::os::unix::fs::symlink("../v.chonk", &link).unwrap();
    let mut cmd = f.env.command();
    cmd.arg("encrypt")
        .arg(&link)
        .arg("--new-key-file")
        .arg(&f.key)
        .arg("--no-recovery-code");
    assert_exit(&run_bounded(&mut cmd), 0, "encrypted ");
    assert_eq!(fs::read_link(&link).unwrap(), Path::new("../v.chonk"));
    assert_eq!(fs::read_dir(&folder).unwrap().count(), 1);
    f.assert_whole(true);
}

#[test]
fn no_output_or_log_holds_the_key() {
    let f = Fixture::new();
    for encrypted in [false, true] {
        let mut cmd = f.convert(encrypted);
        cmd.env("CHONKFS_LOG", "trace");
        let o = run_bounded(&mut cmd);
        assert_exit(&o, 0, "preflight");
        let line = fs::read_to_string(&f.key).unwrap();
        let hex = line.split(':').nth(1).unwrap();
        assert_eq!(hex.len(), 64);
        let said = format!("{}{}", text(&o.stdout), text(&o.stderr));
        assert!(!said.contains(hex));
    }
}

/// A small disk of its own, gone when dropped.
// only-on: macos: a disk image is mounted without privileges
#[cfg(target_os = "macos")]
struct Disk {
    at: PathBuf,
}

#[cfg(target_os = "macos")]
impl Disk {
    fn new(env: &Env, format: &str, megabytes: u32) -> Self {
        let file = env.dir().join(format!("{format}.dmg"));
        let at = env.dir().join(format);
        fs::create_dir(&at).unwrap();
        let hdiutil = |args: &[&std::ffi::OsStr]| {
            let o = run_bounded(Command::new("hdiutil").args(args));
            assert!(o.status.success(), "{o:?}");
        };
        let size = format!("{megabytes}m");
        hdiutil(&[
            "create".as_ref(),
            "-size".as_ref(),
            size.as_ref(),
            "-fs".as_ref(),
            format.as_ref(),
            "-volname".as_ref(),
            "CHONKFS".as_ref(),
            file.as_os_str(),
        ]);
        hdiutil(&[
            "attach".as_ref(),
            "-nobrowse".as_ref(),
            "-mountpoint".as_ref(),
            at.as_os_str(),
            file.as_os_str(),
        ]);
        Self { at }
    }
}

#[cfg(target_os = "macos")]
impl Drop for Disk {
    fn drop(&mut self) {
        let o = run_bounded(Command::new("hdiutil").arg("detach").arg(&self.at));
        if !o.status.success() {
            eprintln!("left behind: {}: {o:?}", self.at.display());
        }
    }
}

// only-on: macos: a disk image is mounted without privileges
#[cfg(target_os = "macos")]
#[test]
fn a_disk_without_room_is_refused_and_one_that_fills_up_loses_nothing() {
    let mut f = Fixture::new();
    let disk = Disk::new(&f.env, "HFS+", 12);
    let image = disk.at.join("v.chonk");
    fs::copy(&f.image, &image).unwrap();
    f.image = image;
    let before = fs::read(&f.image).unwrap();
    let temporary = disk.at.join("v.chonk.converting");
    let fill = |leave: usize| {
        let full = disk.at.join("fill");
        let mut file = fs::File::create(&full).unwrap();
        let mut last = Vec::new();
        while file.write_all(&[7; 4096]).is_ok() {
            last.push(());
        }
        let len = (last.len() * 4096).saturating_sub(leave) as u64;
        file.set_len(len).unwrap();
        file.sync_all().unwrap();
        full
    };

    let filler = fill(1 << 20);
    let o = run_bounded(&mut f.encrypt());
    assert_exit(&o, 2, "not enough free space");
    assert_exit(&o, 2, "at most ");
    assert_exit(&o, 2, "are free");
    assert!(!f.key.exists());
    fs::remove_file(filler).unwrap();

    // Room at first, gone when it writes.
    let mut cmd = f.encrypt();
    cmd.arg("--machine");
    let mut running = Running::start(cmd);
    wait_ready(&running);
    let filler = fill(300_000);
    running.say("go");
    assert_eq!(running.code(), Some(2));
    let said = running.errors();
    assert!(said.contains("No space left on device"), "{said}");
    assert!(said.contains("v.chonk is unchanged"), "{said}");
    assert!(!temporary.exists());
    fs::remove_file(filler).unwrap();
    assert!(fs::read(&f.image).unwrap() == before);
    f.assert_opens(false);
}

/// The file systems of USB disks give an empty file no number of its own, keep
/// no permissions and take attributes as files beside the file.
// only-on: macos: a disk image is mounted without privileges
#[cfg(target_os = "macos")]
#[test]
fn a_volume_on_a_usb_disk_is_converted_and_a_cancel_leaves_nothing() {
    use rustix::process::{Pid, Signal, kill_process};
    for format in ["MS-DOS FAT32", "ExFAT"] {
        let mut f = Fixture::new();
        let disk = Disk::new(&f.env, format, 64);
        let image = disk.at.join("v.chonk");
        fs::copy(&f.image, &image).unwrap();
        f.image = image;
        f.key = disk.at.join("v.key");
        let temporary = disk.at.join("v.chonk.converting");
        // Without what the system keeps there.
        let names = || {
            let mut names: Vec<String> = fs::read_dir(&disk.at)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .filter(|n| !n.starts_with('.'))
                .collect();
            names.sort();
            names
        };
        let marker = f.env.dir().join("paused");
        for encrypted in [false, true] {
            let before = fs::read(&f.image).unwrap();
            for stage in [
                "keyed", "created", "copying", "copied", "checked", "dressed",
            ] {
                let mut running = Running::paused(f.convert(encrypted), stage, &marker);
                assert_eq!(temporary.exists(), stage != "keyed", "{format} {stage}");
                let pid = Pid::from_raw(i32::try_from(running.child.id()).unwrap()).unwrap();
                kill_process(pid, Signal::INT).unwrap();
                assert_eq!(running.code(), Some(2), "{format} {stage}");
                let said = running.errors();
                assert!(said.contains("v.chonk is unchanged"), "{format}: {said}");
                fs::remove_file(&marker).unwrap();
                assert_eq!(names(), ["v.chonk", "v.key"], "{format} {stage}");
                assert!(fs::read(&f.image).unwrap() == before, "{format} {stage}");
            }
            // Somebody else's file in its place, as empty as ours.
            let mut running = Running::paused(f.convert(encrypted), "created", &marker);
            fs::remove_file(&temporary).unwrap();
            fs::write(&temporary, "").unwrap();
            fs::remove_file(&marker).unwrap();
            assert_eq!(running.code(), Some(2), "{format}");
            let said = running.errors();
            assert!(said.contains("was replaced meanwhile"), "{format}: {said}");
            assert_eq!(names(), ["v.chonk", "v.chonk.converting", "v.key"]);
            fs::remove_file(&temporary).unwrap();

            let o = run_bounded(f.convert(encrypted).env(RENAME, "before"));
            assert_exit(&o, 2, "v.chonk is unchanged");
            assert_eq!(names(), ["v.chonk", "v.key"], "{format}");

            assert_exit(&run_bounded(&mut f.convert(encrypted)), 0, "crypted ");
            assert_eq!(names(), ["v.chonk", "v.key"], "{format}");
            f.assert_opens(!encrypted);
        }
    }
}

/// A mounted volume can't be converted. Gated like the mount suites.
#[test]
#[ignore = "mounts a volume; needs CHONKFS_MOUNT_TESTS=1"]
fn a_mounted_volume_is_refused() {
    if !common::enabled() {
        return;
    }
    let f = Fixture::new();
    let mp = f.env.mountpoint();
    f.env.mount_bg(&f.image, &mp, &[]);
    let o = run_bounded(&mut f.encrypt());
    assert_exit(&o, 2, "in use");
    assert!(!f.key.exists() && !f.temporary().exists());
    assert_exit(&f.env.eject(&mp), 0, "");
    f.assert_whole(false);
}
