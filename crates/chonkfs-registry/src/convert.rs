//! What `chonkfs encrypt` and `decrypt` tell of a conversion that didn't
//! convert the image, and what an app may conclude from it.
//!
//! One rule binds the CLI and every app: that the volume is as it was, and
//! that what was made to open a new one (a recovery code) opens nothing, is
//! said only on proof, never because nothing was heard to the contrary.
//!
//! - The CLI's proof is a look: the image's name was seen to lead to the open
//!   old file, and the new file was removed while it had one name (or never
//!   made). Then, and only then, machine mode writes [`UNCHANGED_LINE`].
//! - An app's proof is that line and an exit of the CLI by itself, with a
//!   code. A signal, no line, any other line, a line cut short, a CLI that
//!   can't be watched: not known. The app then has to look at the volume
//!   itself (`unlock-info`) and tell its user to keep the key file and the
//!   code.
//!
//! The words below are in the last line on standard error. They are for
//! showing: an app cuts that line at them. They prove nothing.

/// The line machine mode writes on standard output, after its look and its
/// clean-up, when the image's name leads to the volume as it was and nothing
/// is left of a new one. Without it nothing is known of the image.
///
/// Nothing but the same line follows it.
pub const UNCHANGED_LINE: &str = "unchanged";

/// The line machine mode writes once the key file it was to make is there. It
/// stays however the conversion ends, so an app names it to its user. Without
/// the line, and with an exit of the CLI by itself, none was left, or the last
/// line on standard error names it.
pub const KEY_FILE_LINE: &str = "key-file";

/// The line machine mode writes when it refuses to encrypt a volume because it
/// found it encrypted already: nothing was made.
pub const ALREADY_ENCRYPTED_LINE: &str = "already-encrypted";

/// Ends the name of the file the new volume is made as, beside the image.
pub const NEW_SUFFIX: &str = ".converting";

/// How much of the CLI's last line an app keeps for sure, in characters. What
/// its user must not lose (which file to keep, and what opens it) comes
/// within that.
pub const LINE_KEPT: usize = 512;

/// The image's name leads to the volume as it was.
pub const UNCHANGED: &str = " is unchanged";

/// Something else moved, replaced or changed the image while it was converted.
/// It was not converted; what its name leads to now was not made by the
/// conversion and is left alone.
pub const MOVED: &str = " was not converted, and what has its name now is left as it is";

/// It didn't go as planned, and the line says which file is which now: the
/// new volume may be under the image's name or under its own, and what was
/// made to open it (key file, recovery code) may be what opens the only whole
/// volume left.
pub const UNCLEAR: &str = " was not converted as planned";

/// Ends what is said of a key file that a failed conversion made and left.
pub const KEY_FILE_HINT: &str = "(--use-key-file takes it next time)";

/// Said of the recovery code once nothing is left of the new volume.
pub const CODE_VOID: &str = "the recovery code just shown opens nothing";

/// Said of the recovery code while the new volume, or a part of it, may
/// still be somewhere ([`NEW_STAYS`], [`NEW_ELSEWHERE`], [`NEW_UNSEEN`]).
pub const CODE_LEFT: &str = "the recovery code just shown opens only the unfinished new volume";

/// Starts what is said of an unfinished new volume that is still where it was
/// made; the name of that file follows, which ends in [`NEW_SUFFIX`].
///
/// A name is called unfinished only if it was just seen to lead to the file the
/// conversion made. Something else can move the volume as it was onto that very
/// name, and whoever reads this may delete what it names.
///
/// It, or one of the next two, comes right after what is said of the image, so
/// that it is within [`LINE_KEPT`] whatever else stays behind.
pub const NEW_STAYS: &str = "the unfinished new volume can't be removed and is still there as ";

/// Said when the new volume is not under the name it was made with any more, and
/// isn't known to be gone. What has that name now is something else.
pub const NEW_ELSEWHERE: &str =
    "something may be left of the unfinished new volume, under another name";

/// Said when it can't be seen what has the name the new volume was made with.
pub const NEW_UNSEEN: &str =
    "something may be left of the unfinished new volume, which can't be looked at";

/// Follows the name of a converted volume that is whole but doesn't have the
/// image's name. It may be the only whole one, so an app shows all of such a
/// line, as of one with [`UNCLEAR`].
pub const COMPLETE: &str = ": it is the converted volume, complete, and ";
