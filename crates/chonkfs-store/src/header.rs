//! Header copies as raw bytes: which one an image opens from, and whether it
//! can be trusted.
//!
//! Choosing needs no key: the newest copy whose checksum is right. On an
//! encrypted image that copy must then pass its keyed check before anything
//! in it is followed. If it doesn't, the image is refused, never opened from
//! an older copy, so an altered copy can't steer which commit is read.

use chonkfs_crypt::{Slot, SlotKind, Unlock, Unlocked, VolumeKeys, unlock};
use chonkfs_format::{
    Access, DATA_START, Encryption, EncryptionInfo, HEADER_SIZE, Header, HeaderCheck, HeaderSlot,
    KNOWN_FEATURES,
};
use tracing::debug;

use crate::backing::Backing;
use crate::error::{Result, StoreError};

/// Most key slots this build writes. Reading has no such limit.
pub const MAX_KEY_SLOTS: usize = 8;
/// Bytes of the record area that adding a slot must leave free, so the header
/// still fits when a later writer's version text is longer.
const SPARE_RECORD_BYTES: usize = 64;

/// Encodes one copy, with its keyed check when the image has keys. The only
/// place headers are encoded.
pub(crate) fn encode_copy(header: &Header, keys: Option<&VolumeKeys>) -> Result<[u8; HEADER_SIZE]> {
    match keys {
        None => Ok(header.encode()?),
        Some(keys) => header.encode_checked(|covered| Ok(keys.header_tag(covered)?)),
    }
}

/// Runs the keyed check on the bytes of a copy, as they were read: bytes a
/// decoder skips are covered too.
pub(crate) fn verify_copy(copy: &[u8], keys: &VolumeKeys) -> Result<()> {
    let check = HeaderCheck::of(copy)?;
    keys.verify_header(&check.covered, &check.tag)
        .map_err(|_| StoreError::HeaderTampered)
}

/// Reads the copy at `at` of an image of `len` bytes.
pub(crate) fn read_copy(backing: &(impl Backing + ?Sized), at: u64, len: u64) -> Result<Vec<u8>> {
    let end = at.saturating_add(HEADER_SIZE as u64);
    if end > len {
        return Err(StoreError::Truncated {
            expected: end,
            actual: len,
        });
    }
    let mut buf = vec![0; HEADER_SIZE];
    backing.read_at(at, &mut buf)?;
    Ok(buf)
}

/// Reads the copy an open would look for in `slot`: the tail is the last 4096
/// bytes of the file. `None` for a tail that would lie in the start slots.
fn read_slot(
    backing: &(impl Backing + ?Sized),
    slot: HeaderSlot,
    len: u64,
) -> Option<Result<Vec<u8>>> {
    let at = match slot {
        HeaderSlot::A => 0,
        HeaderSlot::B => HEADER_SIZE as u64,
        HeaderSlot::Tail => len
            .checked_sub(HEADER_SIZE as u64)
            .filter(|&at| at >= DATA_START)?,
    };
    Some(read_copy(backing, at, len))
}

/// The key slots of an encrypted header.
pub(crate) fn decode_slots(info: &EncryptionInfo) -> Result<Vec<Slot>> {
    Ok(info
        .slots
        .iter()
        .map(|s| Slot::decode(s))
        .collect::<chonkfs_crypt::Result<_>>()?)
}

/// `header` with `slots` in place of its own, if a writer may write that:
/// something a person can hold must still open the volume, and slots are only
/// added while there is room. What another build put there is no reason to
/// refuse a change that doesn't add to it.
pub(crate) fn with_slots(header: &Header, info: EncryptionInfo, slots: &[Slot]) -> Result<Header> {
    if !slots
        .iter()
        .any(|s| matches!(s.kind(), SlotKind::KEY_FILE | SlotKind::RECOVERY_CODE))
    {
        return Err(StoreError::SlotsRefused(
            "no key file or recovery code would be left",
        ));
    }
    let had = info.slots.len();
    let bare = Header {
        encryption: Encryption::On(info.clone()),
        ..header.clone()
    };
    let next = Header {
        encryption: Encryption::On(EncryptionInfo {
            slots: slots.iter().map(|s| s.as_bytes().to_vec()).collect(),
            ..info
        }),
        ..header.clone()
    };
    if slots.len() > MAX_KEY_SLOTS && slots.len() > had {
        return Err(StoreError::SlotsRefused("a volume has at most 8 key slots"));
    }
    let free = next.free_record_bytes()?;
    if free < SPARE_RECORD_BYTES && free < bare.free_record_bytes()? {
        return Err(StoreError::SlotsRefused(
            "the header has no room for another key slot",
        ));
    }
    Ok(next)
}

/// Reads the raw header copies an open looks at, for
/// [`PublicHeader::from_copies`]. A copy that can't be read is left out.
pub fn read_header_copies(backing: &(impl Backing + ?Sized)) -> Result<Vec<(HeaderSlot, Vec<u8>)>> {
    let len = backing.len()?;
    Ok([HeaderSlot::A, HeaderSlot::B, HeaderSlot::Tail]
        .into_iter()
        .filter_map(|slot| Some((slot, read_slot(backing, slot, len)?.ok()?)))
        .collect())
}

/// What an image shows without its key: the header copy it opens from.
///
/// On an encrypted image nothing here is proven until
/// [`try_unlock`](Self::try_unlock) succeeds; anyone who can write the file
/// can change it.
#[derive(Debug, Clone)]
pub struct PublicHeader {
    header: Header,
    /// The copy as read, which the keyed check covers.
    copy: Vec<u8>,
    bad_slots: Vec<(HeaderSlot, String)>,
    slots: Vec<Slot>,
}

impl PublicHeader {
    /// Picks from raw 4096-byte copies the one [`Store::open`] would open
    /// from, and refuses what it would refuse there. Works on bytes alone, so
    /// another process can do the reading.
    ///
    /// [`Store::open`]: crate::Store::open
    pub fn from_copies(copies: &[(HeaderSlot, Vec<u8>)]) -> Result<Self> {
        Self::choose(|slot| {
            let (_, copy) = copies.iter().find(|(s, _)| *s == slot)?;
            Some(Ok(copy.clone()))
        })
    }

    pub(crate) fn read(backing: &(impl Backing + ?Sized), len: u64) -> Result<Self> {
        Self::choose(|slot| read_slot(backing, slot, len))
    }

    fn choose(read: impl Fn(HeaderSlot) -> Option<Result<Vec<u8>>>) -> Result<Self> {
        let mut bad_slots = Vec::new();
        let mut found: Option<(Header, Vec<u8>)> = None;
        // The tail copy is the last resort, only tried when A and B are both bad.
        for candidates in [&[HeaderSlot::A, HeaderSlot::B][..], &[HeaderSlot::Tail]] {
            if found.is_some() {
                break;
            }
            for &slot in candidates {
                let Some(copy) = read(slot) else { continue };
                match copy.and_then(|c| Ok((Header::decode(&c)?, c))) {
                    Ok((h, copy))
                        if found.as_ref().is_none_or(|(f, _)| h.sequence > f.sequence) =>
                    {
                        found = Some((h, copy));
                    }
                    Ok(_) => {}
                    Err(e) => bad_slots.push((slot, e.to_string())),
                }
            }
        }
        let (header, copy) = found.ok_or(StoreError::NoValidHeader)?;
        for (slot, why) in &bad_slots {
            debug!(?slot, why, "header copy unusable");
        }
        // Unknown bits first: they may change what the records mean.
        if let Access::Refuse { unknown_incompat } = header.features.access(&KNOWN_FEATURES) {
            return Err(StoreError::UnsupportedFeatures {
                unknown: unknown_incompat,
            });
        }
        let slots = match header.encryption_info()? {
            Some(info) => decode_slots(info)?,
            None => Vec::new(),
        };
        Ok(Self {
            header,
            copy,
            bad_slots,
            slots,
        })
    }

    /// The header.
    pub fn header(&self) -> &Header {
        &self.header
    }

    /// Copies that failed to decode, with the reason.
    pub fn bad_slots(&self) -> &[(HeaderSlot, String)] {
        &self.bad_slots
    }

    /// Whether the image needs a key.
    pub fn is_encrypted(&self) -> bool {
        self.header.features.is_encrypted()
    }

    /// The ways of opening the image, unknown kinds included; empty if it
    /// isn't encrypted.
    pub fn slots(&self) -> &[Slot] {
        &self.slots
    }

    /// Opens a slot with `way` and runs the keyed check on this copy, exactly
    /// as [`Store::open_with`](crate::Store::open_with) does before it follows
    /// any root.
    pub fn try_unlock(&self, way: &Unlock) -> Result<Unlocked> {
        let info = self
            .header
            .encryption_info()?
            .ok_or(StoreError::NotEncrypted)?;
        let unlocked = unlock(&self.slots, &self.header.image_uuid, &info.crypt_id, way)?;
        verify_copy(&self.copy, &unlocked.keys)?;
        Ok(unlocked)
    }

    pub(crate) fn into_parts(self) -> (Header, Vec<(HeaderSlot, String)>) {
        (self.header, self.bad_slots)
    }
}
