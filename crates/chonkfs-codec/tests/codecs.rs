//! Round trips and the decoder's refusals, for every codec.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use chonkfs_codec::{Arch, Class, Codec, CodecError, Xz, Zstd};
use chonkfs_format::{CodecId, Level, MAX_PACK_RAW_LEN, MAX_XZ_DECODER_MEMORY};
use common::{CODECS, SIZES, inputs, noise, registry, text};
use liblzma::stream::{Action, Check, Filters, LzmaOptions, Status, Stream};
use proptest::prelude::*;

fn codec(id: CodecId) -> &'static dyn Codec {
    match id {
        CodecId::RAW => &chonkfs_codec::Raw,
        CodecId::ZSTD => &Zstd,
        _ => &Xz,
    }
}

fn is_corrupt<T: std::fmt::Debug>(r: chonkfs_codec::Result<T>) -> bool {
    matches!(r, Err(CodecError::Corrupt(_)))
}

/// Encodes `data` as an xz stream with explicit LZMA options and no BCJ filter.
fn xz_with(options: &LzmaOptions, data: &[u8]) -> Vec<u8> {
    let mut filters = Filters::new();
    filters.lzma2(options);
    let mut stream = Stream::new_stream_encoder(&filters, Check::None).expect("encoder");
    let mut out = Vec::with_capacity(data.len() + 4096);
    loop {
        let done = stream.total_in() as usize;
        match stream
            .process_vec(&data[done..], &mut out, Action::Finish)
            .expect("encode")
        {
            Status::StreamEnd => return out,
            _ => out.reserve(4096),
        }
    }
}

/// The smallest liblzma memory limit under which `stored` decodes, found by
/// bisection (the public API has no memusage call for a decoder).
fn min_decoder_memory(stored: &[u8], raw_len: usize) -> u64 {
    let decodes_with = |limit: u64| -> bool {
        let mut stream = Stream::new_stream_decoder(limit, 0).unwrap();
        let mut out = vec![0u8; raw_len + 1];
        matches!(
            stream.process(stored, &mut out, Action::Run),
            Ok(Status::StreamEnd)
        )
    };
    assert!(
        decodes_with(MAX_XZ_DECODER_MEMORY),
        "needs more than the limit"
    );
    let (mut low, mut high) = (0u64, MAX_XZ_DECODER_MEMORY);
    while high - low > 1 {
        let mid = (low + high) / 2;
        if decodes_with(mid) {
            high = mid;
        } else {
            low = mid;
        }
    }
    assert!(decodes_with(high) && !decodes_with(high - 1));
    high
}

#[test]
fn every_codec_round_trips_every_shape_and_size() {
    for (id, name) in CODECS {
        for len in SIZES {
            for (shape, data) in inputs(len) {
                let c = codec(id);
                let stored = c
                    .compress(&data, Level::Max, Class::Binary)
                    .unwrap_or_else(|e| panic!("{name} {shape} {len}: {e}"));
                let back = c
                    .decompress(&stored, data.len())
                    .unwrap_or_else(|e| panic!("{name} {shape} {len}: {e}"));
                assert_eq!(back, data, "{name} {shape} {len}");
            }
        }
    }
}

#[test]
fn codec_ids_match_the_format() {
    assert_eq!(chonkfs_codec::Raw.id(), CodecId::RAW);
    assert_eq!(Zstd.id(), CodecId::ZSTD);
    assert_eq!(Xz.id(), CodecId::XZ);
}

#[test]
fn zstd_frames_record_the_content_size() {
    let data = text(5000);
    let frame = Zstd.compress(&data, Level::Max, Class::Text).unwrap();
    assert_eq!(
        zstd::zstd_safe::get_frame_content_size(&frame).unwrap(),
        Some(5000)
    );
}

/// The fast level (metadata blocks) makes one frame with the content size,
/// deterministically, that the ordinary zstd decoder reads back.
#[test]
fn zstd_fast_frames_round_trip_deterministically() {
    let data = text(16384);
    let frame = Zstd.compress_fast(&data).unwrap();
    assert_eq!(frame, Zstd.compress_fast(&data).unwrap());
    assert!(frame.len() < data.len());
    assert_eq!(
        zstd::zstd_safe::get_frame_content_size(&frame).unwrap(),
        Some(16384)
    );
    assert_eq!(Zstd.decompress(&frame, data.len()).unwrap(), data);
    assert!(matches!(
        Zstd.compress_fast(&vec![0; MAX_PACK_RAW_LEN as usize + 1]),
        Err(CodecError::TooLarge)
    ));
}

/// Every codec refuses a length above the pack limit before allocating for it.
#[test]
fn oversized_lengths_are_refused_up_front() {
    let over = MAX_PACK_RAW_LEN as usize + 1;
    for (id, name) in CODECS {
        let c = codec(id);
        assert_eq!(
            c.decompress(&[1, 2, 3], over),
            Err(CodecError::TooLarge),
            "{name}"
        );
        assert_eq!(
            c.decompress(&[], usize::MAX),
            Err(CodecError::TooLarge),
            "{name}"
        );
        assert_eq!(
            c.compress(&vec![0; over], Level::Max, Class::Binary),
            Err(CodecError::TooLarge),
            "{name}"
        );
    }
}

/// (a) and (f): a stream that decodes to a different length than claimed.
#[test]
fn a_length_that_is_not_exact_is_refused() {
    let data = text(2000);
    for (id, name) in CODECS {
        let c = codec(id);
        let stored = c.compress(&data, Level::Max, Class::Text).unwrap();
        for wrong in [0, 1, 1999, 2001, 4000] {
            assert!(
                is_corrupt(c.decompress(&stored, wrong)),
                "{name}: claimed {wrong}"
            );
        }
        assert_eq!(c.decompress(&stored, 2000).unwrap(), data, "{name}");
    }
}

/// (b): a zstd frame with no content size that expands far past `raw_len`
/// fails without allocating what the frame claims.
#[test]
fn a_zstd_bomb_without_a_content_size_is_refused() {
    let zeros = vec![0u8; 64 << 20];
    let bomb = zstd::stream::encode_all(&zeros[..], 1).unwrap();
    assert!(
        bomb.len() < 100_000,
        "the bomb should be tiny, was {}",
        bomb.len()
    );
    assert_eq!(
        zstd::zstd_safe::get_frame_content_size(&bomb).unwrap(),
        None,
        "streaming encoders leave the size out"
    );
    for raw_len in [1, 4096, MAX_PACK_RAW_LEN as usize] {
        assert!(is_corrupt(Zstd.decompress(&bomb, raw_len)), "{raw_len}");
    }
}

/// (b) for xz: a stream that expands past `raw_len` is cut off at `raw_len + 1`.
#[test]
fn an_xz_bomb_is_refused() {
    let zeros = vec![0u8; 16 << 20];
    let mut options = LzmaOptions::new_preset(1).unwrap();
    options.dict_size(1 << 20);
    let bomb = xz_with(&options, &zeros);
    assert!(
        bomb.len() < 100_000,
        "the bomb should be tiny, was {}",
        bomb.len()
    );
    for raw_len in [1, 4096, MAX_PACK_RAW_LEN as usize] {
        assert!(is_corrupt(Xz.decompress(&bomb, raw_len)), "{raw_len}");
    }
}

/// (c): truncated input, at every length, for every codec.
#[test]
fn truncated_input_is_refused() {
    let data = text(3000);
    for (id, name) in CODECS {
        let c = codec(id);
        let stored = c.compress(&data, Level::Max, Class::Text).unwrap();
        for len in 0..stored.len() {
            assert!(
                is_corrupt(c.decompress(&stored[..len], data.len())),
                "{name}: cut to {len} of {}",
                stored.len()
            );
        }
    }
}

/// (d): bytes after the end of the stream, for every codec.
#[test]
fn trailing_garbage_is_refused() {
    let data = text(3000);
    for (id, name) in CODECS {
        let c = codec(id);
        let mut stored = c.compress(&data, Level::Max, Class::Text).unwrap();
        for extra in [&[0u8][..], b"garbage after the stream"] {
            let at = stored.len();
            stored.extend_from_slice(extra);
            assert!(
                is_corrupt(c.decompress(&stored, data.len())),
                "{name}: +{} bytes",
                extra.len()
            );
            stored.truncate(at);
        }
    }
}

/// (e): an xz stream asking for more decoder memory than the format allows.
#[test]
fn an_xz_stream_with_a_huge_dictionary_is_refused() {
    let data = text(1000);
    for dict in [8u32 << 20, 64 << 20] {
        let mut options = LzmaOptions::new_preset(0).unwrap();
        options.dict_size(dict);
        let stream = xz_with(&options, &data);
        // Refused for its memory, not for some other defect of the stream.
        match Xz.decompress(&stream, data.len()) {
            Err(CodecError::Corrupt(why)) => {
                assert!(why.contains("memory"), "dictionary {dict}: {why}")
            }
            other => panic!("dictionary {dict}: {other:?}"),
        }
    }
    // The same data through the real writer is fine.
    let ok = Xz.compress(&data, Level::Max, Class::Text).unwrap();
    assert_eq!(Xz.decompress(&ok, data.len()).unwrap(), data);
}

/// (g): a raw pack whose length differs from `raw_len`.
#[test]
fn a_raw_pack_must_match_its_length() {
    let raw = chonkfs_codec::Raw;
    assert!(is_corrupt(raw.decompress(&[1, 2, 3], 2)));
    assert!(is_corrupt(raw.decompress(&[1, 2, 3], 4)));
    assert_eq!(raw.decompress(&[1, 2, 3], 3).unwrap(), vec![1, 2, 3]);
}

/// A3: what a valid writer stream needs from the decoder, found by bisecting
/// liblzma's memory limit (the public API has no memusage call for a decoder).
/// The worst writer stream is the largest dictionary with the ARM64 filter.
#[test]
fn xz_decoder_memory_stays_far_below_the_format_limit() {
    let mut code = Vec::new();
    for i in 0..(1 << 18) as u32 {
        code.extend_from_slice(
            &(0x9400_0000 | (100_000u32.wrapping_sub(i) & 0x03ff_ffff)).to_le_bytes(),
        );
    }
    assert_eq!(code.len(), 1 << 20);
    let stored = Xz
        .compress(&code, Level::Max, Class::Executable(Arch::Arm64))
        .unwrap();
    assert_eq!(Xz.decompress(&stored, code.len()).unwrap(), code);

    let high = min_decoder_memory(&stored, code.len());
    eprintln!("xz decoder memory for a 1 MiB dictionary + ARM64 filter: {high} bytes");
    assert!(
        high <= MAX_XZ_DECODER_MEMORY / 2,
        "needs {high} bytes, more than half of {MAX_XZ_DECODER_MEMORY}"
    );
}

#[test]
fn the_arm64_filter_helps_arm64_code_and_changes_nothing_else() {
    let mut code = Vec::new();
    for i in 0..(1 << 14) as u32 {
        code.extend_from_slice(
            &(0x9400_0000 | (100_000u32.wrapping_sub(i) & 0x03ff_ffff)).to_le_bytes(),
        );
    }
    let plain = Xz.compress(&code, Level::Max, Class::Binary).unwrap();
    let filtered = Xz
        .compress(&code, Level::Max, Class::Executable(Arch::Arm64))
        .unwrap();
    assert!(
        filtered.len() * 2 < plain.len(),
        "filtered {} vs plain {}",
        filtered.len(),
        plain.len()
    );
    // Both decode with the one decoder: the chain is in the stream.
    assert_eq!(Xz.decompress(&filtered, code.len()).unwrap(), code);
    assert_eq!(Xz.decompress(&plain, code.len()).unwrap(), code);
    // Other executables get the plain chain.
    let x86 = Xz
        .compress(&code, Level::Max, Class::Executable(Arch::X86_64))
        .unwrap();
    assert_eq!(x86, plain);
}

#[test]
fn xz_dictionary_follows_the_input_size() {
    // A tiny input must not cost the decoder a megabyte of dictionary.
    let tiny = Xz.compress(b"x", Level::Max, Class::Binary).unwrap();
    let need = min_decoder_memory(&tiny, 1);
    eprintln!("xz decoder memory for a 1 byte pack: {need} bytes");
    assert!(need < 256 << 10, "needs {need} bytes");
}

#[test]
fn scores_follow_class_and_level() {
    let reg = registry();
    let ids =
        |class, level| -> Vec<u16> { reg.ranked(class, level).iter().map(|c| c.id().0).collect() };
    assert_eq!(ids(Class::Text, Level::None), vec![0]);
    assert_eq!(ids(Class::Text, Level::Balanced), vec![1, 0]);
    assert_eq!(ids(Class::Text, Level::Max), vec![2, 1, 0]);
    for level in [Level::None, Level::Balanced, Level::Max] {
        assert_eq!(ids(Class::Compressed, level), vec![0], "{level:?}");
    }
    assert_eq!(
        ids(Class::Executable(Arch::Arm64), Level::Max),
        vec![2, 1, 0]
    );
}

proptest! {
    /// Arbitrary bytes never panic any decoder, and success means exact length.
    #[test]
    fn decoders_survive_arbitrary_input(
        stored in proptest::collection::vec(any::<u8>(), 0..300),
        raw_len in 0usize..2000,
    ) {
        for (id, _) in CODECS {
            if let Ok(out) = codec(id).decompress(&stored, raw_len) {
                prop_assert_eq!(out.len(), raw_len);
            }
        }
    }

    /// Flipping any byte of a valid stream never yields a wrong-length result.
    #[test]
    fn corrupted_streams_never_decode_to_the_wrong_length(
        at in any::<prop::sample::Index>(),
        flip in 1u8..=255,
    ) {
        let data = noise(600, 3).iter().map(|b| b % 7).collect::<Vec<_>>();
        for (id, _) in CODECS {
            let mut stored = codec(id).compress(&data, Level::Max, Class::Binary).unwrap();
            let i = at.index(stored.len());
            stored[i] ^= flip;
            if let Ok(out) = codec(id).decompress(&stored, data.len()) {
                prop_assert_eq!(out.len(), data.len());
            }
        }
    }
}
