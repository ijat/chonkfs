//! What a failed `chonkfs encrypt` or `decrypt` says of the image: each
//! follows the image's name in the last line on standard error.
//!
//! Shared because an app must not tell its user that the volume is as it was
//! when the CLI didn't say so.

/// The volume was found as it was.
pub const UNCHANGED: &str = " is unchanged";

/// Something else moved, replaced or changed the image while it was converted.
/// It was not converted, and the unfinished new volume is gone.
pub const MOVED: &str = " was not converted, and what has its name now is left as it is";

/// The last step went half way: the rest of the line says which file is which.
/// Nothing was removed, and what was made to open the new volume (key file,
/// recovery code) may be needed.
pub const UNCLEAR: &str = " was not converted as planned";
