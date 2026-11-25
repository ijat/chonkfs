//! Serves a chonkfs volume through Dokany 2 on Windows.
//!
//! [`mapping`] is the Windows-facing half that needs no Windows: paths, names, DOS attributes,
//! NTSTATUS values, the `ZwCreateFile` disposition table and the operations over
//! [`chonkfs_vfs::Filesystem`]. It compiles and is tested on every OS, and a different Windows
//! file-system layer could reuse it unchanged.

pub mod mapping;
