//! Content-type detection: decides which codec is worth trying on a sample.
//!
//! Detection only steers effort (don't run xz on a JPEG; use the machine-code
//! filter on an arm64 binary). A wrong guess costs ratio or time, never
//! correctness: every compressed result is verified and falls back to raw.

use infer::MatcherType;

/// How much of a file detection looks at.
pub const SAMPLE_LEN: usize = 64 * 1024;

/// Samples shorter than this are too small for the compressibility probe: any
/// zstd frame's own overhead would make them look incompressible.
const PROBE_MIN_LEN: usize = 256;
/// A probe that saves less than this share of the sample marks it compressed.
const PROBE_MIN_SAVING_PERCENT: usize = 3;
/// A sample with more than this many control bytes per thousand isn't text.
const TEXT_MAX_CONTROL_PER_MILLE: usize = 5;

/// Instruction set of an executable, as far as the header says.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Arch {
    /// 64-bit ARM (the branch filter applies).
    Arm64,
    /// x86-64.
    X86_64,
    /// Anything else, or not readable from the header.
    Other,
}

/// What kind of bytes a sample holds, for choosing codecs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Class {
    /// Mostly printable UTF-8.
    Text,
    /// Machine code (Mach-O, ELF, PE, wasm).
    Executable(Arch),
    /// Already compressed or encoded (archives, images, audio, video, random).
    Compressed,
    /// Anything else.
    Binary,
}

/// Classifies the start of a file (only the first [`SAMPLE_LEN`] bytes count).
pub fn detect(sample: &[u8]) -> Class {
    let sample = sample.get(..SAMPLE_LEN).unwrap_or(sample);
    if let Some(arch) = executable_arch(sample) {
        return Class::Executable(arch);
    }
    if infer::get(sample).is_some_and(|t| is_compressed_type(t.matcher_type(), t.mime_type())) {
        return Class::Compressed;
    }
    if sample.len() >= PROBE_MIN_LEN && looks_incompressible(sample) {
        return Class::Compressed;
    }
    if looks_like_text(sample) {
        Class::Text
    } else {
        Class::Binary
    }
}

/// Types whose bytes are already entropy-coded. Uncompressed containers
/// (tar, bmp, wav) are left to the probe, which sees through them.
fn is_compressed_type(kind: MatcherType, mime: &str) -> bool {
    const UNCOMPRESSED: &[&str] = &[
        "image/bmp",
        "image/tiff",
        "image/vnd.adobe.photoshop",
        "image/x-icon",
        "image/vnd.microsoft.icon",
        "audio/x-wav",
        "audio/x-aiff",
        "audio/midi",
    ];
    const COMPRESSED_ARCHIVES: &[&str] = &[
        "application/zip",
        "application/epub+zip",
        "application/gzip",
        "application/x-bzip2",
        "application/x-7z-compressed",
        "application/x-xz",
        "application/zstd",
        "application/vnd.rar",
        "application/x-lzip",
        "application/x-compress",
        "application/x-lz4",
        "application/x-rpm",
    ];
    match kind {
        MatcherType::Image | MatcherType::Audio | MatcherType::Video => {
            !UNCOMPRESSED.contains(&mime)
        }
        MatcherType::Archive => COMPRESSED_ARCHIVES.contains(&mime),
        _ => false,
    }
}

/// zstd level 1 over the sample saves under 3 %: a stronger codec won't help.
fn looks_incompressible(sample: &[u8]) -> bool {
    match zstd::bulk::compress(sample, 1) {
        Ok(out) => out.len() * 100 > sample.len() * (100 - PROBE_MIN_SAVING_PERCENT),
        // A failed probe says nothing about the data: let the codecs try.
        Err(_) => false,
    }
}

/// UTF-8 (a character cut off at the end of the sample is fine) with
/// almost no control bytes besides tab, newline and carriage return.
fn looks_like_text(sample: &[u8]) -> bool {
    match std::str::from_utf8(sample) {
        Ok(_) => {}
        Err(e) if e.error_len().is_none() => {}
        Err(_) => return false,
    }
    let control = sample
        .iter()
        .filter(|&&b| b < 0x20 && !matches!(b, b'\t' | b'\n' | b'\r') || b == 0x7f)
        .count();
    control * 1000 <= sample.len() * TEXT_MAX_CONTROL_PER_MILLE
}

/// Machine-code formats, with the architecture where the header gives it cheaply.
fn executable_arch(buf: &[u8]) -> Option<Arch> {
    if infer::app::is_mach(buf) {
        return Some(mach_arch(buf));
    }
    if infer::app::is_elf(buf) {
        return Some(elf_arch(buf));
    }
    if infer::app::is_wasm(buf) {
        return Some(Arch::Other);
    }
    pe_arch(buf)
}

fn be32(buf: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(buf.get(at..at + 4)?.try_into().ok()?))
}

fn le32(buf: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(buf.get(at..at + 4)?.try_into().ok()?))
}

fn le16(buf: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(buf.get(at..at + 2)?.try_into().ok()?))
}

const CPU_TYPE_X86_64: u32 = 0x0100_0007;
const CPU_TYPE_ARM64: u32 = 0x0100_000c;

fn mach_cpu(cputype: u32) -> Arch {
    match cputype {
        CPU_TYPE_ARM64 => Arch::Arm64,
        CPU_TYPE_X86_64 => Arch::X86_64,
        _ => Arch::Other,
    }
}

/// Thin Mach-O: `cputype` follows the magic, in the file's byte order. Fat
/// (always big-endian): the list of slices; arm64 wins if any slice is arm64.
fn mach_arch(buf: &[u8]) -> Arch {
    match buf.get(..4) {
        Some([0xca, 0xfe, 0xba, 0xbe]) => {
            let count = be32(buf, 4).unwrap_or(0).min(32) as usize;
            let archs: Vec<Arch> = (0..count)
                .filter_map(|i| be32(buf, 8 + 20 * i))
                .map(mach_cpu)
                .collect();
            [Arch::Arm64, Arch::X86_64]
                .into_iter()
                .find(|a| archs.contains(a))
                .unwrap_or(Arch::Other)
        }
        Some([_, 0xfa, 0xed, 0xfe]) => le32(buf, 4).map_or(Arch::Other, mach_cpu),
        Some([0xfe, 0xed, 0xfa, _]) => be32(buf, 4).map_or(Arch::Other, mach_cpu),
        _ => Arch::Other,
    }
}

/// `e_machine` follows the identification bytes; byte 5 gives the byte order.
fn elf_arch(buf: &[u8]) -> Arch {
    const EM_X86_64: u16 = 0x3e;
    const EM_AARCH64: u16 = 0xb7;
    let machine = match buf.get(5) {
        Some(1) => le16(buf, 18),
        Some(2) => buf
            .get(18..20)
            .and_then(|b| b.try_into().ok())
            .map(u16::from_be_bytes),
        _ => None,
    };
    match machine {
        Some(EM_AARCH64) => Arch::Arm64,
        Some(EM_X86_64) => Arch::X86_64,
        _ => Arch::Other,
    }
}

/// PE: `MZ`, then at the offset stored at 0x3c the signature `PE\0\0` and the
/// machine type. Needs the whole header inside the sample, else not an executable.
fn pe_arch(buf: &[u8]) -> Option<Arch> {
    const IMAGE_FILE_MACHINE_AMD64: u16 = 0x8664;
    const IMAGE_FILE_MACHINE_ARM64: u16 = 0xaa64;
    if !infer::app::is_exe(buf) {
        return None;
    }
    let pe = usize::try_from(le32(buf, 0x3c)?).ok()?;
    if buf.get(pe..pe.checked_add(4)?)? != b"PE\0\0" {
        return None;
    }
    Some(match le16(buf, pe + 4)? {
        IMAGE_FILE_MACHINE_ARM64 => Arch::Arm64,
        IMAGE_FILE_MACHINE_AMD64 => Arch::X86_64,
        _ => Arch::Other,
    })
}
