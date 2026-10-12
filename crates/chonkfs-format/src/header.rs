//! The 4 KiB image header (FORMAT.md → Header).
//!
//! An image holds three copies: slots A and B at the start, written
//! alternately by commits, and a tail copy after the last extent as a last
//! resort if the start of the file is overwritten. Opening takes the valid
//! copy with the highest sequence number.
//!
//! Layout: a fixed prefix (magic, features, identity, root ring), then a
//! tagged record area for everything that may grow, then a BLAKE3 checksum
//! over all preceding bytes.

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
    /// Records from newer versions, preserved verbatim.
    pub unknown_records: Vec<UnknownRecord>,
}

impl Header {
    /// The current root.
    pub fn current_root(&self) -> Option<&RootSet> {
        self.roots.first()
    }

    /// Serialises to exactly [`HEADER_SIZE`] bytes, checksum included.
    pub fn encode(&self) -> Result<[u8; HEADER_SIZE]> {
        if self.roots.is_empty() || self.roots.len() > ROOT_RING_LEN {
            return Err(FormatError::Invalid {
                what: "header",
                detail: format!("root ring holds {} roots", self.roots.len()),
            });
        }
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
            (ROOT_RING_LEN - self.roots.len())
                * RootSet::ENCODED_LEN
        ]);
        debug_assert_eq!(w.len(), RECORDS_OFFSET);

        let mut settings = Writer::new();
        settings.u8(self.settings.level.to_u8());
        settings.u8(u8::from(self.settings.case_sensitive));
        settings.u8(self.settings.recovery_percent);
        settings.u8(0);
        settings.u64(self.settings.max_size.unwrap_or(0));
        let mut records: Vec<(u16, &[u8])> = Vec::new();
        let settings = settings.into_inner();
        records.push((tag::SETTINGS, &settings));
        records.push((tag::CREATOR_VERSION, self.creator_version.as_bytes()));
        records.push((tag::WRITER_VERSION, self.writer_version.as_bytes()));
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

        let mut out = [0u8; HEADER_SIZE];
        let body = w.into_inner();
        out[..body.len()].copy_from_slice(&body);
        let sum = Checksum::of(&out[..CHECKSUM_OFFSET]);
        out[CHECKSUM_OFFSET..].copy_from_slice(&sum.0);
        Ok(out)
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
            unknown_records,
        })
    }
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
        }
    }
}
