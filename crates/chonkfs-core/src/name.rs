//! Turning the bytes the kernel sends into validated names and directory keys.

use chonkfs_format::{NameError, name_key, validate_name};
use chonkfs_vfs::VfsError;

use crate::error::{Result, vfs};
use crate::volume::Shared;

/// A validated file name and the key it is stored under.
pub(crate) struct Name {
    /// The name as the caller wrote it; stored and returned unchanged.
    pub text: String,
    /// The directory key: equal for names the volume treats as the same.
    pub key: Vec<u8>,
}

fn reject(e: NameError) -> VfsError {
    match e {
        NameError::TooLong => VfsError::NameTooLong,
        NameError::NotUtf8 => VfsError::InvalidName,
        NameError::Empty | NameError::Slash | NameError::Nul | NameError::Reserved => {
            VfsError::InvalidArgument
        }
    }
}

impl Shared {
    /// Validates `bytes` as a name for a new or existing entry.
    pub fn parse_name(&self, bytes: &[u8]) -> Result<Name> {
        match validate_name(bytes) {
            Ok(text) => Ok(Name {
                key: name_key(text, self.case_sensitive),
                text: text.to_owned(),
            }),
            Err(e) => vfs(reject(e)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_name_error_maps_to_one_vfs_error() {
        let cases = [
            (NameError::Empty, VfsError::InvalidArgument),
            (NameError::Slash, VfsError::InvalidArgument),
            (NameError::Nul, VfsError::InvalidArgument),
            (NameError::Reserved, VfsError::InvalidArgument),
            (NameError::TooLong, VfsError::NameTooLong),
            (NameError::NotUtf8, VfsError::InvalidName),
        ];
        for (e, v) in cases {
            assert_eq!(reject(e), v);
        }
    }
}
