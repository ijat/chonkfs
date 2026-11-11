//! The App's settings file (D21, D22): today only the default folder.
//!
//! Same rules as [`super::images`]: one `key=value` record, an unknown key
//! ignored, an unreadable file set aside, written whole through a temp file.
//! Start at login is not stored here: it is the LaunchAgent's presence
//! ([`crate::login`]).

use std::path::{Path, PathBuf};

use chonkfs_registry::kv;

use super::{FILE_MODE, WriteError, absolute_path, path_text, read_text, write_atomic};

const DEFAULT_FOLDER: &str = "default_folder";

/// The settings.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settings {
    /// Where images without a location of their own get their mount point:
    /// `<folder>/<image name>` (D21); `None` = `/Volumes`.
    pub default_folder: Option<PathBuf>,
}

impl Settings {
    /// Reads the text of a settings file. A text that doesn't decode, or a
    /// relative default folder, is an error and the caller starts with the
    /// defaults; unknown keys are ignored.
    ///
    /// # Errors
    /// Why the text was rejected.
    pub fn decode(text: &str) -> Result<Settings, String> {
        let fields = kv::decode(text).map_err(|e| e.to_string())?;
        Ok(Settings {
            default_folder: absolute_path(&fields, DEFAULT_FOLDER)?,
        })
    }

    /// The text of the file.
    ///
    /// # Errors
    /// When the folder can't be stored (not UTF-8, or a line break, D28).
    pub fn encode(&self) -> Result<String, chonkfs_registry::Error> {
        let mut pairs = Vec::new();
        if let Some(folder) = &self.default_folder {
            pairs.push((DEFAULT_FOLDER, path_text(folder)?));
        }
        kv::encode(&pairs)
    }

    /// Reads the file at `path`: missing, unreadable (set aside) or rejected
    /// gives the defaults, and a rejection is logged. `now` (unix seconds)
    /// names a set-aside file.
    ///
    /// Reads from disk: never on the main thread.
    #[must_use]
    pub fn load(path: &Path, now: u64) -> Settings {
        let Some(text) = read_text(path, now) else {
            return Settings::default();
        };
        Settings::decode(&text).unwrap_or_else(|why| {
            tracing::warn!(path = %path.display(), "settings ignored: {why}");
            Settings::default()
        })
    }

    /// Writes the whole file (atomic, mode 0600).
    ///
    /// # Errors
    /// [`WriteError`] when it can't be encoded or written.
    pub fn save(&self, path: &Path) -> Result<(), WriteError> {
        write_atomic(path, &self.encode()?, FILE_MODE)
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(256))]

        #[test]
        fn the_file_round_trips(folder in proptest::option::of("/[^\n\r]{0,40}")) {
            let settings = Settings { default_folder: folder.map(PathBuf::from) };
            let text = settings.encode().expect("encode");
            prop_assert_eq!(Settings::decode(&text), Ok(settings));
        }

        #[test]
        fn decoding_arbitrary_text_never_panics(text in "(?s).{0,300}") {
            let _ = Settings::decode(&text);
        }
    }

    #[test]
    fn no_folder_is_an_empty_file_that_reads_back_as_the_defaults() {
        let text = Settings::default().encode().expect("encode");
        assert_eq!(text, "");
        assert_eq!(Settings::decode(&text), Ok(Settings::default()));
    }

    #[test]
    fn a_relative_folder_a_repeated_key_and_junk_are_rejected() {
        assert!(Settings::decode("default_folder=rel\n").is_err());
        assert!(Settings::decode("default_folder=/a\ndefault_folder=/b\n").is_err());
        assert!(Settings::decode("junk").is_err());
    }

    #[test]
    fn unknown_keys_are_ignored() {
        let s = Settings::decode("future=1\ndefault_folder=/vols\n").expect("decode");
        assert_eq!(s.default_folder.as_deref(), Some(Path::new("/vols")));
    }

    #[test]
    fn a_folder_with_a_line_break_cant_be_stored() {
        let s = Settings {
            default_folder: Some("/a\nb".into()),
        };
        assert!(s.encode().is_err());
    }

    #[test]
    fn save_and_load_round_trip_and_a_bad_file_is_set_aside() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let file = tmp.path().join("settings");
        assert_eq!(Settings::load(&file, 1), Settings::default());
        let s = Settings {
            default_folder: Some("/vols".into()),
        };
        s.save(&file).expect("save");
        assert_eq!(Settings::load(&file, 1), s);
        std::fs::write(&file, [0xff]).expect("write");
        assert_eq!(Settings::load(&file, 8), Settings::default());
        assert!(tmp.path().join("settings.unreadable-8").exists());
    }

    #[test]
    fn a_malformed_file_gives_the_defaults() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let file = tmp.path().join("settings");
        std::fs::write(&file, "default_folder=rel\n").expect("write");
        assert_eq!(Settings::load(&file, 1), Settings::default());
    }
}
