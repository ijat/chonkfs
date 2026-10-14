//! The probe's decision: is this disk the placeholder of a mounted, local
//! macFUSE file system?
//!
//! DA calls the probe as `<probe> -p diskN removable readonly` and, after a
//! yes, `<probe> -k diskN` for a UUID (there is none, so `-k` is a no). DA ties
//! a mounted file system to its disk by comparing `f_mntfromname` with
//! `/dev/diskN` byte for byte, and [`verdict`] uses exactly that comparison.
//! Everything it can't positively match is [`Verdict::Unrecognized`].

use std::ffi::OsString;

/// One mounted file system, as the kernel lists it (owned copies of the
/// fields the probe needs, without their NUL terminators).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mount {
    /// File system type name (`f_fstypename`), e.g. `macfuse` or `apfs`.
    pub fstype: Vec<u8>,
    /// Mounted-from source (`f_mntfromname`), e.g. `/dev/disk4`.
    pub from: Vec<u8>,
    /// Mount point (`f_mntonname`).
    pub on: Vec<u8>,
    /// Whether the mount carries `MNT_LOCAL`.
    pub local: bool,
}

/// The probe's answer to DA.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// The disk is a mounted local macFUSE placeholder: DA may list it.
    Recognized,
    /// Anything else, including every case the probe can't be sure about.
    Unrecognized,
}

/// `FSUR_RECOGNIZED` from `<sys/loadable_fs.h>`: `(char)-1` as an exit status.
const FSUR_RECOGNIZED: i32 = 255;
/// `FSUR_UNRECOGNIZED` from `<sys/loadable_fs.h>`: `(char)-2` as an exit status.
const FSUR_UNRECOGNIZED: i32 = 254;

/// The exit status that tells DA `verdict`.
pub fn exit_code(verdict: Verdict) -> i32 {
    match verdict {
        Verdict::Recognized => FSUR_RECOGNIZED,
        Verdict::Unrecognized => FSUR_UNRECOGNIZED,
    }
}

/// Decides from the probe's argv (`args[0]` is the program) and the mount
/// list.
///
/// Recognized iff `args[1]` is `-p`, `args[2]` is a canonical `disk<u32>`
/// name, at least one mount comes from `/dev/<that name>`, and every mount
/// from it is a local `macfuse` file system. Later arguments are ignored.
pub fn verdict(args: &[OsString], mounts: &[Mount]) -> Verdict {
    let [_, flag, device, ..] = args else {
        return Verdict::Unrecognized;
    };
    if flag != "-p" {
        return Verdict::Unrecognized;
    }
    let Some(device) = canonical_disk(device) else {
        return Verdict::Unrecognized;
    };
    let source = format!("/dev/{device}");
    let mut same_device = mounts
        .iter()
        .filter(|m| m.from == source.as_bytes())
        .peekable();
    if same_device.peek().is_none() {
        return Verdict::Unrecognized;
    }
    // Fail closed on anything odd about the device's mounts, such as a second
    // record of another type.
    if same_device.all(|m| m.fstype == b"macfuse" && m.local) {
        Verdict::Recognized
    } else {
        Verdict::Unrecognized
    }
}

/// `device` if it is exactly `disk` followed by a canonical decimal `u32`
/// (no sign, no leading zero, ASCII digits only, nothing after it).
fn canonical_disk(device: &OsString) -> Option<&str> {
    let device = device.to_str()?;
    let unit: u32 = device.strip_prefix("disk")?.parse().ok()?;
    (format!("disk{unit}") == device).then_some(device)
}

/// Lists mounted file systems with `getfsstat(MNT_NOWAIT)`.
///
/// For the probe and for tests only: the CLI never reads the mount list.
/// `MNT_NOWAIT` returns the kernel's cached statistics without calling into
/// any file system, so a dead FUSE daemon can't block the probe. A record
/// whose type, source or mount point has no NUL inside its array is dropped.
/// More than 4096 records, or a list that keeps growing between calls, is an
/// error.
#[cfg(target_os = "macos")]
pub fn mounts() -> std::io::Result<Vec<Mount>> {
    use std::io;
    use std::mem::size_of;

    /// Upper bound on records (about 8.9 MB of `statfs`); fail closed above.
    const MAX_RECORDS: usize = 4096;
    /// Slack for mounts appearing between the count and the fetch.
    const SLACK: usize = 8;
    /// The first call plus at most three retries.
    const ATTEMPTS: usize = 4;

    for _ in 0..ATTEMPTS {
        // SAFETY: a null buffer with size 0 only asks for the record count;
        // getfsstat writes nothing.
        let count = unsafe { libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT) };
        let count = usize::try_from(count).map_err(|_| io::Error::last_os_error())?;
        if count > MAX_RECORDS {
            return Err(too_many());
        }
        let capacity = count + SLACK;
        let bytes = capacity
            .checked_mul(size_of::<libc::statfs>())
            .and_then(|b| libc::c_int::try_from(b).ok())
            .ok_or_else(too_many)?;
        let mut buf: Vec<libc::statfs> = Vec::with_capacity(capacity);
        // SAFETY: `buf` owns room for `capacity` records, which is exactly
        // `bytes` bytes; getfsstat writes at most `bytes` bytes into it and
        // returns how many whole records it wrote.
        let got = unsafe { libc::getfsstat(buf.as_mut_ptr(), bytes, libc::MNT_NOWAIT) };
        let got = usize::try_from(got).map_err(|_| io::Error::last_os_error())?;
        if got >= capacity {
            // A full buffer may be a truncated list: count again.
            continue;
        }
        // SAFETY: got < capacity, and the kernel initialised the first `got`
        // records; statfs is plain old data.
        unsafe { buf.set_len(got) };
        return Ok(buf.iter().filter_map(to_mount).collect());
    }
    Err(io::Error::other("the mount list kept growing"))
}

#[cfg(target_os = "macos")]
fn too_many() -> std::io::Error {
    std::io::Error::other("more than 4096 mounted file systems")
}

#[cfg(target_os = "macos")]
fn to_mount(s: &libc::statfs) -> Option<Mount> {
    // MNT_LOCAL is a positive c_int (0x1000); f_flags is its u32 bit set.
    let local_bit = libc::MNT_LOCAL as u32;
    Some(Mount {
        fstype: c_field(&s.f_fstypename)?,
        from: c_field(&s.f_mntfromname)?,
        on: c_field(&s.f_mntonname)?,
        local: s.f_flags & local_bit != 0,
    })
}

/// The bytes of a C string stored in a fixed array, without the NUL; `None`
/// if the array holds no NUL (never read past or truncated).
#[cfg(any(target_os = "macos", test))]
fn c_field(field: &[std::ffi::c_char]) -> Option<Vec<u8>> {
    // c_char is i8 or u8 by target; either way `as u8` keeps the byte.
    let bytes: Vec<u8> = field.iter().map(|&c| c as u8).collect();
    let end = bytes.iter().position(|&b| b == 0)?;
    Some(bytes[..end].to_vec())
}

#[cfg(test)]
mod tests {
    use std::ffi::c_char;
    #[cfg(unix)]
    use std::os::unix::ffi::OsStringExt;

    use super::*;

    fn args(list: &[&str]) -> Vec<OsString> {
        list.iter().map(OsString::from).collect()
    }

    fn mount(fstype: &str, from: &str, local: bool) -> Mount {
        Mount {
            fstype: fstype.into(),
            from: from.into(),
            on: b"/Volumes/x".to_vec(),
            local,
        }
    }

    fn placeholder() -> Vec<Mount> {
        vec![
            mount("apfs", "/dev/disk3s1s1", true),
            mount("macfuse", "/dev/disk4", true),
        ]
    }

    fn probe(list: &[&str], mounts: &[Mount]) -> Verdict {
        verdict(&args(list), mounts)
    }

    #[test]
    fn recognises_a_local_macfuse_placeholder() {
        let m = placeholder();
        assert_eq!(
            probe(&["p", "-p", "disk4", "removable", "readonly"], &m),
            Verdict::Recognized
        );
        assert_eq!(probe(&["p", "-p", "disk4"], &m), Verdict::Recognized);
    }

    #[test]
    fn rejects_other_mounts_of_the_device() {
        let a = ["p", "-p", "disk4", "removable", "readonly"];
        let cases: Vec<(&str, Vec<Mount>)> = vec![
            ("nonlocal", vec![mount("macfuse", "/dev/disk4", false)]),
            ("apfs", vec![mount("apfs", "/dev/disk4", true)]),
            ("upper case", vec![mount("MACFUSE", "/dev/disk4", true)]),
            ("suffix", vec![mount("macfuse2", "/dev/disk4", true)]),
            ("empty type", vec![mount("", "/dev/disk4", true)]),
            ("prefix device", vec![mount("macfuse", "/dev/disk40", true)]),
            (
                "mixed types",
                vec![
                    mount("macfuse", "/dev/disk4", true),
                    mount("apfs", "/dev/disk4", true),
                ],
            ),
            ("no mounts", vec![]),
        ];
        for (name, mounts) in cases {
            assert_eq!(probe(&a, &mounts), Verdict::Unrecognized, "{name}");
        }
        let m = vec![mount("macfuse", "/dev/disk4", true)];
        assert_eq!(
            probe(&["p", "-p", "disk40"], &m),
            Verdict::Unrecognized,
            "disk40 against /dev/disk4"
        );
    }

    #[test]
    fn rejects_non_canonical_device_arguments() {
        let m = placeholder();
        for device in [
            "disk",
            "disk01",
            "disk04",
            "disk4s1",
            "disk-1",
            "disk+4",
            "disk 4",
            "/dev/disk4",
            "disk4\n",
            "disk\u{0664}",
            "rdisk4",
            "",
        ] {
            assert_eq!(
                probe(&["p", "-p", device], &m),
                Verdict::Unrecognized,
                "{device:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn rejects_a_non_utf8_device_argument() {
        let mut a = args(&["p", "-p"]);
        a.push(OsString::from_vec(b"disk4\xff".to_vec()));
        assert_eq!(verdict(&a, &placeholder()), Verdict::Unrecognized);
    }

    #[test]
    fn rejects_other_flags_and_short_argv() {
        let m = placeholder();
        for list in [
            &["p", "-k", "disk4"][..],
            &["p", "-P", "disk4"],
            &["p", "--p", "disk4"],
            &["p", "-p"],
            &["p"],
            &[],
        ] {
            assert_eq!(probe(list, &m), Verdict::Unrecognized, "{list:?}");
        }
    }

    #[test]
    fn exit_codes_match_loadable_fs() {
        assert_eq!(exit_code(Verdict::Recognized), 255);
        assert_eq!(exit_code(Verdict::Unrecognized), 254);
    }

    #[test]
    fn c_fields_stop_at_nul_and_reject_unterminated_arrays() {
        let field = |b: &[u8]| b.iter().map(|&x| x as c_char).collect::<Vec<_>>();
        assert_eq!(c_field(&field(b"macfuse\0junk")), Some(b"macfuse".to_vec()));
        assert_eq!(c_field(&field(b"\0")), Some(Vec::new()));
        assert_eq!(c_field(&field(b"macfuse")), None);
        assert_eq!(c_field(&[]), None);
    }

    /// Known answer: the root file system is a local, non-macFUSE mount.
    #[cfg(target_os = "macos")]
    #[test]
    fn mounts_lists_the_root_as_local() -> std::io::Result<()> {
        let all = mounts()?;
        let root = all.iter().find(|m| m.on == b"/");
        assert!(
            root.is_some_and(|r| r.local && r.fstype != b"macfuse" && r.from.starts_with(b"/dev/")),
            "root mount: {root:?}"
        );
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn mnt_local_is_the_kernel_bit() {
        assert_eq!(libc::MNT_LOCAL as u32, 0x1000);
    }
}
