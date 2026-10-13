//! Codec 2: one xz stream (LZMA2, optional ARM64 branch filter).

use chonkfs_format::{CodecId, Level, MAX_PACK_RAW_LEN, MAX_XZ_DECODER_MEMORY};
use liblzma::stream::{Action, Check, Filters, LzmaOptions, Status, Stream};

use crate::codec::Codec;
use crate::detect::{Arch, Class};
use crate::error::{CodecError, Result};

const PRESET: u32 = 9;
const MIN_DICT: usize = 4096;
/// The largest dictionary a writer uses. Keeps the decoder's memory a small
/// multiple of this, far under [`MAX_XZ_DECODER_MEMORY`].
const MAX_DICT: usize = 1 << 20;

/// xz (liblzma, statically bundled).
#[derive(Debug, Clone, Copy)]
pub struct Xz;

impl Codec for Xz {
    fn id(&self) -> CodecId {
        CodecId::XZ
    }

    fn name(&self) -> &'static str {
        "xz"
    }

    /// Only at level `max` and never for already-compressed data: it is the
    /// slow, strong choice.
    fn score(&self, class: Class, level: Level) -> Option<u8> {
        match (class, level) {
            (Class::Compressed, _) => None,
            (_, Level::Max) => Some(60),
            _ => None,
        }
    }

    fn compress(&self, raw: &[u8], _level: Level, class: Class) -> Result<Vec<u8>> {
        if raw.len() > MAX_PACK_RAW_LEN as usize {
            return Err(CodecError::TooLarge);
        }
        let err = |e: liblzma::stream::Error| CodecError::Compress(e.to_string());
        // The dictionary only needs to cover the input; a larger one costs
        // decoder memory for nothing.
        let dict = raw.len().next_power_of_two().clamp(MIN_DICT, MAX_DICT);
        let mut options = LzmaOptions::new_preset(PRESET).map_err(err)?;
        // `dict` is at most 1 MiB, so the cast can't truncate.
        options.dict_size(dict as u32);
        let mut filters = Filters::new();
        if class == Class::Executable(Arch::Arm64) {
            filters.arm64();
        }
        filters.lzma2(&options);
        let mut stream = Stream::new_stream_encoder(&filters, Check::None).map_err(err)?;

        let mut out = Vec::with_capacity(raw.len() / 2 + 128);
        loop {
            let consumed = usize::try_from(stream.total_in()).unwrap_or(raw.len());
            let status = stream
                .process_vec(raw.get(consumed..).unwrap_or(&[]), &mut out, Action::Finish)
                .map_err(err)?;
            match status {
                Status::StreamEnd => return Ok(out),
                _ => out.reserve(out.capacity().max(4096)),
            }
        }
    }

    /// Decodes with a 4 MiB memory limit (so a stream asking for a bigger
    /// dictionary is refused) into a buffer of `raw_len + 1` bytes (so output
    /// past `raw_len` is detected without being kept), and requires the stream
    /// to end exactly at the end of `stored`.
    fn decompress(&self, stored: &[u8], raw_len: usize) -> Result<Vec<u8>> {
        if raw_len > MAX_PACK_RAW_LEN as usize {
            return Err(CodecError::TooLarge);
        }
        let corrupt = |what: String| CodecError::Corrupt(what);
        let mut stream = Stream::new_stream_decoder(MAX_XZ_DECODER_MEMORY, 0)
            .map_err(|e| corrupt(e.to_string()))?;
        let mut out = vec![0u8; raw_len + 1];
        loop {
            let (done_in, done_out) = progress(&stream);
            let status = stream
                .process(
                    stored.get(done_in..).unwrap_or(&[]),
                    out.get_mut(done_out..).unwrap_or(&mut []),
                    Action::Run,
                )
                .map_err(|e| corrupt(e.to_string()))?;
            let (now_in, now_out) = progress(&stream);
            if status == Status::StreamEnd {
                if now_out != raw_len {
                    return Err(corrupt(format!(
                        "xz stream decodes to {now_out} bytes, expected {raw_len}"
                    )));
                }
                if now_in != stored.len() {
                    return Err(corrupt(format!(
                        "{} bytes after the end of the xz stream",
                        stored.len() - now_in
                    )));
                }
                out.truncate(raw_len);
                return Ok(out);
            }
            if now_out > raw_len {
                return Err(corrupt(format!(
                    "xz stream decodes to more than {raw_len} bytes"
                )));
            }
            if (now_in, now_out) == (done_in, done_out) {
                return Err(corrupt("xz stream is truncated".to_owned()));
            }
        }
    }
}

fn progress(stream: &Stream) -> (usize, usize) {
    (
        usize::try_from(stream.total_in()).unwrap_or(usize::MAX),
        usize::try_from(stream.total_out()).unwrap_or(usize::MAX),
    )
}
