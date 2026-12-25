//! The recent images and what the user chose for each (D22, D30).
//!
//! One record per image in the `images` file, in the registry's `key=value`
//! format. What the App stores is only what the user decided (a location,
//! Mount at start, where the key file is, whether to use the saved key) plus
//! bookkeeping (`last_used`, the last-known figures, that the volume was
//! encrypted); what is mounted right now always comes from the registry, never
//! from here. A recovery code or key bytes are never stored: there is no field
//! for them (D16, D17).

use std::path::{Path, PathBuf};

use chonkfs_registry::entry::Entry;
use chonkfs_registry::figures;
use chonkfs_registry::kv::{self, Fields};
use chonkfs_registry::status::key::{IMAGE_BYTES, LOGICAL_BYTES, TOTALS_AT};

use super::{FILE_MODE, WriteError, absolute_path, path_text, read_text, write_atomic};
use crate::mountpoint::default_target;

/// How many images without Mount at start or a location of their own are kept
/// (D22).
pub const MAX_RECENT: usize = 20;

const IMAGE: &str = "image";
const LOCATION: &str = "location";
const MOUNT_AT_START: &str = "mount_at_start";
const LAST_USED: &str = "last_used";
const ENCRYPTED: &str = "encrypted";
const KEY_FILE: &str = "key_file";
const USE_SAVED_KEY: &str = "use_saved_key";

/// The whole-volume figures of an image: bytes of regular files, bytes of the
/// image file, and when they were counted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Totals {
    /// Bytes of regular files in the volume.
    pub logical_bytes: u64,
    /// The image file's length in bytes.
    pub image_bytes: u64,
    /// When they were counted, seconds since the epoch; `None` when unknown.
    pub at: Option<u64>,
}

impl Totals {
    /// How many times smaller the image is than its contents; `None` for an
    /// empty image file.
    #[must_use]
    pub fn ratio(&self) -> Option<f64> {
        figures::ratio(self.logical_bytes, self.image_bytes)
    }

    /// Bytes the compression saves; 0 when the image is bigger than its
    /// contents.
    #[must_use]
    pub fn saved(&self) -> u64 {
        figures::saved(self.logical_bytes, self.image_bytes)
    }
}

/// What the App remembers about one image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageRecord {
    /// The image's absolute path.
    pub image: PathBuf,
    /// Where the user wants it mounted; `None` = the default (D21).
    pub location: Option<PathBuf>,
    /// Mount it when the App starts (D23).
    pub mount_at_start: bool,
    /// When it was last mounted or opened, seconds since the epoch.
    pub last_used: u64,
    /// The figures from the last time it was seen mounted (D30).
    pub totals: Option<Totals>,
    /// The volume was encrypted when the App last looked: one that turns up
    /// plain isn't mounted until the user confirms (D4).
    pub encrypted: bool,
    /// Where its key file is, only when the user asked the App to remember it
    /// (D17): the path, never the key.
    pub key_file: Option<PathBuf>,
    /// Mount it with the key saved on this computer, which asks first.
    pub use_saved_key: bool,
}

impl ImageRecord {
    /// A record for `image` with nothing chosen yet.
    #[must_use]
    pub fn new(image: PathBuf, last_used: u64) -> Self {
        Self {
            image,
            location: None,
            mount_at_start: false,
            last_used,
            totals: None,
            encrypted: false,
            key_file: None,
            use_saved_key: false,
        }
    }

    /// Whether the list rule keeps this record whatever its age: the user made
    /// a choice for it (D22), or the App must go on knowing it was encrypted
    /// (D4).
    #[must_use]
    pub fn is_pinned(&self) -> bool {
        self.mount_at_start || self.location.is_some() || self.encrypted
    }

    fn from_fields(fields: &Fields) -> Result<Self, String> {
        let image = absolute_path(fields, IMAGE)?.ok_or("it has no image")?;
        let location = absolute_path(fields, LOCATION)?;
        let key_file = absolute_path(fields, KEY_FILE)?;
        let totals = match (fields.u64(LOGICAL_BYTES), fields.u64(IMAGE_BYTES)) {
            (Some(logical_bytes), Some(image_bytes)) => Some(Totals {
                logical_bytes,
                image_bytes,
                at: fields.u64(TOTALS_AT),
            }),
            _ => None,
        };
        Ok(Self {
            image,
            location,
            mount_at_start: fields.get(MOUNT_AT_START) == Some("1"),
            last_used: fields.u64(LAST_USED).unwrap_or(0),
            totals,
            encrypted: fields.get(ENCRYPTED) == Some("1"),
            key_file,
            use_saved_key: fields.get(USE_SAVED_KEY) == Some("1"),
        })
    }

    /// Whether the App can store this record: every path in it is UTF-8 and
    /// free of line breaks (D28).
    #[must_use]
    pub fn can_be_remembered(&self) -> bool {
        self.pairs().is_ok()
    }

    /// The pairs of this record, in file order; owned, because numbers are
    /// formatted here.
    fn pairs(&self) -> Result<Vec<(&'static str, String)>, chonkfs_registry::Error> {
        let mut pairs = vec![(IMAGE, path_text(&self.image)?.to_owned())];
        if let Some(location) = &self.location {
            pairs.push((LOCATION, path_text(location)?.to_owned()));
        }
        pairs.push((
            MOUNT_AT_START,
            if self.mount_at_start { "1" } else { "0" }.to_owned(),
        ));
        pairs.push((LAST_USED, self.last_used.to_string()));
        // Written only when set, so a plain volume's record reads as before.
        if self.encrypted {
            pairs.push((ENCRYPTED, "1".to_owned()));
        }
        if let Some(key_file) = &self.key_file {
            pairs.push((KEY_FILE, path_text(key_file)?.to_owned()));
        }
        if self.use_saved_key {
            pairs.push((USE_SAVED_KEY, "1".to_owned()));
        }
        if let Some(totals) = &self.totals {
            pairs.push((LOGICAL_BYTES, totals.logical_bytes.to_string()));
            pairs.push((IMAGE_BYTES, totals.image_bytes.to_string()));
            if let Some(at) = totals.at {
                pairs.push((TOTALS_AT, at.to_string()));
            }
        }
        Ok(pairs)
    }
}

/// The records of the `images` file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Images {
    records: Vec<ImageRecord>,
}

/// What reading the file's text gave: the images and one line per record that
/// was skipped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decoded {
    /// The records that decoded.
    pub images: Images,
    /// Why each skipped record was skipped, with its 1-based number.
    pub skipped: Vec<String>,
}

impl Images {
    /// No images.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The records, in file order.
    pub fn iter(&self) -> impl Iterator<Item = &ImageRecord> {
        self.records.iter()
    }

    /// How many records there are.
    #[must_use]
    pub fn len(&self) -> usize {
        self.records.len()
    }

    /// Whether there are none.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    /// The record of `image`, if any.
    #[must_use]
    pub fn get(&self, image: &Path) -> Option<&ImageRecord> {
        self.records.iter().find(|r| r.image == image)
    }

    /// The record of `image`, to change its choices or figures. Its `image`
    /// is not to be changed: use [`Images::put`] for a new record.
    pub fn get_mut(&mut self, image: &Path) -> Option<&mut ImageRecord> {
        self.records.iter_mut().find(|r| r.image == image)
    }

    /// Adds `record`, replacing the one for the same image.
    ///
    /// # Errors
    /// When a path in it can't be stored (not UTF-8, or a line break, D28):
    /// the App won't remember that image.
    pub fn put(&mut self, record: ImageRecord) -> Result<(), chonkfs_registry::Error> {
        record.pairs()?;
        match self.get_mut(&record.image) {
            Some(existing) => *existing = record,
            None => self.records.push(record),
        }
        Ok(())
    }

    /// Forgets `image`; whether it was there.
    pub fn forget(&mut self, image: &Path) -> bool {
        let before = self.records.len();
        self.records.retain(|r| r.image != image);
        self.records.len() != before
    }

    /// Reads the text of an `images` file. A record that doesn't decode, lacks
    /// `image`, holds a relative path or repeats a key is skipped; two records
    /// for one image leave the one with the newer `last_used` (the later one
    /// when equal). Unknown keys are ignored.
    #[must_use]
    pub fn decode(text: &str) -> Decoded {
        let mut images = Images::new();
        let mut skipped = Vec::new();
        for (i, record) in kv::decode_records(text).into_iter().enumerate() {
            let parsed = record
                .map_err(|e| e.to_string())
                .and_then(|fields| ImageRecord::from_fields(&fields));
            match parsed {
                Ok(record) => match images.get_mut(&record.image) {
                    Some(existing) if existing.last_used > record.last_used => {}
                    Some(existing) => *existing = record,
                    None => images.records.push(record),
                },
                Err(why) => skipped.push(format!("record {}: {why}", i + 1)),
            }
        }
        Decoded { images, skipped }
    }

    /// The text of the file, without applying the list rule.
    ///
    /// # Errors
    /// When a path can't be stored (only possible for a record built by hand
    /// with a bad path; [`Images::put`] refuses those).
    pub fn encode(&self) -> Result<String, chonkfs_registry::Error> {
        let owned = self
            .records
            .iter()
            .map(ImageRecord::pairs)
            .collect::<Result<Vec<_>, _>>()?;
        let records: Vec<Vec<(&str, &str)>> = owned
            .iter()
            .map(|pairs| pairs.iter().map(|(k, v)| (*k, v.as_str())).collect())
            .collect();
        kv::encode_records(records)
    }

    /// Reads the file at `path`. Missing → empty; unreadable → set aside and
    /// empty (see [`super`]); skipped records are logged. `now` (unix seconds)
    /// names a set-aside file.
    ///
    /// Reads from disk: never on the main thread.
    #[must_use]
    pub fn load(path: &Path, now: u64) -> Images {
        let Some(text) = read_text(path, now) else {
            return Images::new();
        };
        let decoded = Images::decode(&text);
        for why in &decoded.skipped {
            tracing::warn!(path = %path.display(), "image record skipped: {why}");
        }
        decoded.images
    }

    /// Applies the list rule, then writes the whole file (atomic, mode 0600).
    ///
    /// # Errors
    /// [`WriteError`] when it can't be encoded or written.
    pub fn save(&mut self, path: &Path) -> Result<(), WriteError> {
        self.apply_list_rule();
        write_atomic(path, &self.encode()?, FILE_MODE)
    }

    /// The list rule (D22): keep every record with Mount at start on or a
    /// location of its own, and of the rest the [`MAX_RECENT`] newest by
    /// `last_used` (file order breaks ties).
    pub fn apply_list_rule(&mut self) {
        let mut rest: Vec<usize> = (0..self.records.len())
            .filter(|&i| !self.records[i].is_pinned())
            .collect();
        rest.sort_by_key(|&i| std::cmp::Reverse(self.records[i].last_used));
        let drop: Vec<usize> = rest.into_iter().skip(MAX_RECENT).collect();
        let mut index = 0;
        self.records.retain(|_| {
            let keep = !drop.contains(&index);
            index += 1;
            keep
        });
    }

    /// Adds a record for every live registry entry whose image has none: its
    /// location is the entry's mount point unless that is where the image
    /// mounts by default (then none), Mount at start is off, `last_used` is
    /// `now`. Entries whose image is under `trial_root` (the setup check's
    /// trial mounts) and images the App can't store are ignored. Returns
    /// whether anything was added.
    pub fn merge_registry(
        &mut self,
        live: &[Entry],
        default_folder: Option<&Path>,
        trial_root: Option<&Path>,
        now: u64,
    ) -> bool {
        let mut added = false;
        for entry in live {
            if trial_root.is_some_and(|root| entry.image.starts_with(root))
                || self.get(&entry.image).is_some()
            {
                continue;
            }
            let own = default_target(&entry.image, default_folder).as_deref()
                != Some(entry.mountpoint.as_path());
            let mut record = ImageRecord::new(entry.image.clone(), now);
            record.location = own.then(|| entry.mountpoint.clone());
            match self.put(record) {
                Ok(()) => added = true,
                Err(e) => tracing::warn!(error = %e, "a mounted image isn't remembered"),
            }
        }
        added
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::{SystemTime, UNIX_EPOCH};

    use proptest::prelude::*;

    use super::*;

    fn rec(image: &str, last_used: u64) -> ImageRecord {
        ImageRecord::new(PathBuf::from(image), last_used)
    }

    fn images_of(records: Vec<ImageRecord>) -> Images {
        let mut images = Images::new();
        for r in records {
            images.put(r).expect("put");
        }
        images
    }

    fn unix_now() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_secs()
    }

    fn entry(image: &str, mountpoint: &str) -> Entry {
        Entry {
            id: "id".into(),
            pid: 1,
            image: image.into(),
            mountpoint: mountpoint.into(),
            uuid: "u".into(),
            read_only: false,
            rollback: 0,
        }
    }

    // Absolute paths over a wide alphabet, but never a line break (D28).
    fn path_strategy() -> impl Strategy<Value = PathBuf> {
        "/[^\n\r]{0,24}".prop_map(PathBuf::from)
    }

    fn record_strategy() -> impl Strategy<Value = ImageRecord> {
        (
            path_strategy(),
            proptest::option::of(path_strategy()),
            any::<bool>(),
            any::<u64>(),
            proptest::option::of((
                any::<u64>(),
                any::<u64>(),
                proptest::option::of(any::<u64>()),
            )),
            (
                any::<bool>(),
                proptest::option::of(path_strategy()),
                any::<bool>(),
            ),
        )
            .prop_map(
                |(image, location, mount_at_start, last_used, totals, unlock)| ImageRecord {
                    image,
                    location,
                    mount_at_start,
                    last_used,
                    totals: totals.map(|(logical_bytes, image_bytes, at)| Totals {
                        logical_bytes,
                        image_bytes,
                        at,
                    }),
                    encrypted: unlock.0,
                    key_file: unlock.1,
                    use_saved_key: unlock.2,
                },
            )
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(256))]

        #[test]
        fn the_file_round_trips(records in proptest::collection::vec(record_strategy(), 0..8)) {
            // One record per image, as `put` keeps them.
            let by_image: BTreeMap<_, _> =
                records.into_iter().map(|r| (r.image.clone(), r)).collect();
            let images = images_of(by_image.into_values().collect());
            let text = images.encode().expect("encode");
            let decoded = Images::decode(&text);
            prop_assert!(decoded.skipped.is_empty(), "{:?}", decoded.skipped);
            prop_assert_eq!(decoded.images, images);
        }

        #[test]
        fn decoding_arbitrary_bytes_never_panics(bytes in proptest::collection::vec(any::<u8>(), 0..400)) {
            let text = String::from_utf8_lossy(&bytes);
            let _ = Images::decode(&text);
        }

        #[test]
        fn decoding_arbitrary_text_never_panics(text in "(?s).{0,300}") {
            let _ = Images::decode(&text);
        }

        #[test]
        fn the_list_rule_keeps_exactly_its_set(
            ages in proptest::collection::vec((any::<u64>(), any::<bool>(), any::<bool>()), 0..60)
        ) {
            let records: Vec<ImageRecord> = ages
                .iter()
                .enumerate()
                .map(|(i, &(last_used, start, has_location))| {
                    let mut r = rec(&format!("/img/{i}.chonk"), last_used);
                    r.mount_at_start = start;
                    r.location = has_location.then(|| PathBuf::from(format!("/mnt/{i}")));
                    r
                })
                .collect();
            let mut images = images_of(records.clone());
            images.apply_list_rule();
            let kept: Vec<_> = images.iter().map(|r| r.image.clone()).collect();
            // Every pinned record stays.
            for r in records.iter().filter(|r| r.is_pinned()) {
                prop_assert!(kept.contains(&r.image));
            }
            // Of the rest exactly the 20 newest stay (ties: the earlier in the file).
            let mut rest: Vec<&ImageRecord> = records.iter().filter(|r| !r.is_pinned()).collect();
            rest.sort_by_key(|r| std::cmp::Reverse(r.last_used));
            let want: Vec<_> = rest.iter().take(MAX_RECENT).map(|r| r.image.clone()).collect();
            let got_rest: Vec<_> = images
                .iter()
                .filter(|r| !r.is_pinned())
                .map(|r| r.image.clone())
                .collect();
            prop_assert_eq!(got_rest.len(), want.len());
            for image in &want {
                prop_assert!(got_rest.contains(image));
            }
            // Nothing is added or reordered.
            prop_assert_eq!(kept.len(), records.iter().filter(|r| r.is_pinned()).count() + want.len());
        }
    }

    #[test]
    fn a_record_with_a_repeated_key_is_skipped_and_its_neighbours_kept() {
        let text = "image=/a.chonk\nlast_used=1\n\nimage=/b.chonk\nimage=/c.chonk\n\nimage=/d.chonk\nmount_at_start=1\n";
        let decoded = Images::decode(text);
        let kept: Vec<_> = decoded.images.iter().map(|r| r.image.clone()).collect();
        assert_eq!(kept, [PathBuf::from("/a.chonk"), PathBuf::from("/d.chonk")]);
        assert_eq!(decoded.skipped.len(), 1);
        assert!(
            decoded.skipped[0].starts_with("record 2"),
            "{:?}",
            decoded.skipped
        );
    }

    #[test]
    fn a_relative_path_record_is_skipped() {
        let text = "image=rel.chonk\n\nimage=/ok.chonk\nlocation=rel/dir\n\nimage=/fine.chonk\n";
        let decoded = Images::decode(text);
        let kept: Vec<_> = decoded.images.iter().map(|r| r.image.clone()).collect();
        assert_eq!(kept, [PathBuf::from("/fine.chonk")]);
        assert_eq!(decoded.skipped.len(), 2);
    }

    #[test]
    fn a_record_from_before_encryption_loads_and_saves_unchanged() {
        let text = "image=/a.chonk\nmount_at_start=0\nlast_used=5\n";
        let decoded = Images::decode(text);
        let r = decoded.images.get(Path::new("/a.chonk")).expect("record");
        assert!(!r.encrypted && r.key_file.is_none() && !r.use_saved_key);
        assert_eq!(decoded.images.encode().expect("encode"), text);
    }

    #[test]
    fn what_is_stored_about_keys_is_two_flags_and_a_path() {
        let mut r = rec("/a.chonk", 5);
        r.encrypted = true;
        r.key_file = Some(PathBuf::from("/keys/a.key"));
        r.use_saved_key = true;
        let text = images_of(vec![r]).encode().expect("encode");
        assert_eq!(
            text,
            "image=/a.chonk\nmount_at_start=0\nlast_used=5\nencrypted=1\nkey_file=/keys/a.key\nuse_saved_key=1\n"
        );
    }

    #[test]
    fn a_record_without_an_image_is_skipped() {
        let decoded = Images::decode("last_used=5\n\nimage=/a.chonk\n");
        assert_eq!(decoded.images.len(), 1);
        assert_eq!(decoded.skipped.len(), 1);
    }

    #[test]
    fn unknown_keys_are_ignored_and_numbers_that_dont_parse_are_absent() {
        let text =
            "image=/a.chonk\nfuture=whatever\nlast_used=soon\nlogical_bytes=5\nimage_bytes=x\n";
        let decoded = Images::decode(text);
        assert!(decoded.skipped.is_empty());
        let r = decoded.images.get(Path::new("/a.chonk")).expect("record");
        assert_eq!(r.last_used, 0);
        assert_eq!(r.totals, None, "one figure alone isn't a ratio");
        assert!(!r.mount_at_start);
    }

    #[test]
    fn mount_at_start_is_on_only_for_a_one() {
        for (v, want) in [("1", true), ("0", false), ("true", false), ("", false)] {
            let d = Images::decode(&format!("image=/a.chonk\nmount_at_start={v}\n"));
            assert_eq!(
                d.images.iter().next().expect("record").mount_at_start,
                want,
                "{v:?}"
            );
        }
    }

    #[test]
    fn two_records_for_one_image_leave_the_newer() {
        let text = "image=/a.chonk\nlast_used=5\nlocation=/old\n\nimage=/a.chonk\nlast_used=9\nlocation=/new\n\nimage=/a.chonk\nlast_used=2\n";
        let d = Images::decode(text);
        assert_eq!(d.images.len(), 1);
        let r = d.images.get(Path::new("/a.chonk")).expect("record");
        assert_eq!((r.last_used, r.location.clone()), (9, Some("/new".into())));
        // Equal: the later one.
        let d = Images::decode(
            "image=/a.chonk\nlast_used=1\nlocation=/x\n\nimage=/a.chonk\nlast_used=1\nlocation=/y\n",
        );
        assert_eq!(
            d.images
                .get(Path::new("/a.chonk"))
                .and_then(|r| r.location.clone()),
            Some("/y".into())
        );
    }

    #[test]
    fn put_refuses_a_path_with_a_line_break() {
        let mut images = Images::new();
        assert!(images.put(rec("/a\nb.chonk", 1)).is_err());
        let mut r = rec("/ok.chonk", 1);
        r.location = Some("/x\ry".into());
        assert!(images.put(r).is_err());
        assert!(images.is_empty());
    }

    // only-on: macos, linux: a Unix path is bytes; the Windows twin below uses an unpaired surrogate
    #[cfg(unix)]
    #[test]
    fn put_refuses_a_path_that_isnt_utf8() {
        use std::os::unix::ffi::OsStringExt;
        let mut images = Images::new();
        let bad = PathBuf::from(std::ffi::OsString::from_vec(b"/a\xffb".to_vec()));
        assert!(images.put(ImageRecord::new(bad, 1)).is_err());
        assert!(images.is_empty());
    }

    // only-on: windows: a Windows path is UTF-16, so the bad path holds an unpaired surrogate
    #[cfg(windows)]
    #[test]
    fn put_refuses_a_path_that_isnt_utf8() {
        use std::os::windows::ffi::OsStringExt;
        let wide: Vec<u16> = "C:\\a".encode_utf16().chain([0xD800]).collect();
        let bad = PathBuf::from(std::ffi::OsString::from_wide(&wide));
        let mut images = Images::new();
        assert!(images.put(ImageRecord::new(bad, 1)).is_err());
        assert!(images.is_empty());
    }

    #[test]
    fn put_replaces_and_forget_removes() {
        let mut images = Images::new();
        images.put(rec("/a.chonk", 1)).expect("put");
        let mut r = rec("/a.chonk", 2);
        r.mount_at_start = true;
        images.put(r).expect("put");
        assert_eq!(images.len(), 1);
        assert!(
            images
                .get(Path::new("/a.chonk"))
                .expect("record")
                .mount_at_start
        );
        assert!(images.forget(Path::new("/a.chonk")));
        assert!(!images.forget(Path::new("/a.chonk")));
    }

    // only-on: macos, linux: file modes are Unix permission bits; Windows has none (plan A5)
    #[cfg(unix)]
    #[test]
    fn a_saved_file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().expect("tempdir");
        let file = tmp.path().join("images");
        let mut images = Images::new();
        images.put(rec("/a.chonk", 1)).expect("put");
        images.save(&file).expect("save");
        let mode = std::fs::metadata(&file).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn a_save_applies_the_list_rule_and_reads_back() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let file = tmp.path().join("images");
        let mut images = Images::new();
        for i in 0..25u64 {
            images.put(rec(&format!("/r/{i}.chonk"), i)).expect("put");
        }
        let mut pinned = rec("/p.chonk", 0);
        pinned.mount_at_start = true;
        images.put(pinned).expect("put");
        images.save(&file).expect("save");
        assert_eq!(
            images.len(),
            21,
            "20 newest of the rest plus the pinned one"
        );
        assert_eq!(Images::load(&file, 1), images);
        assert!(
            images.get(Path::new("/r/4.chonk")).is_none(),
            "the 5 oldest went"
        );
        assert!(images.get(Path::new("/r/5.chonk")).is_some());
    }

    #[test]
    fn a_file_over_a_mebibyte_is_renamed_aside_and_the_app_starts_empty() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let file = tmp.path().join("images");
        let mut text = String::from("image=/a.chonk\n");
        text.push_str(&"x".repeat(super::super::MAX_BYTES));
        std::fs::write(&file, &text).expect("write");
        assert!(Images::load(&file, 42).is_empty());
        assert!(!file.exists());
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("images.unreadable-42")).expect("aside"),
            text
        );
    }

    #[test]
    fn a_file_that_isnt_utf8_is_set_aside_too() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let file = tmp.path().join("images");
        std::fs::write(&file, b"image=/a\xff\n").expect("write");
        assert!(Images::load(&file, 3).is_empty());
        assert!(tmp.path().join("images.unreadable-3").exists());
    }

    #[test]
    fn merge_adds_a_record_with_the_mount_point() {
        let now = unix_now();
        let mut images = Images::new();
        let live = [entry("/i/Own.chonk", "/somewhere/else")];
        assert!(images.merge_registry(&live, None, None, now));
        let own = images.get(Path::new("/i/Own.chonk")).expect("own");
        assert_eq!(own.location.as_deref(), Some(Path::new("/somewhere/else")));
        assert!(!own.mount_at_start);
        assert_eq!(own.last_used, now);
        // Nothing new the second time.
        assert!(!images.merge_registry(&live, None, None, now + 5));
        assert_eq!(
            images
                .get(Path::new("/i/Own.chonk"))
                .expect("own")
                .last_used,
            now
        );
    }

    // only-on: macos: the CLI's default mount point is /Volumes/<name> only on macOS
    #[cfg(target_vendor = "apple")]
    #[test]
    fn merge_records_no_location_when_the_mount_is_the_default() {
        let now = unix_now();
        let mut images = Images::new();
        let live = [entry("/i/Std.chonk", "/Volumes/Std")];
        assert!(images.merge_registry(&live, None, None, now));
        let std = images.get(Path::new("/i/Std.chonk")).expect("std");
        assert_eq!(std.location, None, "that is where it mounts anyway");
        assert_eq!(std.last_used, now);
        // Nothing new the second time.
        assert!(!images.merge_registry(&live, None, None, now + 5));
        assert_eq!(
            images
                .get(Path::new("/i/Std.chonk"))
                .expect("std")
                .last_used,
            now
        );
    }

    #[test]
    fn merge_compares_with_the_default_folder_when_there_is_one() {
        let mut images = Images::new();
        let folder = Path::new("/vols");
        let live = [
            entry("/i/A.chonk", "/vols/A"),
            entry("/i/B.chonk", "/Volumes/B"),
        ];
        images.merge_registry(&live, Some(folder), None, 1);
        assert_eq!(
            images.get(Path::new("/i/A.chonk")).expect("a").location,
            None
        );
        assert_eq!(
            images
                .get(Path::new("/i/B.chonk"))
                .expect("b")
                .location
                .as_deref(),
            Some(Path::new("/Volumes/B")),
            "with a folder set, /Volumes/B is no longer the default"
        );
    }

    #[test]
    fn merge_leaves_an_existing_record_alone_and_ignores_trial_images() {
        let mut images = Images::new();
        let mut known = rec("/i/A.chonk", 3);
        known.location = Some("/mine".into());
        images.put(known.clone()).expect("put");
        let live = [
            entry("/i/A.chonk", "/other"),
            entry(
                "/trial/chonkfs-trial-1/trial.chonk",
                "/trial/chonkfs-trial-1/mnt",
            ),
        ];
        assert!(!images.merge_registry(&live, None, Some(Path::new("/trial")), 9));
        assert_eq!(images.len(), 1);
        assert_eq!(images.get(Path::new("/i/A.chonk")), Some(&known));
    }
}
