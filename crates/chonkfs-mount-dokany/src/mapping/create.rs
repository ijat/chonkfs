//! `ZwCreateFile`'s disposition table: one create call, whose answer depends on whether the
//! object exists and on what the caller asked for.
//!
//! WinFsp's driver decides most of this before the file system hears of it; Dokany leaves it to
//! the file system. The rules are NTFS's, as the r6 spike measured them against winfsp-tests and
//! as `memfs` does them.

use crate::mapping::attrs::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_SYSTEM, FILE_DIRECTORY_FILE,
    FILE_NON_DIRECTORY_FILE, FILE_WRITE_DATA, FileInfo,
};
use crate::mapping::handles::HandleId;
use crate::mapping::ops::Mapper;
use crate::mapping::status::{
    STATUS_ACCESS_DENIED, STATUS_INVALID_PARAMETER, STATUS_OBJECT_NAME_COLLISION,
    STATUS_OBJECT_NAME_NOT_FOUND, STATUS_SHARING_VIOLATION, St,
};

/// `CreateOptions`: delete the file when its last handle closes.
pub const FILE_DELETE_ON_CLOSE: u32 = 0x0000_1000;

/// `ZwCreateFile`'s `CreateDisposition` (the kernel's values, not Win32's `CREATE_NEW` and friends).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Disposition {
    /// Replace an existing file, else create.
    Supersede,
    /// Open an existing object, else fail.
    Open,
    /// Create, else fail.
    Create,
    /// Open an existing object, else create.
    OpenIf,
    /// Truncate an existing file, else fail.
    Overwrite,
    /// Truncate an existing file, else create.
    OverwriteIf,
}

impl Disposition {
    /// The kernel's number for a disposition; `None` for any other value.
    #[must_use]
    pub fn from_u32(v: u32) -> Option<Self> {
        Some(match v {
            0 => Self::Supersede,
            1 => Self::Open,
            2 => Self::Create,
            3 => Self::OpenIf,
            4 => Self::Overwrite,
            5 => Self::OverwriteIf,
            _ => return None,
        })
    }

    /// Whether an existing file is truncated.
    fn overwrites(self) -> bool {
        matches!(self, Self::Supersede | Self::Overwrite | Self::OverwriteIf)
    }

    /// Whether a missing object is created (the other two fail with "not found").
    fn creates(self) -> bool {
        !matches!(self, Self::Open | Self::Overwrite)
    }

    /// Whether Dokany reads `STATUS_OBJECT_NAME_COLLISION` from a create as "opened an existing
    /// object" rather than as a failure.
    fn collision_means_existed(self) -> bool {
        matches!(self, Self::OpenIf | Self::OverwriteIf | Self::Supersede)
    }
}

/// One create call.
#[derive(Debug, Clone, Copy)]
pub struct CreateRequest<'a> {
    /// The rooted UTF-16 path.
    pub path: &'a [u16],
    /// `DesiredAccess`.
    pub access: u32,
    /// `FileAttributes` the new or overwritten file gets.
    pub attrs: u32,
    /// `CreateDisposition`, the kernel's number.
    pub disposition: u32,
    /// `CreateOptions`.
    pub options: u32,
    /// The calling process.
    pub pid: u32,
}

/// What a successful create left open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Opened {
    /// The handle to keep as the layer's context.
    pub handle: HandleId,
    /// Whether it is a directory.
    pub is_dir: bool,
    /// Whether the object existed already (a layer reports it to the caller as it needs to).
    pub existed: bool,
    /// Its metadata.
    pub info: FileInfo,
}

/// The status a failed create is handed to the layer as.
///
/// Dokany reads `STATUS_OBJECT_NAME_COLLISION` from `OPEN_IF`, `OVERWRITE_IF` and `SUPERSEDE`
/// as "opened an existing object", so a failure of those with that code would pass for a
/// success; it becomes `STATUS_SHARING_VIOLATION`. Every other failure keeps its status.
#[must_use]
pub fn failure_status(disposition: u32, status: i32) -> i32 {
    match Disposition::from_u32(disposition) {
        Some(d) if status == STATUS_OBJECT_NAME_COLLISION && d.collision_means_existed() => {
            STATUS_SHARING_VIOLATION
        }
        _ => status,
    }
}

impl Mapper {
    /// Runs a create call: opens or creates `req.path` as its disposition says.
    ///
    /// A delete-on-close open of a read-only file, of a directory that is not empty, or of the
    /// root is refused, and what was opened for it is closed again. An overwrite of a directory,
    /// or of a hidden or system file whose bits the request does not repeat, is refused.
    ///
    /// # Errors
    /// `STATUS_INVALID_PARAMETER` for an unknown disposition or contradicting options,
    /// `STATUS_OBJECT_NAME_NOT_FOUND` / `STATUS_OBJECT_PATH_NOT_FOUND` for a missing object,
    /// `STATUS_OBJECT_NAME_COLLISION` for `Create` of an existing one, and the statuses of
    /// [`open`](Self::open) and [`create`](Self::create).
    pub fn zw_create(&self, req: &CreateRequest<'_>) -> St<Opened> {
        let disposition = Disposition::from_u32(req.disposition).ok_or(STATUS_INVALID_PARAMETER)?;
        if req.options & FILE_DIRECTORY_FILE != 0 && req.options & FILE_NON_DIRECTORY_FILE != 0 {
            return Err(STATUS_INVALID_PARAMETER);
        }
        let mut retried = false;
        loop {
            match self.stat(req.path) {
                Ok(bits) => return self.open_existing(req, disposition, bits),
                Err(STATUS_OBJECT_NAME_NOT_FOUND) if disposition.creates() => {
                    match self.create(req.path, req.options, req.attrs, req.pid) {
                        Ok((handle, info)) => {
                            let is_dir = info.attrs & FILE_ATTRIBUTE_DIRECTORY != 0;
                            let opened = Opened {
                                handle,
                                is_dir,
                                existed: false,
                                info,
                            };
                            return self.finish_open(req, opened);
                        }
                        // Made by someone else between the stat and the create: look again, once.
                        Err(STATUS_OBJECT_NAME_COLLISION) if !retried => retried = true,
                        Err(st) => return Err(st),
                    }
                }
                Err(st) => return Err(st),
            }
        }
    }

    /// `req.path` exists with the attribute bits `bits`.
    fn open_existing(
        &self,
        req: &CreateRequest<'_>,
        disposition: Disposition,
        bits: u32,
    ) -> St<Opened> {
        if disposition == Disposition::Create {
            return Err(STATUS_OBJECT_NAME_COLLISION);
        }
        let overwrites = disposition.overwrites();
        if overwrites {
            // An overwrite of a directory is refused, and of a hidden or system file unless the
            // request names those bits (WinFsp's driver does both before the file system hears of it).
            let hides = bits & FILE_ATTRIBUTE_HIDDEN != 0 && req.attrs & FILE_ATTRIBUTE_HIDDEN == 0;
            let systems =
                bits & FILE_ATTRIBUTE_SYSTEM != 0 && req.attrs & FILE_ATTRIBUTE_SYSTEM == 0;
            if bits & FILE_ATTRIBUTE_DIRECTORY != 0 || hides || systems {
                return Err(STATUS_ACCESS_DENIED);
            }
        }
        // An overwrite writes: a read-only file refuses it the way it refuses a write open.
        let granted = if overwrites {
            req.access | FILE_WRITE_DATA
        } else {
            req.access
        };
        let (handle, info) = self.open(req.path, req.options, granted, req.pid)?;
        if overwrites
            && let Err(st) = self.overwrite(
                handle,
                req.attrs,
                disposition == Disposition::Supersede,
                req.pid,
            )
        {
            self.close(handle);
            return Err(st);
        }
        let is_dir = info.attrs & FILE_ATTRIBUTE_DIRECTORY != 0;
        self.finish_open(
            req,
            Opened {
                handle,
                is_dir,
                existed: true,
                info,
            },
        )
    }

    /// The checks after a successful open or create. Delete-on-close is decided here because
    /// Dokany leaves it to the file system; the info is read again so an overwrite shows.
    fn finish_open(&self, req: &CreateRequest<'_>, opened: Opened) -> St<Opened> {
        if req.options & FILE_DELETE_ON_CLOSE != 0
            && let Err(st) = self.candelete(opened.handle)
        {
            self.close(opened.handle);
            return Err(st);
        }
        let info = self.getinfo(opened.handle).unwrap_or(opened.info);
        Ok(Opened { info, ..opened })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mapping::attrs::{FILE_ATTRIBUTE_ARCHIVE, FILE_ATTRIBUTE_READONLY};
    use crate::mapping::ops::testing::{balanced, make, mapper, w};
    use crate::mapping::status::{
        STATUS_CANNOT_DELETE, STATUS_DIRECTORY_NOT_EMPTY, STATUS_FILE_IS_A_DIRECTORY,
        STATUS_NOT_A_DIRECTORY, STATUS_OBJECT_PATH_NOT_FOUND,
    };

    const ALL: [Disposition; 6] = [
        Disposition::Supersede,
        Disposition::Open,
        Disposition::Create,
        Disposition::OpenIf,
        Disposition::Overwrite,
        Disposition::OverwriteIf,
    ];

    /// What a disposition does to a path of each kind: `Ok(existed)` or the status.
    type Outcome = Result<bool, i32>;

    fn request(path: &[u16], d: Disposition) -> CreateRequest<'_> {
        // `ALL` is in the kernel's numbering order (checked by `dispositions_have_the_kernels_numbers`).
        let disposition = ALL
            .iter()
            .position(|x| *x == d)
            .and_then(|i| u32::try_from(i).ok())
            .unwrap_or(0);
        CreateRequest {
            path,
            access: 0,
            attrs: 0,
            disposition,
            options: 0,
            pid: 7,
        }
    }

    fn run(m: &Mapper, path: &str, d: Disposition) -> Outcome {
        let p = w(path);
        let opened = m.zw_create(&request(&p, d))?;
        assert!(m.close(opened.handle));
        Ok(opened.existed)
    }

    #[test]
    fn dispositions_have_the_kernels_numbers() {
        for (i, d) in ALL.iter().enumerate() {
            assert_eq!(Disposition::from_u32(u32::try_from(i).unwrap()), Some(*d));
        }
        assert_eq!(Disposition::from_u32(6), None);
    }

    /// Every disposition on a missing file, an existing file and an existing directory.
    #[test]
    fn the_disposition_table_holds_for_missing_files_and_directories() {
        use Disposition::{Create, Open, OpenIf, Overwrite, OverwriteIf, Supersede};
        let missing = STATUS_OBJECT_NAME_NOT_FOUND;
        let denied = STATUS_ACCESS_DENIED;
        let collision = STATUS_OBJECT_NAME_COLLISION;
        let table: [(Disposition, Outcome, Outcome, Outcome); 6] = [
            // (disposition, on a missing path, on a file, on a directory)
            (Supersede, Ok(false), Ok(true), Err(denied)),
            (Open, Err(missing), Ok(true), Ok(true)),
            (Create, Ok(false), Err(collision), Err(collision)),
            (OpenIf, Ok(false), Ok(true), Ok(true)),
            (Overwrite, Err(missing), Ok(true), Err(denied)),
            (OverwriteIf, Ok(false), Ok(true), Err(denied)),
        ];
        for (d, on_missing, on_file, on_dir) in table {
            let m = mapper(false);
            make(&m, "\\file", false);
            make(&m, "\\dir", true);
            assert_eq!(run(&m, "\\new", d), on_missing, "{d:?} on a missing path");
            assert_eq!(run(&m, "\\FILE", d), on_file, "{d:?} on a file");
            assert_eq!(run(&m, "\\Dir", d), on_dir, "{d:?} on a directory");
            // A missing parent is the same for every disposition.
            assert_eq!(
                run(&m, "\\nope\\x", d),
                Err(STATUS_OBJECT_PATH_NOT_FOUND),
                "{d:?} below a missing directory"
            );
            balanced(&m);
        }
    }

    #[test]
    fn an_overwrite_truncates_and_a_create_that_makes_a_directory_says_so() {
        let m = mapper(true);
        let (id, _) = m.create(&w("\\f"), 0, 0, 1).unwrap();
        m.write(id, b"contents", 0, false, false).unwrap();
        assert!(m.close(id));
        for d in [
            Disposition::Overwrite,
            Disposition::OverwriteIf,
            Disposition::Supersede,
        ] {
            let (id, _) = m.open(&w("\\f"), 0, 0, 1).unwrap();
            m.write(id, b"contents", 0, false, false).unwrap();
            assert!(m.close(id));
            let p = w("\\f");
            let o = m.zw_create(&request(&p, d)).unwrap();
            assert_eq!(
                (o.existed, o.is_dir, o.info.size),
                (true, false, 0),
                "{d:?}"
            );
            assert!(m.close(o.handle));
        }
        let p = w("\\made");
        let o = m
            .zw_create(&CreateRequest {
                options: FILE_DIRECTORY_FILE,
                ..request(&p, Disposition::Create)
            })
            .unwrap();
        assert_eq!((o.existed, o.is_dir), (false, true));
        assert!(o.info.attrs & FILE_ATTRIBUTE_DIRECTORY != 0);
        assert!(m.close(o.handle));
        balanced(&m);
    }

    #[test]
    fn options_and_dispositions_that_make_no_sense_are_refused() {
        let m = mapper(true);
        make(&m, "\\f", false);
        make(&m, "\\d", true);
        let p = w("\\f");
        let both = CreateRequest {
            options: FILE_DIRECTORY_FILE | FILE_NON_DIRECTORY_FILE,
            ..request(&p, Disposition::Open)
        };
        assert_eq!(m.zw_create(&both).err(), Some(STATUS_INVALID_PARAMETER));
        for bad in [6, 7, 100, u32::MAX] {
            let r = CreateRequest {
                disposition: bad,
                ..request(&p, Disposition::Open)
            };
            assert_eq!(
                m.zw_create(&r).err(),
                Some(STATUS_INVALID_PARAMETER),
                "disposition {bad}"
            );
        }
        let dir_on_file = CreateRequest {
            options: FILE_DIRECTORY_FILE,
            ..request(&p, Disposition::Open)
        };
        assert_eq!(
            m.zw_create(&dir_on_file).err(),
            Some(STATUS_NOT_A_DIRECTORY)
        );
        let d = w("\\d");
        let file_on_dir = CreateRequest {
            options: FILE_NON_DIRECTORY_FILE,
            ..request(&d, Disposition::Open)
        };
        assert_eq!(
            m.zw_create(&file_on_dir).err(),
            Some(STATUS_FILE_IS_A_DIRECTORY)
        );
        assert_eq!(Disposition::from_u32(3), Some(Disposition::OpenIf));
        balanced(&m);
    }

    /// Hidden and system files are overwritten only by a request that names the same bits.
    #[test]
    fn overwriting_a_hidden_file_needs_the_hidden_bit() {
        let m = mapper(true);
        let (id, _) = m.create(&w("\\h"), 0, FILE_ATTRIBUTE_HIDDEN, 1).unwrap();
        assert!(m.close(id));
        let p = w("\\h");
        for d in [
            Disposition::Overwrite,
            Disposition::OverwriteIf,
            Disposition::Supersede,
        ] {
            assert_eq!(
                m.zw_create(&request(&p, d)).err(),
                Some(STATUS_ACCESS_DENIED),
                "{d:?}"
            );
            let named = CreateRequest {
                attrs: FILE_ATTRIBUTE_HIDDEN,
                ..request(&p, d)
            };
            let o = m.zw_create(&named).unwrap();
            assert_eq!(
                o.info.attrs & FILE_ATTRIBUTE_HIDDEN,
                FILE_ATTRIBUTE_HIDDEN,
                "{d:?}"
            );
            assert!(m.close(o.handle));
        }
        // Plain opens of a hidden file are fine.
        assert!(run(&m, "\\h", Disposition::Open).is_ok());
        balanced(&m);
    }

    #[test]
    fn a_read_only_file_refuses_write_access_overwrite_and_delete_on_close() {
        let m = mapper(true);
        let (id, _) = m.create(&w("\\ro"), 0, FILE_ATTRIBUTE_READONLY, 1).unwrap();
        assert!(m.close(id));
        let p = w("\\ro");
        let write = CreateRequest {
            access: FILE_WRITE_DATA,
            ..request(&p, Disposition::Open)
        };
        assert_eq!(m.zw_create(&write).err(), Some(STATUS_ACCESS_DENIED));
        for d in [
            Disposition::Overwrite,
            Disposition::OverwriteIf,
            Disposition::Supersede,
        ] {
            let r = CreateRequest {
                attrs: FILE_ATTRIBUTE_READONLY,
                ..request(&p, d)
            };
            assert_eq!(m.zw_create(&r).err(), Some(STATUS_ACCESS_DENIED), "{d:?}");
        }
        let del = CreateRequest {
            options: FILE_DELETE_ON_CLOSE,
            ..request(&p, Disposition::Open)
        };
        assert_eq!(m.zw_create(&del).err(), Some(STATUS_CANNOT_DELETE));
        // Reading it is fine, and the refusals left nothing open.
        let read = m.zw_create(&request(&p, Disposition::Open)).unwrap();
        assert_eq!(
            read.info.attrs,
            FILE_ATTRIBUTE_READONLY | FILE_ATTRIBUTE_ARCHIVE
        );
        assert!(m.close(read.handle));
        balanced(&m);
    }

    #[test]
    fn delete_on_close_wants_an_empty_directory_and_never_the_root() {
        let m = mapper(true);
        make(&m, "\\d", true);
        make(&m, "\\d\\f", false);
        let d = w("\\d");
        fn del(p: &[u16]) -> CreateRequest<'_> {
            CreateRequest {
                options: FILE_DELETE_ON_CLOSE,
                ..request(p, Disposition::Open)
            }
        }
        assert_eq!(
            m.zw_create(&del(&d)).err(),
            Some(STATUS_DIRECTORY_NOT_EMPTY)
        );
        let root = w("\\");
        assert_eq!(m.zw_create(&del(&root)).err(), Some(STATUS_ACCESS_DENIED));
        balanced(&m);
        // A file and then the emptied directory may be opened for deletion; the layer deletes at cleanup.
        let f = w("\\d\\f");
        let o = m.zw_create(&del(&f)).unwrap();
        m.cleanup_delete(o.handle, &f, 1);
        assert!(m.close(o.handle));
        let o = m.zw_create(&del(&d)).unwrap();
        m.cleanup_delete(o.handle, &d, 1);
        assert!(m.close(o.handle));
        assert_eq!(m.stat(&d), Err(STATUS_OBJECT_NAME_NOT_FOUND));
        balanced(&m);
    }

    /// Dokany reads a collision from three dispositions as "opened", so a failure must not carry it.
    #[test]
    fn a_failed_create_never_carries_the_opened_marker() {
        for (d, want) in [
            (0, STATUS_SHARING_VIOLATION),
            (3, STATUS_SHARING_VIOLATION),
            (5, STATUS_SHARING_VIOLATION),
        ] {
            assert_eq!(
                failure_status(d, STATUS_OBJECT_NAME_COLLISION),
                want,
                "disposition {d}"
            );
        }
        for d in [1, 2, 4, 9] {
            assert_eq!(
                failure_status(d, STATUS_OBJECT_NAME_COLLISION),
                STATUS_OBJECT_NAME_COLLISION,
                "disposition {d}"
            );
        }
        assert_eq!(
            failure_status(0, STATUS_ACCESS_DENIED),
            STATUS_ACCESS_DENIED
        );
    }
}
