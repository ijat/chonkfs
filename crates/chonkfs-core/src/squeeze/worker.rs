//! Squeeze workers: compress a pack's raw bytes, prove they decode back, and
//! compute the pack's parity on images that keep it.
//!
//! Workers hold no lock and touch no table or extent: they get raw bytes and
//! return stored bytes, so compression (0.1–1 s per pack at high levels)
//! never delays a commit or a foreground operation. Parity depends only on
//! the stored bytes, so the image still doesn't depend on which worker ran
//! (I-DETERMINISTIC).

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Mutex, PoisonError};

use chonkfs_codec::recovery::{self, Protection};
use chonkfs_codec::{Class, CodecError, CodecRegistry, TransformRegistry};
use chonkfs_format::{
    CodecId, Level, MAX_PACK_STORED_LEN, TransformId, data_shards, parity_shards,
};

/// A pack to compress: unit `seq`'s raw bytes.
pub(super) struct Job {
    pub seq: u64,
    pub raw: Vec<u8>,
    pub class: Class,
}

/// A pack ready to store: `stored = transform(codec(raw))`, checked.
pub(super) struct PackBytes {
    pub codec: CodecId,
    pub transform: TransformId,
    pub raw_len: u32,
    pub stored: Vec<u8>,
    /// The pack's parity; `None` when the image keeps none.
    pub recovery: Option<Protection>,
}

/// A worker's result for one job.
pub(super) enum Built {
    Pack(PackBytes),
    /// Compressing or computing parity failed, or the result didn't decode
    /// back; nothing is stored and the unit is left as it is.
    Failed(String),
}

/// A worker thread's loop: one job at a time until the job channel closes.
/// Once the pass is asked to stop, jobs are answered without compressing, so
/// a stopping pass waits for at most the compressions already running.
pub(super) fn run(
    jobs: &Mutex<Receiver<Job>>,
    done: &Sender<(u64, Built)>,
    codecs: &CodecRegistry,
    transforms: &TransformRegistry,
    level: Level,
    recovery_percent: u8,
    stop: super::Stop<'_>,
) {
    loop {
        // The lock is held only to take a job, never while compressing.
        let job = match jobs.lock().unwrap_or_else(PoisonError::into_inner).recv() {
            Ok(job) => job,
            Err(_) => return,
        };
        if stop() {
            if done
                .send((job.seq, Built::Failed("the pass was interrupted".into())))
                .is_err()
            {
                return;
            }
            continue;
        }
        let built = catch_unwind(AssertUnwindSafe(|| {
            encode_pack(
                codecs,
                transforms,
                &job.raw,
                job.class,
                level,
                recovery_percent,
            )
        }));
        let built = match built {
            Ok(Ok(pack)) => Built::Pack(pack),
            Ok(Err(e)) => Built::Failed(e.to_string()),
            // A codec bug must not take the volume down: the pack is dropped.
            Err(_) => Built::Failed("a codec panicked".into()),
        };
        if done.send((job.seq, built)).is_err() {
            return;
        }
    }
}

/// Compresses `raw` with the policy's codec for `class` at `level`, applies
/// the identity block transform (the stage encryption will use), and checks
/// the whole chain: the codec output decodes back to `raw` (inside
/// `chonkfs_codec::encode`) and undoing the transform gives the codec output
/// back. Nothing that fails a check is ever stored. At a `recovery_percent`
/// above 0 it also computes the pack's parity; at 0 no parity work happens.
pub(super) fn encode_pack(
    codecs: &CodecRegistry,
    transforms: &TransformRegistry,
    raw: &[u8],
    class: Class,
    level: Level,
    recovery_percent: u8,
) -> chonkfs_codec::Result<PackBytes> {
    let raw_len = u32::try_from(raw.len()).map_err(|_| CodecError::TooLarge)?;
    let encoded = chonkfs_codec::encode(codecs, raw, class, level)?;
    let transform = transforms.get(TransformId::NONE)?;
    let stored = transform.apply(encoded.bytes.clone())?;
    if stored.len() > MAX_PACK_STORED_LEN as usize || stored.is_empty() {
        return Err(CodecError::TooLarge);
    }
    if transform.undo(&stored, MAX_PACK_STORED_LEN as usize)? != encoded.bytes {
        return Err(CodecError::VerifyFailed);
    }
    let recovery = (recovery_percent > 0)
        .then(|| protect(&stored, recovery_percent))
        .transpose()?;
    Ok(PackBytes {
        codec: encoded.codec,
        transform: transform.id(),
        raw_len,
        stored,
        recovery,
    })
}

/// The parity a pack of `stored` bytes gets at `percent` (above 0).
pub(super) fn protect(stored: &[u8], percent: u8) -> chonkfs_codec::Result<Protection> {
    let len = u32::try_from(stored.len()).map_err(|_| CodecError::TooLarge)?;
    recovery::encode(stored, parity_shards(data_shards(len), percent))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn level_none_stores_raw_and_balanced_compresses() {
        let (c, t) = (CodecRegistry::builtin(), TransformRegistry::builtin());
        let raw = b"squeeze me ".repeat(1000);
        let none = encode_pack(&c, &t, &raw, Class::Text, Level::None, 0).unwrap();
        assert_eq!((none.codec, none.stored.len()), (CodecId::RAW, raw.len()));
        let balanced = encode_pack(&c, &t, &raw, Class::Text, Level::Balanced, 0).unwrap();
        assert_eq!(balanced.codec, CodecId::ZSTD);
        assert!(balanced.stored.len() < raw.len() / 10);
        assert_eq!(balanced.raw_len as usize, raw.len());
    }

    #[test]
    fn parity_comes_only_with_a_percentage() {
        let (c, t) = (CodecRegistry::builtin(), TransformRegistry::builtin());
        let raw = vec![7u8; 9000];
        let off = encode_pack(&c, &t, &raw, Class::Text, Level::None, 0).unwrap();
        assert!(off.recovery.is_none());
        let on = encode_pack(&c, &t, &raw, Class::Text, Level::None, 50).unwrap();
        let p = on.recovery.unwrap();
        // k = 3 blocks, m = ⌈3 × 50 / 100⌉ = 2.
        assert_eq!(p.parity.len(), 2 * 4096);
        assert_eq!(p.hashes.len(), 5);
    }
}
