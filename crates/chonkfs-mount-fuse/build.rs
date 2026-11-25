//! Finds libfuse3 and compiles the C shim against it, or falls back to a stub.
//!
//! - Found (macOS: macFUSE; Linux: libfuse3 >= 3.17): compiles
//!   `csrc/chonkfs_fuse.c`, links `fuse3` and sets `cfg(chonkfs_fuse)`.
//! - Windows: nothing is probed and nothing is printed; the crate is empty
//!   there (`lib.rs`), and `CHONKFS_REQUIRE_FUSE=1` is a build error, since
//!   the Windows mount is a later milestone (M6).
//! - Not found, or another OS: no C at all; the crate builds a stub whose
//!   backend reports `MountError::Unavailable`, so CI runners without libfuse
//!   stay green. `CHONKFS_REQUIRE_FUSE=1` turns this into a build error
//!   (local gates).
//!
//! Where libfuse3 is looked for:
//! - `CHONKFS_FUSE_INCLUDE` (directory with `fuse_lowlevel.h`) and
//!   `CHONKFS_FUSE_LIB` (directory with `libfuse3.dylib` / `libfuse3.so`),
//!   when `CHONKFS_FUSE_INCLUDE` is set; a directory without the header gives
//!   the stub.
//! - Otherwise on macOS, macFUSE's install locations; on Linux, `pkg-config`
//!   (`fuse3`, at least [`LINUX_MIN_VERSION`]: the 3.17 calls the shim uses).

use std::env;
use std::path::PathBuf;

const DEFAULT_INCLUDE: &str = "/usr/local/include/fuse3";
const DEFAULT_LIB: &str = "/usr/local/lib";
/// Oldest libfuse3 the Linux build accepts (plan D5).
const LINUX_MIN_VERSION: &str = "3.17";

/// Which OS the shim is compiled for: picks the feature-test macros.
#[derive(Clone, Copy)]
enum Os {
    Macos,
    Linux,
}

struct Fuse {
    os: Os,
    include: Vec<PathBuf>,
    lib: Vec<PathBuf>,
}

fn main() {
    println!("cargo::rustc-check-cfg=cfg(chonkfs_fuse)");
    for var in [
        "CHONKFS_FUSE_INCLUDE",
        "CHONKFS_FUSE_LIB",
        "CHONKFS_REQUIRE_FUSE",
    ] {
        println!("cargo::rerun-if-env-changed={var}");
    }
    println!("cargo::rerun-if-changed=csrc/chonkfs_fuse.c");
    println!("cargo::rerun-if-changed=csrc/chonkfs_fuse.h");

    if env::var("CARGO_CFG_TARGET_OS").is_ok_and(|os| os == "windows") {
        if env::var("CHONKFS_REQUIRE_FUSE").is_ok_and(|v| v == "1") {
            eprintln!(
                "error: CHONKFS_REQUIRE_FUSE=1 but chonkfs-mount-fuse has no Windows build; \
                 the Windows mount is chonkfs-mount-dokany (CHONKFS_REQUIRE_DOKANY=1)"
            );
            std::process::exit(1);
        }
        return;
    }

    match find() {
        Ok(fuse) => build(&fuse),
        Err(reason) => {
            if env::var("CHONKFS_REQUIRE_FUSE").is_ok_and(|v| v == "1") {
                eprintln!("error: CHONKFS_REQUIRE_FUSE=1 but {reason}");
                std::process::exit(1);
            }
            println!("cargo::warning=chonkfs-mount-fuse builds without FUSE support: {reason}");
            println!("cargo::rustc-env=CHONKFS_FUSE_STUB_REASON={reason}");
        }
    }
}

fn find() -> Result<Fuse, String> {
    let os = match env::var("CARGO_CFG_TARGET_OS").as_deref() {
        Ok("macos") => Os::Macos,
        Ok("linux") => Os::Linux,
        _ => return Err("the libfuse3 adapter supports only macOS (macFUSE) and Linux".into()),
    };
    if let Some(include) = env::var_os("CHONKFS_FUSE_INCLUDE") {
        return find_in(os, PathBuf::from(include));
    }
    match os {
        Os::Macos => find_in(os, DEFAULT_INCLUDE.into()),
        Os::Linux => find_with_pkg_config(),
    }
}

/// The headers in `include` and the library in `CHONKFS_FUSE_LIB` (or
/// [`DEFAULT_LIB`]).
fn find_in(os: Os, include: PathBuf) -> Result<Fuse, String> {
    let (library, install) = match os {
        Os::Macos => ("libfuse3.dylib", "install macFUSE"),
        Os::Linux => ("libfuse3.so", "install libfuse3-dev"),
    };
    let lib = env::var_os("CHONKFS_FUSE_LIB")
        .map(PathBuf::from)
        .unwrap_or_else(|| DEFAULT_LIB.into());
    if !include.join("fuse_lowlevel.h").is_file() {
        return Err(format!(
            "libfuse3 headers not found in {} ({install}, or set CHONKFS_FUSE_INCLUDE)",
            include.display()
        ));
    }
    if !lib.join(library).exists() {
        return Err(format!(
            "{library} not found in {} ({install}, or set CHONKFS_FUSE_LIB)",
            lib.display()
        ));
    }
    Ok(Fuse {
        os,
        include: vec![include],
        lib: vec![lib],
    })
}

/// libfuse3 as `pkg-config` describes it; link flags are emitted by
/// [`build`], not by the `pkg-config` crate.
fn find_with_pkg_config() -> Result<Fuse, String> {
    let found = pkg_config::Config::new()
        .atleast_version(LINUX_MIN_VERSION)
        .cargo_metadata(false)
        .env_metadata(true)
        .probe("fuse3")
        .map_err(|e| {
            // The crate's message spans several lines; a cargo instruction
            // can't.
            let detail = e.to_string();
            let first = detail.lines().next().unwrap_or("no details").trim();
            format!(
                "libfuse3 >= {LINUX_MIN_VERSION} not found with pkg-config ({first}); install \
                 libfuse3-dev and pkg-config, or set CHONKFS_FUSE_INCLUDE"
            )
        })?;
    Ok(Fuse {
        os: Os::Linux,
        include: found.include_paths,
        lib: found.link_paths,
    })
}

fn build(fuse: &Fuse) {
    let mut cc = cc::Build::new();
    cc.file("csrc/chonkfs_fuse.c")
        .includes(&fuse.include)
        .include("csrc")
        .flag("-std=c11")
        .warnings(true)
        .extra_warnings(true)
        .warnings_into_errors(true);
    match fuse.os {
        Os::Macos => {
            cc.define("_DARWIN_C_SOURCE", None);
        }
        Os::Linux => {
            cc.define("_GNU_SOURCE", None)
                .define("_FILE_OFFSET_BITS", Some("64"));
        }
    }
    cc.compile("chonkfs_fuse_shim");
    for dir in &fuse.lib {
        println!("cargo::rustc-link-search=native={}", dir.display());
    }
    println!("cargo::rustc-link-lib=dylib=fuse3");
    println!("cargo::rustc-cfg=chonkfs_fuse");
}
