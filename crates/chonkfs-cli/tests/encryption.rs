//! Encrypted images from the command line: the key options, the exit code of
//! each way of not having a key, `create --encrypt` and `key`. The mounted
//! case is in `mount.rs`.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;
#[cfg(unix)]
use std::time::{Duration, Instant};

use chonkfs_format::{HEADER_SIZE, Header};
use common::{Env, run_bounded, run_input, text};

const KEY_NEEDED: i32 = 20;
const WRONG_KEY: i32 = 21;
const CANCELLED: i32 = 22;
const KEY_FILE: i32 = 23;

/// An encrypted image in its own env, with its key file (in another folder)
/// and its recovery code.
struct Volume {
    env: Env,
    image: PathBuf,
    key: PathBuf,
    code: String,
}

impl Volume {
    fn new() -> Self {
        let env = Env::new();
        let image = env.dir().join("v.chonk");
        let keys = env.dir().join("keys");
        fs::create_dir(&keys).unwrap();
        let key = keys.join("v.key");
        let o = env.chonkfs(&[
            "create".as_ref(),
            "--encrypt".as_ref(),
            "--new-key-file".as_ref(),
            key.as_os_str(),
            image.as_os_str(),
        ]);
        assert_eq!(o.status.code(), Some(0), "{o:?}");
        let code = code_in(&o);
        Self {
            env,
            image,
            key,
            code,
        }
    }

    /// Changes every header copy as something without the key would, and
    /// returns the image.
    fn alter_header(&self) -> Vec<u8> {
        let mut bytes = fs::read(&self.image).unwrap();
        let tail = bytes.len() - HEADER_SIZE;
        for at in [0, HEADER_SIZE, tail] {
            let Ok(mut header) = Header::decode(&bytes[at..at + HEADER_SIZE]) else {
                continue;
            };
            header.writer_version.push('x');
            let forged = header.encode_checked(|_| Ok::<_, chonkfs_format::FormatError>([0; 32]));
            let forged = forged.unwrap();
            bytes[at..at + HEADER_SIZE].copy_from_slice(&forged);
        }
        fs::write(&self.image, &bytes).unwrap();
        bytes
    }

    /// `chonkfs <args…> <image> [after…]`.
    fn run(&self, args: &[&str], after: &[&str]) -> Output {
        let mut cmd = self.env.command();
        cmd.args(args).arg(&self.image).args(after);
        run_bounded(&mut cmd)
    }

    /// [`run`](Self::run) with the key file.
    fn keyed(&self, args: &[&str], after: &[&str]) -> Output {
        self.with_key(&self.key, args, after)
    }

    fn with_key(&self, key: &Path, args: &[&str], after: &[&str]) -> Output {
        let mut cmd = self.env.command();
        cmd.args(args)
            .arg("--key-file")
            .arg(key)
            .arg(&self.image)
            .args(after);
        run_bounded(&mut cmd)
    }

    /// [`run`](Self::run) with `typed` as the recovery code.
    fn typed(&self, typed: &str, args: &[&str], after: &[&str]) -> Output {
        let mut cmd = self.env.command();
        cmd.args(args)
            .arg("--recovery-code")
            .arg(&self.image)
            .args(after);
        run_input(&mut cmd, typed.as_bytes())
    }

    /// The key file of another volume: a good key file that doesn't open this
    /// one.
    fn foreign_key(&self) -> PathBuf {
        let other = self.env.dir().join("other.chonk");
        let key = self.env.dir().join("keys/other.key");
        let o = self.env.chonkfs(&[
            "create".as_ref(),
            "--encrypt".as_ref(),
            "--new-key-file".as_ref(),
            key.as_os_str(),
            other.as_os_str(),
        ]);
        assert_eq!(o.status.code(), Some(0), "{o:?}");
        key
    }

    /// The secrets as they could show up in text.
    fn secrets(&self) -> Vec<String> {
        let hex = fs::read_to_string(&self.key)
            .unwrap()
            .trim_end()
            .split(':')
            .nth(1)
            .unwrap()
            .to_owned();
        assert_eq!(hex.len(), 64);
        vec![hex, self.code.clone(), self.code.replace('-', "")]
    }

    /// The `key list` lines of one kind, as ids.
    fn ids(&self, kind: &str) -> Vec<String> {
        let o = self.keyed(&["key", "list"], &[]);
        assert_eq!(o.status.code(), Some(0), "{o:?}");
        text(&o.stdout)
            .lines()
            .filter(|l| l.contains(kind))
            .filter_map(|l| l.split_whitespace().next())
            .filter(|id| id.len() == 16)
            .map(str::to_owned)
            .collect()
    }
}

/// The recovery code an output prints.
fn code_in(o: &Output) -> String {
    let out = text(&o.stdout);
    let mut lines = out.lines();
    lines
        .find(|l| l.starts_with("recovery code, shown only now"))
        .unwrap_or_else(|| panic!("no code: {out}"));
    let code = lines.next().unwrap().trim().to_owned();
    assert_eq!(code.len(), 39, "{code}");
    code
}

fn assert_exit(o: &Output, code: i32, needle: &str) {
    assert_eq!(o.status.code(), Some(code), "{o:?}");
    let said = format!("{}{}", text(&o.stdout), text(&o.stderr));
    assert!(said.contains(needle), "no {needle:?} in {said}");
}

/// Every command that opens an image, and what follows the image.
fn commands(source: &str) -> Vec<(Vec<&'static str>, Vec<&str>)> {
    vec![
        (vec!["check"], vec![]),
        (vec!["scrub", "--dry-run"], vec![]),
        (vec!["scrub"], vec![]),
        (vec!["upgrade"], vec![]),
        (vec!["import"], vec![source]),
        (vec!["squeeze"], vec![]),
        (vec!["squeeze", "--compact"], vec![]),
        (vec!["rollback"], vec![]),
        (vec!["key", "add", "--new-recovery-code"], vec![]),
        (vec!["key", "remove"], vec!["0000000000000000"]),
        (vec!["mount"], vec![]),
    ]
}

#[test]
fn a_command_without_the_key_or_with_the_wrong_one_names_why() {
    let v = Volume::new();
    let source = v.env.dir().join("source.txt");
    fs::write(&source, "hello").unwrap();
    let source = source.to_str().unwrap();
    let wrong = v.foreign_key();
    let missing = v.env.dir().join("nowhere.key");
    let junk = v.env.dir().join("junk.key");
    fs::write(&junk, "not a key").unwrap();
    let wrong_code = {
        // A code that is well formed and opens nothing here.
        let o = v.env.chonkfs(&[
            "create".as_ref(),
            "--encrypt".as_ref(),
            "--new-key-file".as_ref(),
            v.env.dir().join("keys/third.key").as_os_str(),
            v.env.dir().join("third.chonk").as_os_str(),
        ]);
        code_in(&o)
    };
    let before = fs::read(&v.image).unwrap();

    for (args, after) in commands(source) {
        let o = v.run(&args, &after);
        assert_exit(&o, KEY_NEEDED, "give --key-file PATH or --recovery-code");
        let o = v.with_key(&wrong, &args, &after);
        assert_exit(&o, WRONG_KEY, "this key file doesn't open");
        let o = v.typed(&wrong_code, &args, &after);
        assert_exit(&o, WRONG_KEY, "this recovery code doesn't open");
        let o = v.with_key(&missing, &args, &after);
        assert_exit(&o, KEY_FILE, "can't read the key file");
        let o = v.with_key(&junk, &args, &after);
        assert_exit(&o, KEY_FILE, "is not a chonkfs key file");
    }
    // `info` and `key list` show what needs no key, and refuse a bad one.
    let o = v.run(&["info"], &[]);
    assert_exit(&o, 0, "encrypted yes");
    assert!(!text(&o.stdout).contains("\ncontents "), "{o:?}");
    let o = v.run(&["key", "list"], &[]);
    assert_exit(&o, 0, "ways      2: 1 key file, 1 recovery code");
    assert!(!text(&o.stdout).contains("v.key"), "{o:?}");
    for args in [&["info"][..], &["key", "list"]] {
        assert_exit(&v.with_key(&wrong, args, &[]), WRONG_KEY, "doesn't open");
        assert_exit(&v.with_key(&missing, args, &[]), KEY_FILE, "can't read");
    }
    assert!(fs::read(&v.image).unwrap() == before, "the image changed");
    assert!(v.env.registry_entries().is_empty());
}

#[test]
fn a_mistyped_or_missing_recovery_code_is_not_a_damaged_image() {
    let v = Volume::new();
    let mut mistyped = v.code.clone().into_bytes();
    mistyped[0] = if mistyped[0] == b'7' { b'8' } else { b'7' };
    let mistyped = String::from_utf8(mistyped).unwrap();
    assert_exit(
        &v.typed(&mistyped, &["check"], &[]),
        WRONG_KEY,
        "is mistyped",
    );
    for nothing in ["", "\n", "   \n"] {
        let o = v.typed(nothing, &["check"], &[]);
        assert_exit(&o, CANCELLED, "no recovery code was entered");
    }
    // Lower case and no dashes are the same code.
    let loose = format!("{}\r\n", v.code.replace('-', " ").to_lowercase());
    assert_exit(&v.typed(&loose, &["check"], &[]), 0, "OK");
}

#[test]
fn a_key_for_an_image_that_is_not_encrypted_is_refused() {
    let v = Volume::new();
    let plain = v.env.image("plain");
    let source = v.env.dir().join("source.txt");
    fs::write(&source, "hello").unwrap();
    let before = fs::read(&plain).unwrap();
    let mut commands = commands(source.to_str().unwrap());
    commands.push((vec!["info"], vec![]));
    commands.push((vec!["key", "list"], vec![]));
    for (args, after) in commands {
        let mut cmd = v.env.command();
        cmd.args(&args)
            .arg("--key-file")
            .arg(&v.key)
            .arg(&plain)
            .args(&after);
        assert_exit(&run_bounded(&mut cmd), 2, "is not encrypted");
    }
    assert!(fs::read(&plain).unwrap() == before, "the image changed");
    let o = v
        .env
        .chonkfs(&["key".as_ref(), "list".as_ref(), plain.as_os_str()]);
    assert_exit(&o, 0, "encrypted no");
}

#[test]
fn every_command_works_with_the_key_file_and_with_the_code() {
    let v = Volume::new();
    let source = v.env.dir().join("source.txt");
    fs::write(&source, "hello ".repeat(20_000)).unwrap();
    let source = source.to_str().unwrap();

    assert_exit(&v.keyed(&["import"], &[source]), 0, "imported");
    assert_exit(&v.keyed(&["check"], &[]), 0, "OK");
    assert_exit(&v.typed(&v.code, &["check"], &[]), 0, "OK");
    assert_exit(
        &v.keyed(&["check", "--rollback", "1"], &[]),
        0,
        "rolled back 1",
    );
    assert_exit(&v.keyed(&["info"], &[]), 0, "in 1 file,");
    assert_exit(&v.typed(&v.code, &["info"], &[]), 0, "in 1 file,");
    assert_exit(&v.keyed(&["squeeze"], &[]), 0, "squeezed");
    assert_exit(
        &v.typed(&v.code, &["squeeze", "--compact"], &[]),
        0,
        "compacted",
    );
    assert_exit(&v.keyed(&["scrub", "--dry-run"], &[]), 0, "OK");
    assert_exit(&v.typed(&v.code, &["scrub"], &[]), 0, "OK");
    assert_exit(&v.keyed(&["upgrade"], &[]), 0, "nothing to do");
    assert_exit(
        &v.typed(&v.code, &["rollback"], &[]),
        0,
        "kept, newest first",
    );
    assert_exit(&v.keyed(&["info"], &[]), 0, "in 1 file,");
    let o = v.keyed(&["check"], &[]);
    assert_exit(&o, 0, "encrypted");
}

#[test]
fn rolling_back_an_encrypted_image_needs_the_key_and_keeps_it_closed() {
    let v = Volume::new();
    let source = v.env.dir().join("source.txt");
    fs::write(&source, "hello").unwrap();
    assert_exit(
        &v.keyed(&["import"], &[source.to_str().unwrap()]),
        0,
        "imported",
    );
    let o = v.keyed(&["rollback"], &["1"]);
    assert_exit(&o, 0, "OK");
    assert_exit(&v.keyed(&["check"], &[]), 0, "OK");
    assert_exit(&v.run(&["check"], &[]), KEY_NEEDED, "is encrypted");
}

#[test]
fn ways_in_are_added_and_removed_but_never_the_last_lasting_one() {
    let v = Volume::new();
    let second = v.env.dir().join("keys/second.key");
    let o = v.keyed(&["key", "add", "--new-key-file"], &[]);
    assert_eq!(o.status.code(), Some(2), "{o:?}");
    let mut cmd = v.env.command();
    cmd.args(["key", "add", "--new-key-file"])
        .arg(&second)
        .arg("--key-file")
        .arg(&v.key)
        .arg(&v.image);
    assert_exit(&run_bounded(&mut cmd), 0, "added     key file");
    assert_exit(&v.with_key(&second, &["check"], &[]), 0, "OK");

    let o = v.keyed(&["key", "add", "--new-recovery-code"], &[]);
    assert_exit(&o, 0, "added     recovery code");
    let code = code_in(&o);
    assert_exit(&v.typed(&code, &["check"], &[]), 0, "OK");

    let o = v.keyed(&["key", "list"], &[]);
    assert_exit(&o, 0, "ways      4");
    let out = text(&o.stdout);
    assert!(out.contains("v.key") && out.contains("second.key"), "{out}");

    // By key file, by id.
    let o = v.keyed(&["key", "remove"], &[second.to_str().unwrap()]);
    assert_exit(&o, 0, "removed");
    assert_exit(&o, 0, "decrypt the volume and encrypt it again");
    assert_exit(
        &v.with_key(&second, &["check"], &[]),
        WRONG_KEY,
        "doesn't open",
    );
    let codes = v.ids("recovery code");
    assert_eq!(codes.len(), 2);
    for id in &codes {
        assert_exit(&v.keyed(&["key", "remove"], &[id]), 0, "removed");
    }
    assert_exit(&v.typed(&code, &["check"], &[]), WRONG_KEY, "doesn't open");
    let o = v.keyed(&["key", "remove"], &[&codes[0]]);
    assert_exit(&o, 2, "no way into");

    // The last key file stays.
    let before = v.ids("key file");
    assert_eq!(before.len(), 1);
    let o = v.keyed(&["key", "remove"], &[&before[0]]);
    assert_exit(&o, 2, "no key file or recovery code would be left");
    assert_eq!(v.ids("key file"), before);
    assert_exit(&v.keyed(&["check"], &[]), 0, "OK");

    // An existing key file, so one opens two volumes.
    let other = v.foreign_key();
    let mut cmd = v.env.command();
    cmd.args(["key", "add", "--from-key-file"])
        .arg(&other)
        .arg("--key-file")
        .arg(&v.key)
        .arg(&v.image);
    assert_exit(&run_bounded(&mut cmd), 0, "added     key file");
    assert_exit(&v.with_key(&other, &["check"], &[]), 0, "OK");
}

#[test]
fn create_encrypt_makes_the_key_file_first_and_keeps_it() {
    let env = Env::new();
    let keys = env.dir().join("keys");
    fs::create_dir(&keys).unwrap();
    let create = |image: &Path, key: &Path, extra: &[&str]| {
        let mut cmd = env.command();
        cmd.args(["create", "--encrypt", "--new-key-file"])
            .arg(key)
            .args(extra)
            .arg(image);
        run_bounded(&mut cmd)
    };

    let image = env.dir().join("v.chonk");
    let key = keys.join("v.key");
    let o = create(&image, &key, &["--no-recovery-code"]);
    assert_exit(&o, 0, "encrypted");
    assert!(!text(&o.stdout).contains("recovery code, shown"), "{o:?}");
    assert!(!text(&o.stderr).contains("own folder"), "{o:?}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&key).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert!(!text(&o.stderr).contains("file permissions"), "{o:?}");
    }

    // An existing image: refused, and no key file is made for it.
    let o = create(&image, &keys.join("again.key"), &[]);
    assert_exit(&o, 2, "already exists");
    assert!(!keys.join("again.key").exists());
    // An existing key file is never touched, and no image is made.
    let held = fs::read(&key).unwrap();
    let o = create(&env.dir().join("w.chonk"), &key, &[]);
    assert_exit(&o, 2, "can't create the key file");
    assert_eq!(fs::read(&key).unwrap(), held);
    assert!(!env.dir().join("w.chonk").exists());
    // The image fails after the key file: the key file stays.
    let kept = keys.join("kept.key");
    let o = create(&env.dir().join("no-such-folder/x.chonk"), &kept, &[]);
    assert_exit(&o, 2, "was made and is kept");
    assert!(kept.exists());
    // Beside the image: allowed, with a warning.
    let beside = env.dir().join("beside.key");
    let o = create(&env.dir().join("b.chonk"), &beside, &[]);
    assert_exit(&o, 0, "own folder");
    // The options come together.
    let o = env.chonkfs(&["create".as_ref(), "--encrypt".as_ref(), image.as_os_str()]);
    assert_eq!(o.status.code(), Some(2), "{o:?}");
}

/// The key file and the recovery code conflict, and an altered header is not
/// a wrong key.
#[test]
fn an_altered_header_is_said_to_be_altered() {
    let v = Volume::new();
    let o = v.typed(
        &v.code,
        &["check", "--key-file", v.key.to_str().unwrap()],
        &[],
    );
    assert_eq!(o.status.code(), Some(2), "{o:?}");
    assert!(text(&o.stderr).contains("cannot be used with"), "{o:?}");

    let bytes = v.alter_header();
    for args in [&["check"][..], &["squeeze"], &["mount"]] {
        let o = v.keyed(args, &[]);
        assert_exit(&o, 2, "altered");
        assert!(!text(&o.stderr).contains("doesn't open"), "{o:?}");
    }
    assert!(fs::read(&v.image).unwrap() == bytes, "the image changed");
}

#[test]
fn unlock_info_says_what_opening_takes() {
    use chonkfs_registry::unlock::{UnlockInfo, WayKind};

    let v = Volume::new();
    let info = |image: &Path| {
        let o = v
            .env
            .chonkfs(&["-q".as_ref(), "unlock-info".as_ref(), image.as_os_str()]);
        assert_eq!(o.status.code(), Some(0), "{o:?}");
        UnlockInfo::decode(&text(&o.stdout)).unwrap()
    };
    let got = info(&v.image);
    assert!(got.encrypted);
    assert_eq!(got.ways, [WayKind::KeyFile, WayKind::RecoveryCode]);
    assert!(!got.saved_key);
    // The stand-in store of these tests can ask; a release build has the
    // computer's own, which this test must not reach.
    #[cfg(debug_assertions)]
    assert_eq!(got.cannot_save, None);
    let got = info(&v.env.image("plain"));
    assert!(!got.encrypted && got.ways.is_empty());
    // Asked before an encryption: the computer's answer, not the volume's.
    #[cfg(debug_assertions)]
    {
        assert_eq!(got.cannot_save, None);
        let store = v.env.dir().join("keystore");
        fs::create_dir_all(&store).unwrap();
        fs::write(store.join("behaviour"), "cannot-ask").unwrap();
        let reason = info(&v.env.dir().join("plain.chonk")).cannot_save.unwrap();
        assert!(reason.contains("can't ask"), "{reason}");
    }

    let o = v
        .env
        .chonkfs(&["unlock-info".as_ref(), v.env.dir().join("none").as_os_str()]);
    assert_exit(&o, 2, "can't open");
}

/// Nothing a command prints or logs, at any verbosity, holds the key.
#[test]
fn no_output_or_log_holds_the_secret() {
    let v = Volume::new();
    let source = v.env.dir().join("source.txt");
    fs::write(&source, "hello").unwrap();
    let secrets = v.secrets();
    let loud = |args: &[&str], after: &[&str], typed: bool| {
        let mut cmd = v.env.command();
        cmd.env("CHONKFS_LOG", "trace").args(args);
        let o = if typed {
            cmd.arg("--recovery-code").arg(&v.image).args(after);
            run_input(&mut cmd, v.code.as_bytes())
        } else {
            cmd.arg("--key-file").arg(&v.key).arg(&v.image).args(after);
            run_bounded(&mut cmd)
        };
        assert_eq!(o.status.code(), Some(0), "{o:?}");
        let said = format!("{}{}", text(&o.stdout), text(&o.stderr));
        for secret in &secrets {
            assert!(!said.contains(secret.as_str()), "{args:?} printed the key");
        }
        said
    };
    let source = source.to_str().unwrap();
    for typed in [false, true] {
        let said = loud(&["squeeze"], &[], typed);
        // The children's logs are in there, so the search saw them.
        assert!(said.contains("preflight"), "no child logs to search");
        loud(&["check"], &[], typed);
        loud(&["info"], &[], typed);
        loud(&["key", "list"], &[], typed);
        loud(&["scrub"], &[], typed);
    }
    loud(&["import"], &[source], false);
}

/// Typed at a terminal, the code is asked for by a prompt that doesn't echo
/// it, and the terminal echoes again afterwards.
// only-on: macos, linux: a pseudo-terminal
#[cfg(unix)]
#[test]
fn a_typed_recovery_code_is_not_echoed() {
    // Runs `argv` in a new pseudo-terminal, types `line` once `prompt` shows,
    // and prints all the terminal showed.
    const SCRIPT: &str = r#"
import os, pty, select, sys, time
prompt, line, argv = sys.argv[1].encode(), sys.argv[2].encode(), sys.argv[3:]
pid, fd = pty.fork()
if pid == 0:
    os.execv(argv[0], argv)
shown, typed, end = b"", False, time.time() + 15
while time.time() < end:
    if select.select([fd], [], [], 0.1)[0]:
        try:
            piece = os.read(fd, 4096)
        except OSError:
            break
        if not piece:
            break
        shown += piece
    if not typed and prompt in shown:
        time.sleep(0.2)
        os.write(fd, line + b"\n")
        typed = True
os.kill(pid, 9) if time.time() >= end else None
os.waitpid(pid, 0)
sys.stdout.buffer.write(shown)
"#;
    let v = Volume::new();
    let shown = |prompt: &str, shell: &str| {
        let o = common::python(
            SCRIPT,
            &[
                prompt.as_ref(),
                v.code.as_ref(),
                "/bin/sh".as_ref(),
                "-c".as_ref(),
                shell.as_ref(),
                "sh".as_ref(),
                env!("CARGO_BIN_EXE_chonkfs").as_ref(),
                v.image.as_os_str(),
            ],
        );
        assert!(o.status.success(), "{o:?}");
        text(&o.stdout)
    };
    // The instrument: a terminal left as it is shows what is typed.
    let plain = shown("go: ", "printf 'go: '; read x; echo read");
    assert!(plain.contains(&v.code), "{plain:?}");

    let out = shown(
        "recovery code: ",
        "HOME=/nonexistent \"$1\" check --recovery-code \"$2\"; stty -a",
    );
    assert!(out.contains("recovery code: "), "{out:?}");
    assert!(out.contains("OK"), "{out:?}");
    assert!(!out.contains(&v.code), "the code was echoed: {out:?}");
    let restored = out.split_whitespace().any(|w| w == "echo");
    assert!(restored, "echo is still off: {out:?}");
}

/// A header read that never answers (the image on a dead mount; a FIFO here)
/// ends the command within its bound, and this process never opened it: that
/// open would not return either.
// only-on: macos, linux: a FIFO stands for a read that never returns
#[cfg(unix)]
#[test]
fn a_header_read_that_never_answers_ends_the_command_in_time() {
    let v = Volume::new();
    let fifo = v.env.dir().join("stuck.chonk");
    let made = run_bounded(std::process::Command::new("mkfifo").arg(&fifo));
    assert!(made.status.success(), "{made:?}");
    let source = v.env.dir().join("source.txt");
    fs::write(&source, "hello").unwrap();
    let mount = v.env.mountpoint();
    let commands: [(&[&str], Vec<&Path>); 9] = [
        (&["check"], vec![]),
        (&["scrub"], vec![]),
        (&["squeeze"], vec![]),
        (&["upgrade"], vec![]),
        (&["rollback"], vec![]),
        (&["import"], vec![&source]),
        (&["info"], vec![]),
        (&["key", "list"], vec![]),
        (&["mount"], vec![&mount]),
    ];
    let mut all: Vec<(Vec<&str>, Vec<&Path>)> = commands
        .into_iter()
        .map(|(args, after)| (args.to_vec(), after))
        .collect();
    all.push((vec!["unlock-info"], vec![]));
    for (args, after) in all {
        for keyed in [false, true] {
            if keyed && args == ["unlock-info"] {
                continue;
            }
            let mut cmd = v.env.command();
            cmd.env("CHONKFS_PREFLIGHT_TIMEOUT", "1").args(&args);
            if keyed {
                cmd.arg("--key-file").arg(&v.key);
            }
            cmd.arg(&fifo).args(&after);
            let started = Instant::now();
            let o = run_bounded(&mut cmd);
            assert_exit(&o, 2, "the preflight check took longer than 1 s");
            let took = started.elapsed();
            assert!(took < Duration::from_secs(8), "{args:?}: {took:?}");
        }
    }
    assert!(v.env.registry_entries().is_empty());
}

/// Saved keys, against the folder that stands in for the computer's store
/// (debug builds only, so nothing here can reach a real one).
#[cfg(debug_assertions)]
mod saved_key {
    use std::time::{Duration, Instant};

    use chonkfs_registry::unlock::{UnlockInfo, WayKind};

    use super::*;

    const SAVED_KEY: i32 = 24;

    impl Volume {
        fn store(&self) -> PathBuf {
            self.env.dir().join("keystore")
        }

        fn behaves(&self, words: &str) {
            fs::create_dir_all(self.store()).unwrap();
            fs::write(self.store().join("behaviour"), words).unwrap();
        }

        /// The stored items.
        fn items(&self) -> Vec<PathBuf> {
            let Ok(entries) = fs::read_dir(self.store()) else {
                return Vec::new();
            };
            entries
                .map(|e| e.unwrap().path())
                .filter(|p| {
                    p.file_name()
                        .is_some_and(|n| n.to_string_lossy().starts_with("item-"))
                })
                .collect()
        }

        fn calls(&self) -> Vec<String> {
            fs::read_to_string(self.store().join("calls"))
                .unwrap_or_default()
                .lines()
                .map(|l| l.split(' ').next().unwrap().to_owned())
                .collect()
        }

        fn forget_calls(&self) {
            let _ = fs::remove_file(self.store().join("calls"));
        }

        fn save(&self) {
            let o = self.keyed(&["key", "save"], &[]);
            assert_exit(&o, 0, "saved     a key");
        }

        fn info(&self) -> UnlockInfo {
            let o = self.env.chonkfs(&[
                "-q".as_ref(),
                "unlock-info".as_ref(),
                self.image.as_os_str(),
            ]);
            assert_eq!(o.status.code(), Some(0), "{o:?}");
            UnlockInfo::decode(&text(&o.stdout)).unwrap()
        }
    }

    #[test]
    fn a_saved_key_is_stored_and_used_when_no_key_is_given() {
        let v = Volume::new();
        v.save();
        assert_eq!(v.items().len(), 1);
        assert_eq!(v.calls(), ["save"], "saving asks nothing");
        assert_eq!(v.ids("saved key").len(), 1);
        let info = v.info();
        assert_eq!(
            info.ways,
            [WayKind::KeyFile, WayKind::RecoveryCode, WayKind::SavedKey]
        );
        assert!(info.saved_key, "{info:?}");
        assert_eq!(info.cannot_save, None);
        assert_eq!(v.calls(), ["save"], "unlock-info asks nothing");

        v.forget_calls();
        let secret: String = fs::read(&v.items()[0])
            .unwrap()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        for args in [&["check"][..], &["check", "--saved-key"]] {
            let mut cmd = v.env.command();
            cmd.env("CHONKFS_LOG", "trace").args(args).arg(&v.image);
            let o = run_bounded(&mut cmd);
            assert_eq!(o.status.code(), Some(0), "{o:?}");
            let said = format!("{}{}", text(&o.stdout), text(&o.stderr));
            assert!(said.contains("preflight"), "no child logs to search");
            assert!(!said.contains(&secret), "the saved key was printed");
        }
        assert_eq!(v.calls(), ["ask", "load", "ask", "load"], "asked first");

        v.forget_calls();
        // An explicit option wins, and `info` and `key list` never prompt.
        assert_eq!(v.keyed(&["check"], &[]).status.code(), Some(0));
        assert_eq!(v.run(&["info"], &[]).status.code(), Some(0));
        assert_eq!(v.run(&["key", "list"], &[]).status.code(), Some(0));
        assert!(v.calls().is_empty(), "{:?}", v.calls());

        let again = v.run(&["key", "save"], &[]);
        assert_exit(&again, 0, "already");
        assert_eq!(v.items().len(), 1);
    }

    #[test]
    fn a_saved_key_that_cannot_be_used_names_the_key_file_and_removes_nothing() {
        let v = Volume::new();
        v.save();
        let item = v.items()[0].clone();
        let secret = fs::read(&item).unwrap();
        let image = fs::read(&v.image).unwrap();
        let limited = || fs::write(v.store().join("limit-ms"), "1500").unwrap();
        for (behaviour, code, needle) in [
            ("cancel", CANCELLED, "cancelled"),
            ("refuse-load", SAVED_KEY, "refused"),
            ("cannot-ask", SAVED_KEY, "can't ask"),
            ("hang-ask", CANCELLED, "in time"),
            ("hang-load", CANCELLED, "in time"),
        ] {
            v.behaves(behaviour);
            limited();
            for args in [&["check"][..], &["check", "--saved-key"]] {
                let started = Instant::now();
                let o = v.run(args, &[]);
                assert!(started.elapsed() < Duration::from_secs(15), "{behaviour}");
                assert_exit(&o, code, needle);
                assert!(text(&o.stderr).contains("--key-file"), "{o:?}");
                assert!(!text(&o.stderr).contains("preflight"), "{o:?}");
            }
        }
        v.behaves("");
        fs::write(&item, [9u8; 32]).unwrap();
        assert_exit(&v.run(&["check"], &[]), SAVED_KEY, "doesn't open");
        fs::write(&item, &secret).unwrap();
        assert_eq!(v.run(&["check"], &[]).status.code(), Some(0));
        assert!(fs::read(&v.image).unwrap() == image, "the image changed");

        // The right key on an altered header: said as with a key file, since
        // no other key would help.
        v.alter_header();
        for args in [&["check"][..], &["check", "--saved-key"]] {
            let o = v.run(args, &[]);
            assert_exit(&o, 2, "altered");
            assert!(!text(&o.stderr).contains("--key-file"), "{o:?}");
        }
        assert_eq!(v.items(), [item]);
    }

    #[test]
    fn without_a_saved_key_a_command_still_needs_one() {
        let v = Volume::new();
        assert_exit(&v.run(&["check"], &[]), KEY_NEEDED, "--recovery-code");
        assert_exit(
            &v.run(&["check", "--saved-key"], &[]),
            SAVED_KEY,
            "no key is saved",
        );
        v.save();
        // The item went, the slot stayed: as on another computer.
        fs::remove_file(&v.items()[0]).unwrap();
        v.forget_calls();
        assert_exit(&v.run(&["check"], &[]), KEY_NEEDED, "--recovery-code");
        assert!(v.calls().is_empty(), "asked for a key that isn't here");

        let o = v.keyed(&["check", "--saved-key"], &[]);
        assert_exit(&o, 2, "cannot be used with");
        let plain = v.env.image("plain");
        let o = v
            .env
            .chonkfs(&["check".as_ref(), "--saved-key".as_ref(), plain.as_os_str()]);
        assert_exit(&o, 2, "not encrypted");
    }

    #[test]
    fn forgetting_removing_and_decrypting_delete_the_item() {
        let v = Volume::new();
        assert_exit(&v.run(&["key", "forget"], &[]), 0, "no key of");

        v.save();
        // The slot comes first: without it the item would be lost for nothing.
        let mut read_only = fs::metadata(&v.image).unwrap().permissions();
        read_only.set_readonly(true);
        fs::set_permissions(&v.image, read_only.clone()).unwrap();
        // Root writes to a read-only file all the same.
        if fs::OpenOptions::new().write(true).open(&v.image).is_err() {
            assert_exit(&v.keyed(&["key", "forget"], &[]), 2, "can't open");
        }
        assert_eq!(v.items().len(), 1);
        #[allow(clippy::permissions_set_readonly_false)] // a temp file of this test
        read_only.set_readonly(false);
        fs::set_permissions(&v.image, read_only).unwrap();

        // Without a key option, the saved key itself opens the volume for it.
        v.forget_calls();
        assert_exit(&v.run(&["key", "forget"], &[]), 0, "forgot");
        assert_eq!(v.calls(), ["ask", "load", "delete"]);
        assert!(v.items().is_empty() && v.ids("saved key").is_empty());

        v.save();
        let id = v.ids("saved key")[0].clone();
        assert_exit(&v.keyed(&["key", "remove"], &[&id]), 0, "removed");
        assert!(v.items().is_empty());

        v.save();
        v.behaves("fail-delete");
        let o = v.keyed(&["key", "forget"], &[]);
        assert_exit(&o, 0, "forgot");
        assert!(text(&o.stderr).contains("couldn't be removed"), "{o:?}");
        assert!(v.ids("saved key").is_empty());
        v.behaves("");

        let before = v.items();
        v.save();
        assert_eq!(v.items().len(), before.len() + 1);
        v.forget_calls();
        assert_exit(&v.keyed(&["decrypt"], &[]), 0, "decrypted ");
        assert_eq!(v.items(), before, "the volume's item went");
        assert_eq!(v.calls(), ["delete"], "asked for nothing");
    }

    #[test]
    fn saving_is_refused_before_anything_changes_where_asking_is_impossible() {
        let v = Volume::new();
        let plain = v.env.image("plain");
        let before = (fs::read(&v.image).unwrap(), fs::read(&plain).unwrap());
        v.behaves("cannot-ask");
        assert_exit(&v.keyed(&["key", "save"], &[]), 2, "can't ask");
        assert_eq!(
            v.info()
                .cannot_save
                .as_deref()
                .map(|r| r.contains("can't ask")),
            Some(true)
        );

        let new = v.env.dir().join("new.chonk");
        let key = v.env.dir().join("keys/new.key");
        let o = v.env.chonkfs(&[
            "create".as_ref(),
            "--encrypt".as_ref(),
            "--save-key".as_ref(),
            "--new-key-file".as_ref(),
            key.as_os_str(),
            new.as_os_str(),
        ]);
        assert_exit(&o, 2, "can't ask");
        assert!(!new.exists() && !key.exists());

        let o = v.env.chonkfs(&[
            "encrypt".as_ref(),
            "--save-key".as_ref(),
            "--new-key-file".as_ref(),
            key.as_os_str(),
            plain.as_os_str(),
        ]);
        assert_exit(&o, 2, "can't ask");
        assert!(!key.exists());
        assert!(v.items().is_empty());
        assert!((fs::read(&v.image).unwrap(), fs::read(&plain).unwrap()) == before);
    }

    #[test]
    fn create_and_encrypt_can_save_a_key_and_exist_without_one() {
        let v = Volume::new();
        let new = v.env.dir().join("new.chonk");
        let key = v.env.dir().join("keys/new.key");
        let create = [
            "create".as_ref(),
            "--encrypt".as_ref(),
            "--save-key".as_ref(),
            "--no-recovery-code".as_ref(),
            "--new-key-file".as_ref(),
            key.as_os_str(),
            new.as_os_str(),
        ];
        assert_eq!(v.env.chonkfs(&create).status.code(), Some(0));
        assert_eq!(v.items().len(), 1);
        let o = v.env.chonkfs(&["check".as_ref(), new.as_os_str()]);
        assert_eq!(o.status.code(), Some(0), "{o:?}");

        let plain = v.env.image("plain");
        let o = v.env.chonkfs(&[
            "encrypt".as_ref(),
            "--save-key".as_ref(),
            "--no-recovery-code".as_ref(),
            "--use-key-file".as_ref(),
            key.as_os_str(),
            plain.as_os_str(),
        ]);
        assert_exit(&o, 0, "encrypted ");
        assert_eq!(v.items().len(), 2);
        let o = v.env.chonkfs(&["check".as_ref(), plain.as_os_str()]);
        assert_eq!(o.status.code(), Some(0), "{o:?}");

        v.behaves("fail-save");
        let other = v.env.image("other");
        let o = v.env.chonkfs(&[
            "encrypt".as_ref(),
            "--save-key".as_ref(),
            "--no-recovery-code".as_ref(),
            "--use-key-file".as_ref(),
            key.as_os_str(),
            other.as_os_str(),
        ]);
        assert_exit(&o, 0, "encrypted ");
        assert!(text(&o.stderr).contains("no key was saved"), "{o:?}");
        assert_eq!(v.items().len(), 2);
        let o = v.env.chonkfs(&[
            "key".as_ref(),
            "list".as_ref(),
            "--key-file".as_ref(),
            key.as_os_str(),
            other.as_os_str(),
        ]);
        assert!(!text(&o.stdout).contains("saved key"), "{o:?}");
    }
}
