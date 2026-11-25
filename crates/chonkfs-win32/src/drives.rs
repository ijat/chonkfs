//! Which drive letters are in use, from the process's view of the DOS device
//! namespace (`GetLogicalDrives`).
//!
//! Why not a file-system call: a letter served by a daemon that died or hangs
//! can block any call that reaches the volume (`GetVolumeInformationW`,
//! `stat`), and CLAUDE.md T3 forbids unbounded waits on such a mount. The
//! bitmask comes from the object manager alone and never reaches a file
//! system, so it is safe to ask about any letter at any time.

use windows_sys::Win32::Storage::FileSystem::GetLogicalDrives;

/// Whether drive `letter` (`b'A'..=b'Z'`, either case) is in use in this
/// process's session.
///
/// Fails closed: anything that is not an ASCII letter, and a failed query,
/// count as "in use", so a caller looking for a free letter never picks one
/// it could not check.
#[must_use]
pub fn drive_letter_in_use(letter: u8) -> bool {
    let upper = letter.to_ascii_uppercase();
    if !upper.is_ascii_uppercase() {
        return true;
    }
    // SAFETY: takes no arguments and only returns a bitmask.
    let mask = unsafe { GetLogicalDrives() };
    if mask == 0 {
        // 0 is the failure value (every process has at least its system drive).
        return true;
    }
    mask & (1u32 << (upper - b'A')) != 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_system_drive_is_in_use_in_either_case() {
        let system = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
        let letter = system.as_bytes()[0];
        assert!(drive_letter_in_use(letter.to_ascii_uppercase()));
        assert!(drive_letter_in_use(letter.to_ascii_lowercase()));
    }

    #[test]
    fn anything_but_a_letter_counts_as_in_use() {
        for b in [b'0', b'9', b':', b'\\', b'@', b'[', b'`', b'{', 0, 0xFF] {
            assert!(drive_letter_in_use(b), "{b:#x}");
        }
    }

    #[test]
    fn the_answer_matches_the_mask_for_every_letter() {
        // SAFETY: as in `drive_letter_in_use`.
        let mask = unsafe { GetLogicalDrives() };
        assert_ne!(mask, 0);
        for (i, letter) in (b'A'..=b'Z').enumerate() {
            assert_eq!(drive_letter_in_use(letter), mask & (1 << i) != 0);
        }
    }
}
