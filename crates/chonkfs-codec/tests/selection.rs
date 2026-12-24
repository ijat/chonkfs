//! The policy, the transform stage, the registries and type detection.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::sync::Arc;

use chonkfs_codec::{
    Arch, Class, Codec, CodecError, CodecRegistry, Identity, Transform, TransformRegistry, Xz,
    Zstd, detect, encode,
};
use chonkfs_format::{CodecId, Level, TransformId};
use common::{CODECS, SIZES, inputs, noise, registry, text, zeros};

/// A codec that is always preferred, always the smallest, and always lies: its
/// one-byte output "decodes" to a run of ones. `encode` must catch it on any
/// input that isn't ones.
struct Liar;

impl Codec for Liar {
    fn id(&self) -> CodecId {
        CodecId(100)
    }
    fn name(&self) -> &'static str {
        "liar"
    }
    fn score(&self, _: Class, _: Level) -> Option<u8> {
        Some(255)
    }
    fn compress(&self, _: &[u8], _: Level, _: Class) -> chonkfs_codec::Result<Vec<u8>> {
        Ok(vec![1])
    }
    fn decompress(&self, _: &[u8], raw_len: usize) -> chonkfs_codec::Result<Vec<u8>> {
        Ok(vec![1; raw_len])
    }
}

/// XORs every byte: the stand-in for encryption in the transform tests.
struct Xor(u8);

impl Transform for Xor {
    fn id(&self) -> TransformId {
        TransformId(77)
    }
    fn apply(&self, data: Vec<u8>) -> chonkfs_codec::Result<Vec<u8>> {
        Ok(data.into_iter().map(|b| b ^ self.0).collect())
    }
    fn undo(&self, stored: &[u8], max_len: usize) -> chonkfs_codec::Result<Vec<u8>> {
        if stored.len() > max_len {
            return Err(CodecError::TooLarge);
        }
        Ok(stored.iter().map(|b| b ^ self.0).collect())
    }
    fn overhead(&self) -> usize {
        0
    }
}

const LEVELS: [Level; 3] = [Level::None, Level::Balanced, Level::Max];

#[test]
fn encode_round_trips_and_never_grows_the_input() {
    let reg = registry();
    for level in LEVELS {
        for len in SIZES {
            for (shape, data) in inputs(len) {
                for class in [Class::Text, Class::Binary, Class::Compressed] {
                    let e = encode(&reg, &data, class, level).unwrap();
                    let back = reg
                        .get(e.codec)
                        .unwrap()
                        .decompress(&e.bytes, data.len())
                        .unwrap();
                    assert_eq!(back, data, "{level:?} {shape} {len} {class:?}");
                    assert!(
                        e.bytes.len() <= data.len(),
                        "{level:?} {shape} {len} {class:?}: {} > {}",
                        e.bytes.len(),
                        data.len()
                    );
                }
            }
        }
    }
}

#[test]
fn level_none_and_incompressible_data_are_stored_raw() {
    let reg = registry();
    let data = text(10_000);
    let e = encode(&reg, &data, Class::Text, Level::None).unwrap();
    assert_eq!((e.codec, e.bytes.as_slice()), (CodecId::RAW, &data[..]));
    let noisy = noise(10_000, 5);
    for level in LEVELS {
        let e = encode(&reg, &noisy, Class::Binary, level).unwrap();
        assert_eq!(e.codec, CodecId::RAW, "{level:?}");
        assert_eq!(e.bytes, noisy);
    }
    // Class::Compressed never even tries.
    let e = encode(&reg, &data, Class::Compressed, Level::Max).unwrap();
    assert_eq!(e.codec, CodecId::RAW);
}

#[test]
fn balanced_uses_zstd() {
    let e = encode(&registry(), &text(10_000), Class::Text, Level::Balanced).unwrap();
    assert_eq!(e.codec, CodecId::ZSTD);
    assert_eq!(
        e.bytes,
        Zstd.compress(&text(10_000), Level::Balanced, Class::Text)
            .unwrap()
    );
}

#[test]
fn max_keeps_the_smaller_of_zstd_and_xz() {
    let reg = registry();
    let structured: Vec<u8> = (0..200_000u32)
        .flat_map(|i| (i.wrapping_mul(2_654_435_761) >> 20).to_le_bytes())
        .collect();
    for data in [text(300_000), structured] {
        let z = Zstd.compress(&data, Level::Max, Class::Binary).unwrap();
        let x = Xz.compress(&data, Level::Max, Class::Binary).unwrap();
        let e = encode(&reg, &data, Class::Binary, Level::Max).unwrap();
        assert_eq!(e.bytes.len(), z.len().min(x.len()).min(data.len()));
        let want = if x.len() < z.len() {
            CodecId::XZ
        } else {
            CodecId::ZSTD
        };
        assert_eq!(e.codec, want);
    }
}

#[test]
fn a_codec_that_corrupts_its_output_is_caught() {
    let reg = CodecRegistry::builtin().with(Arc::new(Liar));
    for level in LEVELS.into_iter().filter(|l| *l != Level::None) {
        // Compressible input, so the liar's output is chosen over raw.
        assert_eq!(
            encode(&reg, &zeros(4096), Class::Binary, level),
            Err(CodecError::VerifyFailed),
            "{level:?}"
        );
    }
    // Without it registered the same input is fine.
    assert!(encode(&registry(), &zeros(4096), Class::Binary, Level::Max).is_ok());
}

#[test]
fn registries_find_by_id_and_refuse_unknown_ids() {
    let reg = registry();
    for (id, name) in CODECS {
        let c = reg.get(id).unwrap();
        assert_eq!((c.id(), c.name()), (id, name));
    }
    assert!(matches!(
        reg.get(CodecId(3)),
        Err(CodecError::UnknownCodec(3))
    ));
    assert!(matches!(
        reg.get(CodecId(u16::MAX)),
        Err(CodecError::UnknownCodec(u16::MAX))
    ));
    let transforms = TransformRegistry::builtin();
    assert_eq!(
        transforms.get(TransformId::NONE).unwrap().id(),
        TransformId::NONE
    );
    // Sealing belongs to encrypted images only.
    assert!(matches!(
        transforms.get(TransformId::SEALED),
        Err(CodecError::WrongTransform(1))
    ));
    assert!(matches!(
        transforms.get(TransformId(2)),
        Err(CodecError::UnknownTransform(2))
    ));
}

#[test]
fn with_replaces_an_entry_with_the_same_id() {
    struct Shadow;
    impl Codec for Shadow {
        fn id(&self) -> CodecId {
            CodecId::ZSTD
        }
        fn name(&self) -> &'static str {
            "shadow"
        }
        fn score(&self, _: Class, _: Level) -> Option<u8> {
            None
        }
        fn compress(&self, _: &[u8], _: Level, _: Class) -> chonkfs_codec::Result<Vec<u8>> {
            Err(CodecError::TooLarge)
        }
        fn decompress(&self, _: &[u8], _: usize) -> chonkfs_codec::Result<Vec<u8>> {
            Err(CodecError::TooLarge)
        }
    }
    let reg = CodecRegistry::builtin().with(Arc::new(Shadow));
    assert_eq!(reg.get(CodecId::ZSTD).unwrap().name(), "shadow");
    assert_eq!(reg.ranked(Class::Text, Level::Balanced).len(), 1);
}

#[test]
fn identity_transform_is_the_identity_and_bounded() {
    let t = Identity;
    assert_eq!(t.overhead(), 0);
    assert_eq!(t.apply(vec![1, 2, 3]).unwrap(), vec![1, 2, 3]);
    assert_eq!(t.undo(&[1, 2, 3], 3).unwrap(), vec![1, 2, 3]);
    assert_eq!(t.undo(&[1, 2, 3], 2), Err(CodecError::TooLarge));
}

/// The transform stage knows nothing about codecs: `undo(apply(compress(x)))`
/// then decompress returns `x` for every codec.
#[test]
fn a_transform_composes_with_every_codec() {
    let transforms = TransformRegistry::builtin().with(Arc::new(Xor(0x5a)));
    let xor = transforms.get(TransformId(77)).unwrap();
    for (id, name) in CODECS {
        let c = registry();
        let c = c.get(id).unwrap();
        for len in [1usize, 4096, 100_000] {
            for (shape, data) in inputs(len) {
                let compressed = c.compress(&data, Level::Max, Class::Binary).unwrap();
                let stored = xor.apply(compressed.clone()).unwrap();
                assert!(stored.len() <= compressed.len() + xor.overhead());
                let undone = xor.undo(&stored, compressed.len()).unwrap();
                assert_eq!(undone, compressed, "{name} {shape} {len}");
                assert_eq!(c.decompress(&undone, data.len()).unwrap(), data);
                // The bound is enforced: one byte short is refused.
                assert_eq!(
                    xor.undo(&stored, stored.len() - 1),
                    Err(CodecError::TooLarge)
                );
            }
        }
    }
    // The built-in registry alone has no XOR.
    assert!(TransformRegistry::builtin().get(TransformId(77)).is_err());
}

fn padded(head: &[u8], len: usize) -> Vec<u8> {
    let mut v = head.to_vec();
    v.resize(len, 0);
    v
}

fn mach_thin(cputype: u32) -> Vec<u8> {
    let mut v = vec![0xcf, 0xfa, 0xed, 0xfe];
    v.extend_from_slice(&cputype.to_le_bytes());
    padded(&v, 4096)
}

fn mach_fat(cputypes: &[u32]) -> Vec<u8> {
    let mut v = vec![0xca, 0xfe, 0xba, 0xbe];
    v.extend_from_slice(&(cputypes.len() as u32).to_be_bytes());
    for cpu in cputypes {
        v.extend_from_slice(&cpu.to_be_bytes());
        v.extend_from_slice(&[0; 16]);
    }
    padded(&v, 4096)
}

fn elf(machine: u16) -> Vec<u8> {
    let mut v = vec![0x7f, b'E', b'L', b'F', 2, 1, 1, 0];
    v.resize(18, 0);
    v.extend_from_slice(&machine.to_le_bytes());
    padded(&v, 4096)
}

fn pe(machine: u16) -> Vec<u8> {
    let mut v = padded(b"MZ", 0x40);
    v[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
    v.resize(0x80, 0);
    v.extend_from_slice(b"PE\0\0");
    v.extend_from_slice(&machine.to_le_bytes());
    padded(&v, 4096)
}

const ARM64: u32 = 0x0100_000c;
const X86_64: u32 = 0x0100_0007;

#[test]
fn executables_are_found_by_magic_with_their_architecture() {
    assert_eq!(detect(&mach_thin(ARM64)), Class::Executable(Arch::Arm64));
    assert_eq!(detect(&mach_thin(X86_64)), Class::Executable(Arch::X86_64));
    assert_eq!(detect(&mach_thin(7)), Class::Executable(Arch::Other));
    assert_eq!(
        detect(&mach_fat(&[X86_64, ARM64])),
        Class::Executable(Arch::Arm64)
    );
    assert_eq!(
        detect(&mach_fat(&[X86_64])),
        Class::Executable(Arch::X86_64)
    );
    assert_eq!(detect(&mach_fat(&[7, 18])), Class::Executable(Arch::Other));
    assert_eq!(detect(&elf(0xb7)), Class::Executable(Arch::Arm64));
    assert_eq!(detect(&elf(0x3e)), Class::Executable(Arch::X86_64));
    assert_eq!(detect(&elf(0x28)), Class::Executable(Arch::Other));
    assert_eq!(detect(&pe(0xaa64)), Class::Executable(Arch::Arm64));
    assert_eq!(detect(&pe(0x8664)), Class::Executable(Arch::X86_64));
    assert_eq!(
        detect(&padded(b"\0asm\x01\0\0\0", 200)),
        Class::Executable(Arch::Other)
    );
    // A truncated header is still an executable; the architecture is just unknown.
    assert_eq!(
        detect(&[0xcf, 0xfa, 0xed, 0xfe]),
        Class::Executable(Arch::Other)
    );
}

#[test]
fn lookalikes_are_not_executables() {
    // A Java class file shares the fat Mach-O magic; its version is above 45.
    let class = padded(&[0xca, 0xfe, 0xba, 0xbe, 0, 0, 0, 52], 4096);
    assert!(!matches!(detect(&class), Class::Executable(_)));
    // "MZ" text without a PE header.
    assert_eq!(detect(b"MZ is a two letter abbreviation"), Class::Text);
    let mut stub = padded(b"MZ", 4096);
    stub[0x3c..0x40].copy_from_slice(&0x10_000u32.to_le_bytes());
    assert!(!matches!(detect(&stub), Class::Executable(_)));
}

#[test]
fn compressed_formats_are_recognised() {
    let png = padded(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a], 4096);
    let jpeg = padded(
        &[0xff, 0xd8, 0xff, 0xe0, 0, 0x10, b'J', b'F', b'I', b'F'],
        4096,
    );
    let zip = padded(b"PK\x03\x04", 4096);
    let gzip = padded(&[0x1f, 0x8b, 0x08], 4096);
    let zstd = padded(&[0x28, 0xb5, 0x2f, 0xfd], 4096);
    let xz = padded(&[0xfd, b'7', b'z', b'X', b'Z', 0], 4096);
    for (name, sample) in [
        ("png", png),
        ("jpeg", jpeg),
        ("zip", zip),
        ("gzip", gzip),
        ("zstd", zstd),
        ("xz", xz),
    ] {
        assert_eq!(detect(&sample), Class::Compressed, "{name}");
    }
}

#[test]
fn real_compressed_streams_are_recognised_without_magic() {
    for level in [1, 19] {
        let frame = zstd::bulk::compress(&text(100_000), level).unwrap();
        assert_eq!(detect(&frame), Class::Compressed);
    }
    assert_eq!(detect(&noise(4096, 1)), Class::Compressed);
    assert_eq!(detect(&noise(70_000, 2)), Class::Compressed);
}

#[test]
fn text_and_binary_are_told_apart() {
    let json = br#"{"name": "chonkfs", "files": [1, 2, 3], "nested": {"ok": true}}"#.repeat(40);
    assert_eq!(detect(&json), Class::Text);
    assert_eq!(detect(&text(5000)), Class::Text);
    assert_eq!(
        detect("h\u{e9}llo w\u{f6}rld, caf\u{e9}\n".repeat(50).as_bytes()),
        Class::Text
    );
    // A multi-byte character cut off by the end of the sample is still text.
    let mut cut = "caf\u{e9}".repeat(100).into_bytes();
    cut.pop();
    assert_eq!(detect(&cut), Class::Text);
    assert_eq!(detect(&zeros(4096)), Class::Binary);
    assert_eq!(detect(&[0x80; 100]), Class::Binary);
    assert_eq!(
        detect(&padded(b"\x01\x02\x03 sparse table", 300)),
        Class::Binary
    );
    // Empty input is harmless.
    assert_eq!(detect(&[]), Class::Text);
}

#[test]
fn only_the_first_sample_counts() {
    let mut data = text(chonkfs_codec::SAMPLE_LEN);
    data.extend_from_slice(&noise(200_000, 9));
    assert_eq!(detect(&data), Class::Text);
}

#[test]
fn detection_never_panics_on_arbitrary_bytes() {
    for seed in 0..200u64 {
        let len = (seed * 37 % 700) as usize;
        let _ = detect(&noise(len, seed));
        let mut headed = noise(len, seed);
        for magic in [
            &[0xcf, 0xfa, 0xed, 0xfe][..],
            &[0xca, 0xfe, 0xba, 0xbe],
            b"\x7fELF",
            b"MZ",
        ] {
            if headed.len() >= magic.len() {
                headed[..magic.len()].copy_from_slice(magic);
            }
            let _ = detect(&headed);
        }
    }
}
