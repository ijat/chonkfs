//! The 4 KiB image header (FORMAT.md → Header).
//!
//! An image holds three copies: slots A and B at the start, written
//! alternately by commits, and a tail copy after the last extent as a last
//! resort if the start of the file is overwritten. Opening takes the valid
//! copy with the highest sequence number.
//!
//! Layout: a fixed prefix (magic, features, identity, root ring), then a
//! tagged record area for everything that may grow, then a BLAKE3 checksum
//! over all preceding bytes. An encrypted image adds three kinds of record:
//! the encryption's parameters, one key slot per way of opening it, and a
//! keyed check over the copy. This crate has no keys: it lays the check out
//! ([`Header::encode_checked`], [`HeaderCheck::of`]) and the store computes it.

use std::collections::BTreeSet;

use crate::error::{FormatError, Result};
use crate::extent::{Checksum, MirrorRef};
use crate::features::FeatureSet;
use crate::wire::{Reader, Writer};

/// Size of one header copy on disk.
pub const HEADER_SIZE: usize = 4096;

/// First bytes of every header. The high-bit byte and CR LF catch text-mode
/// transfers that mangle line endings or strip the eighth bit (as PNG does).
pub const MAGIC: [u8; 8] = *b"\x89CHONK\r\n";

/// Number of roots kept for rollback: the current one plus seven older.
pub const ROOT_RING_LEN: usize = 8;

const CHECKSUM_OFFSET: usize = HEADER_SIZE - 32;
const PREFIX_LEN: usize = 64;
const ROOTS_LEN: usize = ROOT_RING_LEN * RootSet::ENCODED_LEN;
const RECORDS_OFFSET: usize = PREFIX_LEN + ROOTS_LEN;
const RECORDS_CAPACITY: usize = CHECKSUM_OFFSET - RECORDS_OFFSET;

/// Bytes of the random id of one encryption (record 4).
pub const CRYPT_ID_LEN: usize = 32;
/// Bytes of the keyed check (record 6).
pub const HEADER_CHECK_LEN: usize = 32;
/// The one encryption scheme (record 4).
const ENCRYPTION_SCHEME: u16 = 1;
/// Bytes every key slot has, whatever its kind: id 8, kind 2, reserved 2.
const MIN_SLOT_LEN: usize = 12;
const SLOT_ID_LEN: usize = 8;

/// Which copy a header is. Recorded so a copy found in the wrong place is
/// recognisable (e.g. a tail copy at offset 0 after a botched restore).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeaderSlot {
    /// Slot A at offset 0; written by even sequence numbers.
    A,
    /// Slot B at offset 4096; written by odd sequence numbers.
    B,
    /// Copy after the last extent.
    Tail,
}

impl HeaderSlot {
    /// The start slot a commit with `sequence` writes to.
    pub fn for_sequence(sequence: u64) -> Self {
        if sequence.is_multiple_of(2) {
            Self::A
        } else {
            Self::B
        }
    }

    fn to_u8(self) -> u8 {
        match self {
            Self::A => 0,
            Self::B => 1,
            Self::Tail => 2,
        }
    }

    fn from_u8(v: u8, r: &Reader<'_>) -> Result<Self> {
        match v {
            0 => Ok(Self::A),
            1 => Ok(Self::B),
            2 => Ok(Self::Tail),
            other => Err(r.invalid(format!("unknown header slot {other}"))),
        }
    }
}

/// Whether the image was closed cleanly after its last commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VolumeState {
    /// Closed by an orderly close/eject.
    Clean,
    /// Opened for writing and not (yet) closed: either in use right now, or
    /// the writer crashed. Either way the last commit is consistent; this
    /// only tells `check` and the next mount what happened.
    Open,
}

/// One committed version of the image: everything needed to read it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RootSet {
    /// Sequence number of the commit that wrote this root.
    pub seq: u64,
    /// End of the extent area; the tail header sits here.
    pub data_end: u64,
    /// Allocator state (free and pending-free ranges).
    pub alloc: MirrorRef,
    /// Root of the metadata store; `None` until the metadata layer commits.
    pub meta: Option<MirrorRef>,
}

impl RootSet {
    /// Encoded size in bytes.
    pub const ENCODED_LEN: usize = 8 + 8 + 2 * MirrorRef::ENCODED_LEN;

    fn encode(&self, w: &mut Writer) {
        w.u64(self.seq);
        w.u64(self.data_end);
        MirrorRef::encode_opt(Some(&self.alloc), w);
        MirrorRef::encode_opt(self.meta.as_ref(), w);
    }

    /// Returns `None` for an empty ring slot (sequence 0).
    fn decode(r: &mut Reader<'_>) -> Result<Option<Self>> {
        let seq = r.u64()?;
        let data_end = r.u64()?;
        let alloc = MirrorRef::decode_opt(r)?;
        let meta = MirrorRef::decode_opt(r)?;
        if seq == 0 {
            return Ok(None);
        }
        let alloc = alloc.ok_or_else(|| r.invalid(format!("root {seq} has no allocator state")))?;
        Ok(Some(Self {
            seq,
            data_end,
            alloc,
            meta,
        }))
    }
}

/// Compression level preset chosen at create time (DECISIONS.md → Compression).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Level {
    /// Store only; no type detection or recompression.
    None,
    /// Default trade-off.
    #[default]
    Balanced,
    /// Strongest codecs regardless of CPU cost.
    Max,
}

impl Level {
    fn to_u8(self) -> u8 {
        match self {
            Self::None => 0,
            Self::Balanced => 1,
            Self::Max => 2,
        }
    }

    fn from_u8(v: u8, r: &Reader<'_>) -> Result<Self> {
        match v {
            0 => Ok(Self::None),
            1 => Ok(Self::Balanced),
            2 => Ok(Self::Max),
            other => Err(r.invalid(format!("unknown level {other}"))),
        }
    }
}

/// Volume settings fixed at create time or changed with `chonkfs set`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    /// Compression preset.
    pub level: Level,
    /// Whether names compare case-sensitively. Fixed at create time.
    pub case_sensitive: bool,
    /// Reed-Solomon recovery data per pack, in percent (0 disables).
    pub recovery_percent: u8,
    /// Size cap in bytes; `None` grows without limit.
    pub max_size: Option<u64>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            level: Level::Balanced,
            case_sensitive: false,
            recovery_percent: 5,
            max_size: None,
        }
    }
}

/// A header record this build doesn't know. Kept verbatim and written back,
/// so an older writer doesn't strip what a newer one recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownRecord {
    /// Record tag.
    pub tag: u16,
    /// Raw payload.
    pub payload: Vec<u8>,
}

/// Tags of header records. Assigned once, never reused (FORMAT.md).
mod tag {
    pub const END: u16 = 0;
    pub const SETTINGS: u16 = 1;
    pub const CREATOR_VERSION: u16 = 2;
    pub const WRITER_VERSION: u16 = 3;
    pub const ENCRYPTION: u16 = 4;
    pub const KEY_SLOT: u16 = 5;
    pub const HEADER_CHECK: u16 = 6;
}

/// Records 4 and 5 of an encrypted image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncryptionInfo {
    /// Random id of this encryption; every key is derived under it.
    pub crypt_id: [u8; CRYPT_ID_LEN],
    /// The key slots in the order they are stored, each the bytes it was read
    /// as. Only the id (their first 8 bytes) means something to this crate.
    pub slots: Vec<Vec<u8>>,
}

/// What a header says about encryption: the feature bit and records 4 to 6
/// taken together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Encryption {
    /// Neither the bit nor any of the records.
    Off,
    /// The bit and a consistent set of records.
    On(EncryptionInfo),
    /// They contradict each other, for this reason. The header still decodes,
    /// so a reader can tell that this copy is the newest and refuse the image
    /// instead of taking an older copy; it can't be encoded.
    Corrupt(&'static str),
}

impl Encryption {
    /// Judges the payloads of all records 4, 5 and 6 found in one header.
    fn from_records(
        features: &FeatureSet,
        params: &[&[u8]],
        slots: &[&[u8]],
        checks: &[&[u8]],
    ) -> Self {
        if !features.is_encrypted() {
            return if params.is_empty() && slots.is_empty() && checks.is_empty() {
                Self::Off
            } else {
                Self::Corrupt("encryption records without the encrypted feature bit")
            };
        }
        let &[params] = params else {
            return Self::Corrupt("not exactly one encryption record");
        };
        let &[check] = checks else {
            return Self::Corrupt("not exactly one header check record");
        };
        if check.len() != HEADER_CHECK_LEN {
            return Self::Corrupt("the header check record has the wrong length");
        }
        let mut r = Reader::new(params, "encryption record");
        let (Ok(scheme), Ok(_reserved), Ok(crypt_id)) = (r.u16(), r.u16(), r.array()) else {
            return Self::Corrupt("the encryption record is too short");
        };
        if scheme != ENCRYPTION_SCHEME {
            return Self::Corrupt("unknown encryption scheme");
        }
        let info = EncryptionInfo {
            crypt_id,
            slots: slots.iter().map(|s| s.to_vec()).collect(),
        };
        match info.problem(features) {
            Some(problem) => Self::Corrupt(problem),
            None => Self::On(info),
        }
    }
}

impl EncryptionInfo {
    /// What makes these records wrong on an image with `features`. The number
    /// and lengths of slots never do: the record area is their only bound.
    fn problem(&self, features: &FeatureSet) -> Option<&'static str> {
        if !features.is_packed() || !features.has_compressed_meta() {
            return Some("encrypted without packed and compressed-meta");
        }
        let mut ids = BTreeSet::new();
        for slot in &self.slots {
            if slot.len() < MIN_SLOT_LEN {
                return Some("a key slot is too short");
            }
            if !ids.insert(&slot[..SLOT_ID_LEN]) {
                return Some("two key slots have the same id");
            }
        }
        None
    }
}

/// The keyed check of one encoded header copy and the bytes it covers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeaderCheck {
    /// Everything in front of the BLAKE3 field as it is stored, bytes after
    /// the end marker included, with the check's own payload zeroed.
    pub covered: Vec<u8>,
    /// The check as stored.
    pub tag: [u8; HEADER_CHECK_LEN],
}

impl HeaderCheck {
    /// Finds the check in a raw header copy that decoded as encrypted.
    pub fn of(copy: &[u8]) -> Result<Self> {
        let what = "header check";
        let body = copy.get(..CHECKSUM_OFFSET).ok_or(FormatError::Truncated {
            what,
            needed: CHECKSUM_OFFSET.saturating_sub(copy.len()),
        })?;
        let mut r = Reader::new(&body[RECORDS_OFFSET..], what);
        loop {
            let tag = r.u16()?;
            let len = usize::from(r.u16()?);
            if tag == tag::END {
                return Err(r.invalid("no header check record"));
            }
            let at = CHECKSUM_OFFSET - r.remaining();
            let payload = r.take(len)?;
            if tag != tag::HEADER_CHECK {
                continue;
            }
            let tag = payload
                .try_into()
                .map_err(|_| r.invalid(format!("{len} bytes")))?;
            let mut covered = body.to_vec();
            covered[at..at + HEADER_CHECK_LEN].fill(0);
            return Ok(Self { covered, tag });
        }
    }
}

/// A decoded header copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    /// Which copy this is.
    pub slot: HeaderSlot,
    /// Clean or open.
    pub state: VolumeState,
    /// Feature bits.
    pub features: FeatureSet,
    /// Identity of the image; also stamped into future slice headers.
    pub image_uuid: [u8; 16],
    /// Commit number; strictly increasing.
    pub sequence: u64,
    /// Newest first; `roots[0]` is the current root.
    pub roots: Vec<RootSet>,
    /// Volume settings.
    pub settings: Settings,
    /// chonkfs version that created the image (diagnostics only).
    pub creator_version: String,
    /// chonkfs version that last wrote the image (diagnostics only).
    pub writer_version: String,
    /// Whether the image is encrypted, and its key slots.
    pub encryption: Encryption,
    /// Records from newer versions, preserved verbatim.
    pub unknown_records: Vec<UnknownRecord>,
}

impl Header {
    /// The current root.
    pub fn current_root(&self) -> Option<&RootSet> {
        self.roots.first()
    }

    /// The encryption records of an encrypted image, `None` for one that
    /// isn't, or an error if the header contradicts itself about it.
    pub fn encryption_info(&self) -> Result<Option<&EncryptionInfo>> {
        match &self.encryption {
            Encryption::Off => Ok(None),
            Encryption::On(info) => Ok(Some(info)),
            Encryption::Corrupt(problem) => Err(FormatError::Invalid {
                what: "header",
                detail: (*problem).to_owned(),
            }),
        }
    }

    /// Serialises to exactly [`HEADER_SIZE`] bytes, checksum included. Fails
    /// for an encrypted image, whose copies need a keyed check:
    /// [`encode_checked`](Self::encode_checked).
    pub fn encode(&self) -> Result<[u8; HEADER_SIZE]> {
        let (out, check_at) = self.lay_out()?;
        if check_at.is_some() {
            return Err(FormatError::Invalid {
                what: "header",
                detail: "an encrypted image's header needs its keyed check".into(),
            });
        }
        Ok(finish(out))
    }

    /// Like [`encode`](Self::encode) for an encrypted image: `check` computes
    /// the keyed check from the bytes it covers. Copies differ in their slot
    /// field, so each needs its own.
    pub fn encode_checked<E: From<FormatError>>(
        &self,
        check: impl FnOnce(&[u8]) -> std::result::Result<[u8; HEADER_CHECK_LEN], E>,
    ) -> std::result::Result<[u8; HEADER_SIZE], E> {
        let (mut out, check_at) = self.lay_out()?;
        let at = check_at.ok_or(FormatError::Invalid {
            what: "header",
            detail: "only an encrypted image's header has a keyed check".into(),
        })?;
        let tag = check(&out[..CHECKSUM_OFFSET])?;
        out[at..at + HEADER_CHECK_LEN].copy_from_slice(&tag);
        Ok(finish(out))
    }

    /// Bytes of the record area this header leaves unused, also before it has
    /// a root. Fails if it doesn't fit at all.
    pub fn free_record_bytes(&self) -> Result<usize> {
        Ok(CHECKSUM_OFFSET - self.encode_body()?.0.len())
    }

    /// Everything up to and including the end marker, and where in it the
    /// zeroed keyed check is.
    fn encode_body(&self) -> Result<(Vec<u8>, Option<usize>)> {
        let mut w = Writer::new();
        w.bytes(&MAGIC);
        w.u8(self.slot.to_u8());
        w.u8(match self.state {
            VolumeState::Clean => 0,
            VolumeState::Open => 1,
        });
        w.bytes(&[0; 6]);
        w.u64(self.features.compat);
        w.u64(self.features.ro_compat);
        w.u64(self.features.incompat);
        w.bytes(&self.image_uuid);
        w.u64(self.sequence);
        debug_assert_eq!(w.len(), PREFIX_LEN);
        for root in &self.roots {
            root.encode(&mut w);
        }
        w.bytes(&vec![
            0;
            ROOT_RING_LEN.saturating_sub(self.roots.len())
                * RootSet::ENCODED_LEN
        ]);
        debug_assert_eq!(w.len(), RECORDS_OFFSET);

        let mut settings = Writer::new();
        settings.u8(self.settings.level.to_u8());
        settings.u8(u8::from(self.settings.case_sensitive));
        settings.u8(self.settings.recovery_percent);
        settings.u8(0);
        settings.u64(self.settings.max_size.unwrap_or(0));
        let mut params = Writer::new();
        let info = self.encryption_info()?;
        let problem = if info.is_some() == self.features.is_encrypted() {
            info.and_then(|i| i.problem(&self.features))
        } else {
            Some("the encrypted feature bit and the encryption records disagree")
        };
        if let Some(problem) = problem {
            return Err(FormatError::Invalid {
                what: "header",
                detail: problem.into(),
            });
        }
        if let Some(info) = info {
            params.u16(ENCRYPTION_SCHEME);
            params.u16(0);
            params.bytes(&info.crypt_id);
        }
        let params = params.into_inner();
        let mut records: Vec<(u16, &[u8])> = Vec::new();
        let settings = settings.into_inner();
        records.push((tag::SETTINGS, &settings));
        records.push((tag::CREATOR_VERSION, self.creator_version.as_bytes()));
        records.push((tag::WRITER_VERSION, self.writer_version.as_bytes()));
        if let Some(info) = info {
            records.push((tag::ENCRYPTION, &params));
            records.push((tag::HEADER_CHECK, &[0; HEADER_CHECK_LEN]));
            records.extend(info.slots.iter().map(|s| (tag::KEY_SLOT, s.as_slice())));
        }
        let mut check_at = None;
        for u in &self.unknown_records {
            records.push((u.tag, &u.payload));
        }
        for (tag, payload) in records {
            let len = u16::try_from(payload.len()).map_err(|_| FormatError::Invalid {
                what: "header",
                detail: format!("record {tag} is {} bytes", payload.len()),
            })?;
            w.u16(tag);
            w.u16(len);
            if tag == tag::HEADER_CHECK && info.is_some() {
                check_at = Some(w.len());
            }
            w.bytes(payload);
        }
        // The end marker must fit too.
        if w.len() + 4 > CHECKSUM_OFFSET {
            return Err(FormatError::Invalid {
                what: "header",
                detail: format!(
                    "records need {} bytes, only {RECORDS_CAPACITY} available",
                    w.len() + 4 - RECORDS_OFFSET
                ),
            });
        }
        w.u16(tag::END);
        w.u16(0);
        Ok((w.into_inner(), check_at))
    }

    /// The copy without its checksum, and where the zeroed keyed check is.
    fn lay_out(&self) -> Result<([u8; HEADER_SIZE], Option<usize>)> {
        if self.roots.is_empty() || self.roots.len() > ROOT_RING_LEN {
            return Err(FormatError::Invalid {
                what: "header",
                detail: format!("root ring holds {} roots", self.roots.len()),
            });
        }
        let (body, check_at) = self.encode_body()?;
        let mut out = [0u8; HEADER_SIZE];
        out[..body.len()].copy_from_slice(&body);
        Ok((out, check_at))
    }

    /// Parses and verifies one header copy.
    pub fn decode(buf: &[u8]) -> Result<Self> {
        let what = "header";
        if buf.len() < HEADER_SIZE {
            return Err(FormatError::Truncated {
                what,
                needed: HEADER_SIZE - buf.len(),
            });
        }
        let buf = &buf[..HEADER_SIZE];
        if buf[..MAGIC.len()] != MAGIC {
            return Err(FormatError::BadMagic { what });
        }
        if Checksum::of(&buf[..CHECKSUM_OFFSET]).0 != buf[CHECKSUM_OFFSET..] {
            return Err(FormatError::ChecksumMismatch { what });
        }

        let mut r = Reader::new(&buf[MAGIC.len()..CHECKSUM_OFFSET], what);
        let slot = HeaderSlot::from_u8(r.u8()?, &r)?;
        let state = match r.u8()? {
            0 => VolumeState::Clean,
            1 => VolumeState::Open,
            other => return Err(r.invalid(format!("unknown volume state {other}"))),
        };
        r.take(6)?;
        let features = FeatureSet {
            compat: r.u64()?,
            ro_compat: r.u64()?,
            incompat: r.u64()?,
        };
        let image_uuid = r.array()?;
        let sequence = r.u64()?;

        let mut roots = Vec::with_capacity(ROOT_RING_LEN);
        let mut ring_ended = false;
        for _ in 0..ROOT_RING_LEN {
            match RootSet::decode(&mut r)? {
                Some(_) if ring_ended => return Err(r.invalid("gap in the root ring")),
                Some(root) => {
                    if let Some(newer) = roots.last().map(|n: &RootSet| n.seq)
                        && root.seq >= newer
                    {
                        return Err(r.invalid("root ring not newest-first"));
                    }
                    roots.push(root);
                }
                None => ring_ended = true,
            }
        }
        // Header-only commits (open/clean marks, rollback) advance the
        // sequence without adding a root, so the newest root may be older.
        match roots.first() {
            Some(root) if root.seq <= sequence => {}
            _ => return Err(r.invalid("newest root is missing or newer than the header")),
        }

        let mut settings = None;
        let mut creator_version = String::new();
        let mut writer_version = String::new();
        let (mut params, mut slots, mut checks) = (Vec::new(), Vec::new(), Vec::new());
        let mut unknown_records = Vec::new();
        loop {
            let tag = r.u16()?;
            let len = usize::from(r.u16()?);
            if tag == tag::END {
                break;
            }
            let payload = r.take(len)?;
            match tag {
                tag::SETTINGS => settings = Some(decode_settings(payload)?),
                tag::CREATOR_VERSION => creator_version = decode_text(payload)?,
                tag::WRITER_VERSION => writer_version = decode_text(payload)?,
                tag::ENCRYPTION => params.push(payload),
                tag::KEY_SLOT => slots.push(payload),
                tag::HEADER_CHECK => checks.push(payload),
                _ => unknown_records.push(UnknownRecord {
                    tag,
                    payload: payload.to_vec(),
                }),
            }
        }
        let settings = settings.ok_or_else(|| r.invalid("no settings record"))?;

        Ok(Self {
            slot,
            state,
            features,
            image_uuid,
            sequence,
            roots,
            settings,
            creator_version,
            writer_version,
            encryption: Encryption::from_records(&features, &params, &slots, &checks),
            unknown_records,
        })
    }
}

/// Puts the checksum in: the last thing done to a copy.
fn finish(mut copy: [u8; HEADER_SIZE]) -> [u8; HEADER_SIZE] {
    let sum = Checksum::of(&copy[..CHECKSUM_OFFSET]);
    copy[CHECKSUM_OFFSET..].copy_from_slice(&sum.0);
    copy
}

/// Fields may be appended to a record in later versions; readers ignore
/// trailing bytes they don't know (FORMAT.md → Conventions).
fn decode_settings(payload: &[u8]) -> Result<Settings> {
    let mut r = Reader::new(payload, "settings record");
    let level = Level::from_u8(r.u8()?, &r)?;
    let case_sensitive = match r.u8()? {
        0 => false,
        1 => true,
        other => return Err(r.invalid(format!("case_sensitive = {other}"))),
    };
    let recovery_percent = r.u8()?;
    r.u8()?;
    let max_size = r.u64()?;
    Ok(Settings {
        level,
        case_sensitive,
        recovery_percent,
        max_size: (max_size != 0).then_some(max_size),
    })
}

fn decode_text(payload: &[u8]) -> Result<String> {
    String::from_utf8(payload.to_vec()).map_err(|e| FormatError::Invalid {
        what: "header text record",
        detail: e.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extent::{Checksum, ExtentRef};
    use proptest::prelude::*;

    fn extent(offset: u64) -> ExtentRef {
        ExtentRef {
            slice_id: 0,
            len: 100,
            offset,
            checksum: Checksum::of(&offset.to_le_bytes()),
        }
    }

    fn mirror(offset: u64) -> MirrorRef {
        MirrorRef {
            copies: [extent(offset), extent(offset + 4096)],
        }
    }

    fn sample() -> Header {
        Header {
            slot: HeaderSlot::B,
            state: VolumeState::Open,
            features: FeatureSet::default(),
            image_uuid: [7; 16],
            sequence: 9,
            roots: vec![
                RootSet {
                    seq: 9,
                    data_end: 65536,
                    alloc: mirror(8192),
                    meta: Some(mirror(16384)),
                },
                RootSet {
                    seq: 8,
                    data_end: 32768,
                    alloc: mirror(24576),
                    meta: None,
                },
            ],
            settings: Settings::default(),
            creator_version: "0.1.0".into(),
            writer_version: "0.1.0".into(),
            encryption: Encryption::Off,
            unknown_records: vec![UnknownRecord {
                tag: 900,
                payload: b"from the future".to_vec(),
            }],
        }
    }

    #[test]
    fn round_trips() {
        let h = sample();
        let bytes = h.encode().unwrap();
        assert_eq!(Header::decode(&bytes).unwrap(), h);
    }

    #[test]
    fn detects_any_flipped_bit() {
        let bytes = sample().encode().unwrap();
        for i in [0, 8, 60, 100, 2000, 4095] {
            let mut bad = bytes;
            bad[i] ^= 0x10;
            assert!(Header::decode(&bad).is_err(), "flip at {i} went unnoticed");
        }
    }

    #[test]
    fn rejects_all_zero_slot() {
        assert_eq!(
            Header::decode(&[0; HEADER_SIZE]),
            Err(FormatError::BadMagic { what: "header" })
        );
    }

    #[test]
    fn rejects_record_overflow() {
        let mut h = sample();
        h.unknown_records.push(UnknownRecord {
            tag: 901,
            payload: vec![0; RECORDS_CAPACITY],
        });
        assert!(h.encode().is_err());
    }

    fn slot_bytes(id: u8, len: usize) -> Vec<u8> {
        let mut s = vec![0xc3; len];
        s[..SLOT_ID_LEN].fill(id);
        s
    }

    fn encrypted() -> Header {
        Header {
            features: crate::CREATE_FEATURES.union(&FeatureSet {
                incompat: crate::INCOMPAT_ENCRYPTED,
                ..FeatureSet::default()
            }),
            encryption: Encryption::On(EncryptionInfo {
                crypt_id: [0x1d; CRYPT_ID_LEN],
                slots: vec![slot_bytes(1, 226), slot_bytes(2, 12), slot_bytes(3, 400)],
            }),
            ..sample()
        }
    }

    /// A stand-in for the store's HMAC: any function of the covered bytes.
    fn tag_of(covered: &[u8]) -> Result<[u8; HEADER_CHECK_LEN]> {
        assert_eq!(covered.len(), CHECKSUM_OFFSET);
        Ok(Checksum::of(covered).0)
    }

    #[test]
    fn an_encrypted_header_round_trips_with_its_check() {
        let h = encrypted();
        let bytes = h.encode_checked(tag_of).unwrap();
        assert_eq!(Header::decode(&bytes).unwrap(), h);
        let check = HeaderCheck::of(&bytes).unwrap();
        assert_eq!(check.tag, tag_of(&check.covered).unwrap());
        // The covered bytes are the copy's, but for the check itself.
        let differing = (0..CHECKSUM_OFFSET)
            .filter(|&i| check.covered[i] != bytes[i])
            .count();
        assert!((1..=HEADER_CHECK_LEN).contains(&differing));

        // Bytes after the end marker are covered too.
        let mut dirty = bytes;
        dirty[CHECKSUM_OFFSET - 1] = 1;
        let check = HeaderCheck::of(&dirty).unwrap();
        assert_ne!(check.tag, tag_of(&check.covered).unwrap());
    }

    #[test]
    fn each_kind_of_header_has_one_way_to_be_encoded() {
        assert!(encrypted().encode().is_err());
        assert!(sample().encode_checked(tag_of).is_err());
        assert!(HeaderCheck::of(&sample().encode().unwrap()).is_err());
        assert!(HeaderCheck::of(&[0; 100]).is_err());
    }

    #[test]
    fn free_record_bytes_counts_down_to_what_still_fits() {
        let mut h = sample();
        let free = h.free_record_bytes().unwrap();
        h.creator_version.push_str(&"x".repeat(free));
        assert_eq!(h.free_record_bytes().unwrap(), 0);
        h.encode().unwrap();
        h.creator_version.push('x');
        assert!(h.free_record_bytes().is_err() && h.encode().is_err());
    }

    /// Payloads for `from_records`, one consistent set to break.
    fn judged(
        features: FeatureSet,
        params: &[Vec<u8>],
        slots: &[Vec<u8>],
        checks: &[Vec<u8>],
    ) -> Encryption {
        fn refs(v: &[Vec<u8>]) -> Vec<&[u8]> {
            v.iter().map(Vec::as_slice).collect()
        }
        Encryption::from_records(&features, &refs(params), &refs(slots), &refs(checks))
    }

    #[test]
    fn contradicting_encryption_records_are_corrupt() {
        let on = encrypted().features;
        let params = [[&[1, 0, 0, 0][..], &[9; CRYPT_ID_LEN]].concat()];
        let check = [vec![7; HEADER_CHECK_LEN]];
        let slot = [slot_bytes(1, 226)];
        let bad = |e: Encryption, why: &str| {
            assert!(
                matches!(e, Encryption::Corrupt(p) if p.contains(why)),
                "{why}: {e:?}"
            );
        };
        assert!(matches!(
            judged(on, &params, &slot, &check),
            Encryption::On(_)
        ));
        // No number of slots is wrong, none included.
        assert!(matches!(
            judged(on, &params, &[], &check),
            Encryption::On(_)
        ));
        let many: Vec<_> = (0..60).map(|i| slot_bytes(i, 12)).collect();
        assert!(matches!(
            judged(on, &params, &many, &check),
            Encryption::On(_)
        ));

        // The bit without its records, and the records without the bit.
        bad(judged(on, &[], &slot, &check), "encryption record");
        bad(judged(on, &params, &slot, &[]), "header check");
        let off = crate::CREATE_FEATURES;
        assert_eq!(judged(off, &[], &[], &[]), Encryption::Off);
        bad(judged(off, &params, &[], &[]), "without the encrypted");
        bad(judged(off, &[], &slot, &[]), "without the encrypted");
        bad(judged(off, &[], &[], &check), "without the encrypted");
        for missing in [crate::INCOMPAT_PACKED, crate::INCOMPAT_COMPRESSED_META] {
            let features = FeatureSet {
                incompat: on.incompat & !missing,
                ..on
            };
            bad(judged(features, &params, &slot, &check), "without packed");
        }

        // Two of what there is one of.
        let twice = |v: &[Vec<u8>]| [v[0].clone(), v[0].clone()];
        bad(judged(on, &twice(&params), &slot, &check), "exactly one");
        bad(judged(on, &params, &slot, &twice(&check)), "exactly one");
        bad(judged(on, &params, &twice(&slot), &check), "same id");

        // Wrong shapes.
        bad(judged(on, &params, &slot, &[vec![7; 33]]), "wrong length");
        bad(judged(on, &[vec![1; 35]], &slot, &check), "too short");
        bad(judged(on, &params, &[vec![1; 11]], &check), "too short");
        let mut scheme_2 = params.clone();
        scheme_2[0][0] = 2;
        bad(judged(on, &scheme_2, &slot, &check), "scheme");
    }

    /// A copy whose records contradict each other still decodes, so its
    /// sequence number counts, but it is never written.
    #[test]
    fn a_corrupt_copy_decodes_and_cannot_be_encoded() {
        let mut bytes = encrypted().encode_checked(tag_of).unwrap();
        bytes[32] &= !(crate::INCOMPAT_ENCRYPTED as u8);
        let h = Header::decode(&finish(bytes)).unwrap();
        assert_eq!(h.sequence, encrypted().sequence);
        assert!(matches!(h.encryption, Encryption::Corrupt(_)));
        assert!(h.encryption_info().is_err());
        assert!(h.encode().is_err() && h.encode_checked(tag_of).is_err());
    }

    #[test]
    fn layout_constants_add_up() {
        assert_eq!(RECORDS_OFFSET, 64 + 8 * 208);
        const { assert!(RECORDS_CAPACITY > 1024) };
    }

    proptest! {
        /// Fuzz-style: arbitrary bytes behind a valid magic and checksum must
        /// decode or fail cleanly, never panic.
        #[test]
        fn decode_never_panics(body in proptest::collection::vec(any::<u8>(), CHECKSUM_OFFSET - MAGIC.len())) {
            let mut buf = [0u8; HEADER_SIZE];
            buf[..MAGIC.len()].copy_from_slice(&MAGIC);
            buf[MAGIC.len()..CHECKSUM_OFFSET].copy_from_slice(&body);
            let sum = Checksum::of(&buf[..CHECKSUM_OFFSET]);
            buf[CHECKSUM_OFFSET..].copy_from_slice(&sum.0);
            let _ = Header::decode(&buf);
            let _ = HeaderCheck::of(&buf);
        }
    }
}
