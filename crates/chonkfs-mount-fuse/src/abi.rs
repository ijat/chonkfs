//! The plain structs crossing the C boundary (mirrors of `csrc/chonkfs_fuse.h`)
//! and the pure conversions between them and `chonkfs-vfs` types.
//!
//! Nothing here is unsafe or needs libfuse, so it compiles and is tested in
//! the stub build too. Raw flag values are decoded with `rustix` constants,
//! never literal numbers.

#![cfg_attr(not(chonkfs_fuse), allow(dead_code))]

use std::ffi::CString;
use std::mem::size_of;
use std::os::unix::ffi::OsStrExt;
use std::time::Duration;

use chonkfs_vfs::{
    Attr, Entry, FileKind, MountError, MountOptions, OpenFlags, RenameFlags, SetAttr, StatFs,
    TimeSet, Timestamp, VfsError, XattrMode,
};
use rustix::fs::{FileType, OFlags, XattrFlags};

use crate::os;

/// `struct ck_time`: seconds and nanoseconds, signed as in `timespec`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct CkTime {
    pub secs: i64,
    pub nanos: i64,
}

/// `struct ck_ctx`: who sent a request.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct CkCtx {
    pub uid: u32,
    pub gid: u32,
    pub pid: u32,
}

/// `struct ck_attr`: an inode's attributes, `mode` with the file-type bits.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct CkAttr {
    pub ino: u64,
    pub size: u64,
    pub blocks: u64,
    pub rdev: u64,
    pub atime: CkTime,
    pub mtime: CkTime,
    pub ctime: CkTime,
    pub btime: CkTime,
    pub mode: u32,
    pub nlink: u32,
    pub uid: u32,
    pub gid: u32,
    pub flags: u32,
    pub pad: u32,
}

/// `struct ck_entry`: the reply to calls that hand out a lookup reference.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct CkEntry {
    pub attr: CkAttr,
    pub generation: u64,
    pub attr_timeout: f64,
    pub entry_timeout: f64,
}

/// `struct ck_attr_reply`: the reply to `getattr`/`setattr`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct CkAttrReply {
    pub attr: CkAttr,
    pub timeout: f64,
}

/// `struct ck_setattr`: requested attribute changes; `valid` holds `SET_*` bits.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct CkSetAttr {
    pub valid: u32,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    pub atime: CkTime,
    pub mtime: CkTime,
    pub ctime: CkTime,
    pub btime: CkTime,
    pub flags: u32,
    pub pad: u32,
}

/// `struct ck_statfs`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct CkStatfs {
    pub blocks: u64,
    pub blocks_free: u64,
    pub blocks_avail: u64,
    pub files: u64,
    pub files_free: u64,
    pub block_size: u32,
    pub io_size: u32,
}

// The C header asserts the same sizes; a mismatch fails one build or the other.
const _: () = assert!(size_of::<CkTime>() == 16);
const _: () = assert!(size_of::<CkCtx>() == 12);
const _: () = assert!(size_of::<CkAttr>() == 120);
const _: () = assert!(size_of::<CkEntry>() == 144);
const _: () = assert!(size_of::<CkAttrReply>() == 128);
const _: () = assert!(size_of::<CkSetAttr>() == 96);
const _: () = assert!(size_of::<CkStatfs>() == 48);

/// `CK_SET_*` bits of [`CkSetAttr::valid`] (same values as the C header).
pub(crate) mod set {
    pub const MODE: u32 = 1 << 0;
    pub const UID: u32 = 1 << 1;
    pub const GID: u32 = 1 << 2;
    pub const SIZE: u32 = 1 << 3;
    pub const ATIME: u32 = 1 << 4;
    pub const ATIME_NOW: u32 = 1 << 5;
    pub const MTIME: u32 = 1 << 6;
    pub const MTIME_NOW: u32 = 1 << 7;
    pub const CTIME: u32 = 1 << 8;
    pub const BTIME: u32 = 1 << 9;
    pub const FLAGS: u32 = 1 << 10;
}

/// Largest read or write FSKit sends (P8); also `f_iosize`.
pub(crate) const IO_SIZE: u32 = 1 << 20;

/// Permission bits of a mode.
const PERM_MASK: u32 = 0o7777;

const KINDS: [(FileKind, FileType); 7] = [
    (FileKind::File, FileType::RegularFile),
    (FileKind::Dir, FileType::Directory),
    (FileKind::Symlink, FileType::Symlink),
    (FileKind::Fifo, FileType::Fifo),
    (FileKind::Socket, FileType::Socket),
    (FileKind::CharDevice, FileType::CharacterDevice),
    (FileKind::BlockDevice, FileType::BlockDevice),
];

/// `S_IF*` bits of `t` as a `u32`. `mode_t` is 16 bits on macOS and 32 on
/// Linux; widening through `u64` compiles warning-free on both.
fn raw_mode(t: FileType) -> u32 {
    let wide: u64 = t.as_raw_mode().into();
    // Every S_IF* value fits in 16 bits.
    u32::try_from(wide).unwrap_or(0)
}

/// The file-type bits of a mode (`S_IFMT`), as the union of every type's bits.
fn type_mask() -> u32 {
    KINDS.iter().fold(0, |m, (_, t)| m | raw_mode(*t))
}

/// The `S_IF*` bits for `kind`.
pub(crate) fn type_bits(kind: FileKind) -> u32 {
    KINDS
        .iter()
        .find(|(k, _)| *k == kind)
        .map_or(0, |(_, t)| raw_mode(*t))
}

/// The kind a mode's `S_IF*` bits name, if any.
pub(crate) fn kind_of(mode: u32) -> Option<FileKind> {
    let bits = mode & type_mask();
    KINDS
        .iter()
        .find(|(_, t)| raw_mode(*t) == bits)
        .map(|(k, _)| *k)
}

/// Permission bits of a mode.
pub(crate) fn perm_of(mode: u32) -> u16 {
    // Masked to 12 bits, so the conversion can't fail.
    u16::try_from(mode & PERM_MASK).unwrap_or(0)
}

fn time_out(t: Timestamp) -> CkTime {
    CkTime {
        secs: t.secs,
        nanos: i64::from(t.nanos),
    }
}

fn time_in(t: CkTime) -> Result<Timestamp, VfsError> {
    let nanos = u32::try_from(t.nanos)
        .ok()
        .filter(|n| *n < 1_000_000_000)
        .ok_or(VfsError::InvalidArgument)?;
    Ok(Timestamp {
        secs: t.secs,
        nanos,
    })
}

/// Attributes as the shim wants them.
pub(crate) fn attr_out(a: &Attr) -> CkAttr {
    CkAttr {
        ino: a.ino.0,
        size: a.size,
        blocks: a.blocks,
        rdev: a.rdev,
        atime: time_out(a.atime),
        mtime: time_out(a.mtime),
        ctime: time_out(a.ctime),
        btime: time_out(a.btime),
        mode: type_bits(a.kind) | (u32::from(a.perm) & PERM_MASK),
        nlink: a.nlink,
        uid: a.uid,
        gid: a.gid,
        flags: a.flags,
        pad: 0,
    }
}

/// An entry reply with the mount's cache timeouts.
pub(crate) fn entry_out(e: &Entry, attr_timeout: Duration, entry_timeout: Duration) -> CkEntry {
    CkEntry {
        attr: attr_out(&e.attr),
        generation: e.generation,
        attr_timeout: attr_timeout.as_secs_f64(),
        entry_timeout: entry_timeout.as_secs_f64(),
    }
}

/// The attribute changes a `setattr` request asks for. `*_NOW` wins over an
/// explicit time; malformed timestamps are `InvalidArgument`.
pub(crate) fn setattr_in(s: &CkSetAttr) -> Result<SetAttr, VfsError> {
    let has = |bit: u32| s.valid & bit != 0;
    let time = |now: u32, at: u32, t: CkTime| -> Result<Option<TimeSet>, VfsError> {
        Ok(if has(now) {
            Some(TimeSet::Now)
        } else if has(at) {
            Some(TimeSet::At(time_in(t)?))
        } else {
            None
        })
    };
    Ok(SetAttr {
        perm: has(set::MODE).then(|| perm_of(s.mode)),
        uid: has(set::UID).then_some(s.uid),
        gid: has(set::GID).then_some(s.gid),
        size: has(set::SIZE).then_some(s.size),
        atime: time(set::ATIME_NOW, set::ATIME, s.atime)?,
        mtime: time(set::MTIME_NOW, set::MTIME, s.mtime)?,
        ctime: has(set::CTIME).then(|| time_in(s.ctime)).transpose()?,
        btime: has(set::BTIME).then(|| time_in(s.btime)).transpose()?,
        flags: has(set::FLAGS).then_some(s.flags),
    })
}

fn oflags(flags: i32) -> OFlags {
    OFlags::from_bits_retain(flags as std::ffi::c_uint)
}

/// How an `open`/`create` request opens the file.
///
/// `O_APPEND` is ignored on purpose (plan D24): FSKit strips it and sends
/// absolute, page-aligned offsets that re-send the tail page (P17); honouring
/// it would write that page again after the end of the file.
pub(crate) fn open_flags(flags: i32) -> OpenFlags {
    let f = oflags(flags);
    let access = f & OFlags::ACCMODE;
    OpenFlags {
        read: access != OFlags::WRONLY,
        write: access == OFlags::WRONLY || access == OFlags::RDWR,
        append: false,
        truncate: f.contains(OFlags::TRUNC),
    }
}

/// Whether a `create` request must fail on an existing name (`O_EXCL`).
pub(crate) fn exclusive(flags: i32) -> bool {
    oflags(flags).contains(OFlags::EXCL)
}

/// Rename modifiers (plan D19): `RENAME_EXCL` → `no_replace` (FSKit also sets
/// it on plain renames to a missing target), `RENAME_SWAP` → `exchange`; any
/// other bit, or both together, is `InvalidArgument`.
pub(crate) fn rename_flags(flags: u32) -> Result<RenameFlags, VfsError> {
    let f = rustix::fs::RenameFlags::from_bits_retain(flags);
    let known = rustix::fs::RenameFlags::NOREPLACE | rustix::fs::RenameFlags::EXCHANGE;
    if !(f - known).is_empty() || f.contains(known) {
        return Err(VfsError::InvalidArgument);
    }
    Ok(RenameFlags {
        no_replace: f.contains(rustix::fs::RenameFlags::NOREPLACE),
        exchange: f.contains(rustix::fs::RenameFlags::EXCHANGE),
    })
}

/// What a `setxattr` request means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum XattrAction {
    /// Store the value.
    Set(XattrMode),
    /// Remove the attribute; a missing one is not an error.
    Remove,
}

/// Decodes `setxattr` (plan D18). On macOS, macFUSE 5.4 delivers
/// `removexattr(2)` as a `SETXATTR` with an empty value and no create/replace
/// flag (F-R4), so that shape means "remove"; on Linux it is an empty value
/// (plan D7: Linux sends a real `REMOVEXATTR`). An empty value with
/// `XATTR_CREATE`/`XATTR_REPLACE` is a real empty value everywhere. Other flag bits (`XATTR_NOFOLLOW`, …) are resolved
/// by the kernel and ignored here. `position != 0` (resource-fork offsets) is
/// unsupported.
pub(crate) fn xattr_action(
    size: usize,
    flags: i32,
    position: u32,
) -> Result<XattrAction, VfsError> {
    if position != 0 {
        return Err(VfsError::Unsupported);
    }
    let f = XattrFlags::from_bits_retain(flags as std::ffi::c_uint);
    let create = f.contains(XattrFlags::CREATE);
    let replace = f.contains(XattrFlags::REPLACE);
    Ok(match (create, replace) {
        (true, true) => return Err(VfsError::InvalidArgument),
        (true, false) => XattrAction::Set(XattrMode::CreateOnly),
        (false, true) => XattrAction::Set(XattrMode::ReplaceOnly),
        (false, false) if size == 0 && os::EMPTY_PLAIN_SETXATTR_REMOVES => XattrAction::Remove,
        (false, false) => XattrAction::Set(XattrMode::Upsert),
    })
}

/// Copies `data` into a reply buffer of `cap` bytes, the way `getxattr` and
/// `listxattr` answer: `cap == 0` asks only for the length; a buffer that is
/// too small is `ERANGE` (`None` here), never a truncated value.
pub(crate) fn fit(data: &[u8], cap: usize) -> Option<(usize, bool)> {
    match cap {
        0 => Some((data.len(), false)),
        _ if data.len() > cap => None,
        _ => Some((data.len(), true)),
    }
}

/// `listxattr`'s wire format: every name followed by a NUL. Every stored
/// name is listed on every OS, including names outside Linux's namespaces
/// such as `com.apple.FinderInfo`: Linux's FUSE passes any name through, and
/// its tools skip or copy them without failing (A4 checked on Debian 13, see
/// the task notes; plan D7's filter is therefore not built).
pub(crate) fn xattr_list(names: &[Vec<u8>]) -> Vec<u8> {
    let mut out = Vec::with_capacity(names.iter().map(|n| n.len() + 1).sum());
    for name in names {
        out.extend_from_slice(name);
        out.push(0);
    }
    out
}

/// `statfs` as the shim wants it.
pub(crate) fn statfs_out(s: &StatFs) -> CkStatfs {
    CkStatfs {
        blocks: s.blocks,
        blocks_free: s.blocks_free,
        blocks_avail: s.blocks_avail,
        files: s.files,
        files_free: s.files_free,
        block_size: s.block_size,
        io_size: IO_SIZE,
    }
}

/// The argument vector for `fuse_session_new`: the OS's options
/// ([`os::mount_options`]), then `ro` when read-only.
pub(crate) fn mount_args(opts: &MountOptions) -> Result<Vec<CString>, MountError> {
    let mut args = vec!["chonkfs".to_owned()];
    for option in os::mount_options(opts) {
        args.push("-o".to_owned());
        args.push(option);
    }
    if opts.read_only {
        args.push("-o".to_owned());
        args.push("ro".to_owned());
    }
    args.into_iter()
        .map(|a| {
            CString::new(a).map_err(|_| MountError::Mount {
                detail: "mount option contains a NUL byte".into(),
            })
        })
        .collect()
}

/// The mount point as a C string.
pub(crate) fn mountpoint_arg(opts: &MountOptions) -> Result<CString, MountError> {
    CString::new(opts.mountpoint.as_os_str().as_bytes()).map_err(|_| MountError::Mount {
        detail: format!(
            "mount point {} contains a NUL byte",
            opts.mountpoint.display()
        ),
    })
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use chonkfs_vfs::Ino;

    use super::*;

    fn attr(kind: FileKind, perm: u16) -> Attr {
        Attr {
            ino: Ino(7),
            kind,
            perm,
            nlink: 3,
            uid: 501,
            gid: 20,
            size: 12345,
            blocks: 32,
            atime: Timestamp { secs: 1, nanos: 2 },
            mtime: Timestamp { secs: -3, nanos: 4 },
            ctime: Timestamp {
                secs: 5,
                nanos: 999_999_999,
            },
            btime: Timestamp { secs: 7, nanos: 0 },
            rdev: 0x0102,
            flags: 0x8000,
        }
    }

    #[test]
    fn attributes_carry_every_field() {
        let c = attr_out(&attr(FileKind::File, 0o644));
        assert_eq!(c.ino, 7);
        assert_eq!(c.mode, raw_mode(FileType::RegularFile) | 0o644);
        assert_eq!((c.nlink, c.uid, c.gid), (3, 501, 20));
        assert_eq!(
            (c.size, c.blocks, c.rdev, c.flags),
            (12345, 32, 0x0102, 0x8000)
        );
        assert_eq!(c.atime, CkTime { secs: 1, nanos: 2 });
        assert_eq!(c.mtime, CkTime { secs: -3, nanos: 4 });
        assert_eq!(
            c.ctime,
            CkTime {
                secs: 5,
                nanos: 999_999_999
            }
        );
        assert_eq!(c.btime, CkTime { secs: 7, nanos: 0 });
    }

    #[test]
    fn every_kind_round_trips_through_mode_bits() {
        for (kind, _) in KINDS {
            let mode = attr_out(&attr(kind, 0o7777)).mode;
            assert_eq!(kind_of(mode), Some(kind), "{kind:?}");
            assert_eq!(perm_of(mode), 0o7777);
        }
        assert_eq!(kind_of(0o644), None, "no type bits");
    }

    #[test]
    fn mode_masks_stray_permission_bits() {
        let c = attr_out(&attr(FileKind::Dir, 0o177_777));
        assert_eq!(c.mode, raw_mode(FileType::Directory) | 0o7777);
    }

    #[test]
    fn entries_carry_timeouts() {
        let e = Entry {
            attr: attr(FileKind::Symlink, 0o755),
            generation: 0,
        };
        let c = entry_out(&e, Duration::from_millis(1500), Duration::from_secs(2));
        assert_eq!(c.attr_timeout, 1.5);
        assert_eq!(c.entry_timeout, 2.0);
        assert_eq!(c.attr.ino, 7);
    }

    /// Plan D9: Linux asks for no name caching on insensitive volumes, and
    /// keeps the attribute timeout; case-sensitive volumes keep both.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_entry_replies_follow_the_volume_s_case_rules() {
        let e = Entry {
            attr: attr(FileKind::File, 0o644),
            generation: 0,
        };
        let one = Duration::from_secs(1);
        let reply = |case_insensitive| entry_out(&e, one, os::entry_timeout(one, case_insensitive));
        let (insensitive, sensitive) = (reply(true), reply(false));
        assert_eq!(
            (insensitive.attr_timeout, insensitive.entry_timeout),
            (1.0, 0.0)
        );
        assert_eq!(
            (sensitive.attr_timeout, sensitive.entry_timeout),
            (1.0, 1.0)
        );
    }

    #[test]
    fn empty_setattr_changes_nothing() {
        assert_eq!(setattr_in(&CkSetAttr::default()), Ok(SetAttr::default()));
    }

    #[test]
    fn setattr_decodes_every_field() {
        let s = CkSetAttr {
            valid: set::MODE
                | set::UID
                | set::GID
                | set::SIZE
                | set::ATIME
                | set::MTIME
                | set::CTIME
                | set::BTIME
                | set::FLAGS,
            mode: raw_mode(FileType::RegularFile) | 0o4755,
            uid: 501,
            gid: 20,
            size: 99,
            atime: CkTime { secs: 1, nanos: 1 },
            mtime: CkTime { secs: 2, nanos: 2 },
            ctime: CkTime { secs: 3, nanos: 3 },
            btime: CkTime { secs: 4, nanos: 4 },
            flags: 0x20,
            pad: 0,
        };
        let ts = |secs, nanos| Timestamp { secs, nanos };
        assert_eq!(
            setattr_in(&s),
            Ok(SetAttr {
                perm: Some(0o4755),
                uid: Some(501),
                gid: Some(20),
                size: Some(99),
                atime: Some(TimeSet::At(ts(1, 1))),
                mtime: Some(TimeSet::At(ts(2, 2))),
                ctime: Some(ts(3, 3)),
                btime: Some(ts(4, 4)),
                flags: Some(0x20),
            })
        );
    }

    #[test]
    fn setattr_now_wins_over_explicit_times() {
        let s = CkSetAttr {
            valid: set::ATIME | set::ATIME_NOW | set::MTIME_NOW,
            atime: CkTime { secs: 9, nanos: 0 },
            ..CkSetAttr::default()
        };
        let got = setattr_in(&s);
        assert_eq!(
            got.map(|s| (s.atime, s.mtime)),
            Ok((Some(TimeSet::Now), Some(TimeSet::Now)))
        );
    }

    #[test]
    fn setattr_rejects_bad_nanoseconds() {
        for nanos in [-1, 1_000_000_000, i64::MAX] {
            let s = CkSetAttr {
                valid: set::MTIME,
                mtime: CkTime { secs: 0, nanos },
                ..CkSetAttr::default()
            };
            assert_eq!(setattr_in(&s), Err(VfsError::InvalidArgument), "{nanos}");
        }
        // Bad values in fields that aren't being set don't matter.
        let s = CkSetAttr {
            valid: set::SIZE,
            mtime: CkTime { secs: 0, nanos: -5 },
            ..CkSetAttr::default()
        };
        assert!(setattr_in(&s).is_ok());
    }

    fn raw(f: OFlags) -> i32 {
        f.bits() as i32
    }

    #[test]
    fn open_flags_decode_access_and_truncate() {
        let ro = open_flags(raw(OFlags::RDONLY));
        assert!(ro.read && !ro.write && !ro.truncate);
        let wo = open_flags(raw(OFlags::WRONLY | OFlags::TRUNC));
        assert!(!wo.read && wo.write && wo.truncate);
        let rw = open_flags(raw(OFlags::RDWR));
        assert!(rw.read && rw.write);
    }

    #[test]
    fn append_is_never_passed_on() {
        let f = open_flags(raw(OFlags::WRONLY | OFlags::APPEND));
        assert!(!f.append);
    }

    #[test]
    fn create_is_exclusive_with_o_excl() {
        // FSKit's CREATE: O_EXCL | O_CREAT | O_RDWR (F-R6).
        assert!(exclusive(raw(OFlags::EXCL | OFlags::CREATE | OFlags::RDWR)));
        assert!(!exclusive(raw(OFlags::CREATE | OFlags::RDWR)));
    }

    #[test]
    fn rename_flags_map_excl_and_swap() {
        use rustix::fs::RenameFlags as R;
        assert_eq!(rename_flags(0), Ok(RenameFlags::default()));
        assert_eq!(
            rename_flags(R::NOREPLACE.bits()),
            Ok(RenameFlags {
                no_replace: true,
                exchange: false
            })
        );
        assert_eq!(
            rename_flags(R::EXCHANGE.bits()),
            Ok(RenameFlags {
                no_replace: false,
                exchange: true
            })
        );
        assert_eq!(
            rename_flags((R::NOREPLACE | R::EXCHANGE).bits()),
            Err(VfsError::InvalidArgument)
        );
        let unknown = !(R::NOREPLACE | R::EXCHANGE).bits() & 0x100;
        assert_eq!(rename_flags(unknown), Err(VfsError::InvalidArgument));
    }

    #[cfg(target_vendor = "apple")]
    #[test]
    fn rename_flags_use_the_darwin_values() {
        // <sys/stdio.h>: RENAME_SWAP 0x2, RENAME_EXCL 0x4 (F-R5 saw 0x4).
        assert!(rename_flags(0x4).is_ok_and(|f| f.no_replace));
        assert!(rename_flags(0x2).is_ok_and(|f| f.exchange));
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn xattr_size_zero_without_flags_is_a_removal() {
        assert_eq!(xattr_action(0, 0, 0), Ok(XattrAction::Remove));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn xattr_size_zero_without_flags_is_an_empty_value_on_linux() {
        assert_eq!(
            xattr_action(0, 0, 0),
            Ok(XattrAction::Set(XattrMode::Upsert))
        );
    }

    #[test]
    fn xattr_empty_value_with_create_or_replace_is_stored() {
        let create = XattrFlags::CREATE.bits() as i32;
        let replace = XattrFlags::REPLACE.bits() as i32;
        assert_eq!(
            xattr_action(0, create, 0),
            Ok(XattrAction::Set(XattrMode::CreateOnly))
        );
        assert_eq!(
            xattr_action(0, replace, 0),
            Ok(XattrAction::Set(XattrMode::ReplaceOnly))
        );
        assert_eq!(
            xattr_action(0, create | replace, 0),
            Err(VfsError::InvalidArgument)
        );
    }

    #[test]
    fn xattr_values_are_upserts_and_positions_unsupported() {
        assert_eq!(
            xattr_action(5, 0, 0),
            Ok(XattrAction::Set(XattrMode::Upsert))
        );
        assert_eq!(xattr_action(5, 0, 1), Err(VfsError::Unsupported));
        assert_eq!(xattr_action(0, 0, 7), Err(VfsError::Unsupported));
    }

    #[test]
    fn reply_buffers_follow_the_size_probe_protocol() {
        assert_eq!(fit(b"abc", 0), Some((3, false)), "size probe");
        assert_eq!(fit(b"abc", 2), None, "too small: ERANGE");
        assert_eq!(fit(b"abc", 3), Some((3, true)));
        assert_eq!(fit(b"", 0), Some((0, false)));
        assert_eq!(fit(b"", 4), Some((0, true)));
    }

    #[test]
    fn xattr_lists_are_nul_terminated_names() {
        assert_eq!(
            xattr_list(&[b"user.a".to_vec(), b"user.bc".to_vec()]),
            b"user.a\0user.bc\0"
        );
        assert!(xattr_list(&[]).is_empty());
    }

    #[test]
    fn xattr_lists_carry_names_outside_linux_namespaces() {
        assert_eq!(
            xattr_list(&[b"com.apple.FinderInfo".to_vec(), b"user.k".to_vec()]),
            b"com.apple.FinderInfo\0user.k\0"
        );
    }

    #[test]
    fn statfs_reports_the_io_size() {
        let s = StatFs {
            block_size: 4096,
            blocks: 10,
            blocks_free: 4,
            blocks_avail: 3,
            files: 100,
            files_free: 90,
            name_max: 255,
            read_only: false,
        };
        let c = statfs_out(&s);
        assert_eq!(
            (
                c.blocks,
                c.blocks_free,
                c.blocks_avail,
                c.files,
                c.files_free
            ),
            (10, 4, 3, 100, 90)
        );
        assert_eq!((c.block_size, c.io_size), (4096, 1 << 20));
    }

    fn opts(name: &str, read_only: bool) -> MountOptions {
        MountOptions {
            mountpoint: PathBuf::from("/tmp/m"),
            volume_name: name.into(),
            read_only,
            attr_timeout: Duration::from_secs(1),
            entry_timeout: Duration::from_secs(1),
        }
    }

    fn strings(v: Vec<CString>) -> Vec<String> {
        v.into_iter()
            .map(|c| c.to_string_lossy().into_owned())
            .collect()
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn mount_args_select_fskit_and_name_the_volume() {
        let args = mount_args(&opts("Photos", false)).map(strings);
        assert_eq!(
            args,
            Ok(vec![
                "chonkfs".to_owned(),
                "-o".into(),
                "backend=fskit".into(),
                "-o".into(),
                "volname=Photos".into()
            ])
        );
        let ro = mount_args(&opts("x", true)).map(strings);
        assert!(ro.is_ok_and(|a| a.ends_with(&["-o".to_owned(), "ro".to_owned()])));
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn volume_names_cannot_inject_options() {
        let args = mount_args(&opts("a,allow_other\\x\0", false)).map(strings);
        assert!(args.is_ok_and(|a| a[4] == "volname=a_allow_other_x_"));
    }

    /// Plan D2: nothing about the volume reaches setuid `fusermount3`.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_mount_args_are_constant_whatever_the_volume_name() {
        let names = [
            "Photos".to_owned(),
            "a,allow_other".to_owned(),
            "x\\,y".to_owned(),
            "-o".to_owned(),
            "fotos-\u{e9}t\u{e9}-\u{1f4f7}".to_owned(),
            "n".repeat(255),
        ];
        let base = [
            "chonkfs",
            "-o",
            "fsname=chonkfs,subtype=chonkfs,auto_unmount",
        ];
        for name in &names {
            assert_eq!(
                mount_args(&opts(name, false)).map(strings),
                Ok(base.map(String::from).to_vec()),
                "{name:?}"
            );
            let mut ro = base.map(String::from).to_vec();
            ro.extend(["-o".to_owned(), "ro".to_owned()]);
            assert_eq!(
                mount_args(&opts(name, true)).map(strings),
                Ok(ro),
                "{name:?}"
            );
        }
    }

    #[test]
    fn mountpoints_with_nul_are_rejected() {
        let mut o = opts("x", false);
        assert!(mountpoint_arg(&o).is_ok());
        o.mountpoint = PathBuf::from("/tmp/a\0b");
        assert!(matches!(mountpoint_arg(&o), Err(MountError::Mount { .. })));
    }
}
