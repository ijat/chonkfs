//! Finds libfuse3 and compiles the C shim against it, or falls back to a stub.
//!
//! - Found (macOS only, for now): compiles `csrc/chonkfs_fuse.c`, links
//!   `fuse3` and sets `cfg(chonkfs_fuse)`.
//! - Not found: no C at all; the crate builds a stub whose backend reports
//!   `MountError::Unavailable`, so CI runners without macFUSE stay green.
//!   `CHONKFS_REQUIRE_FUSE=1` turns this into a build error (local gates).
//!
//! Overrides: `CHONKFS_FUSE_INCLUDE` (directory with `fuse_lowlevel.h`) and
//! `CHONKFS_FUSE_LIB` (directory with `libfuse3.dylib`). Defaults are
//! macFUSE's install locations.

use std::env;
use std::path::PathBuf;

const DEFAULT_INCLUDE: &str = "/usr/local/include/fuse3";
const DEFAULT_LIB: &str = "/usr/local/lib";

struct Fuse {
    include: PathBuf,
    lib: PathBuf,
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
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return Err("the libfuse3 adapter supports only macOS (macFUSE) so far".into());
    }
    let include = env::var_os("CHONKFS_FUSE_INCLUDE")
        .map(PathBuf::from)
        .unwrap_or_else(|| DEFAULT_INCLUDE.into());
    let lib = env::var_os("CHONKFS_FUSE_LIB")
        .map(PathBuf::from)
        .unwrap_or_else(|| DEFAULT_LIB.into());
    if !include.join("fuse_lowlevel.h").is_file() {
        return Err(format!(
            "libfuse3 headers not found in {} (install macFUSE, or set CHONKFS_FUSE_INCLUDE)",
            include.display()
        ));
    }
    if !lib.join("libfuse3.dylib").exists() {
        return Err(format!(
            "libfuse3.dylib not found in {} (install macFUSE, or set CHONKFS_FUSE_LIB)",
            lib.display()
        ));
    }
    Ok(Fuse { include, lib })
}

fn build(fuse: &Fuse) {
    cc::Build::new()
        .file("csrc/chonkfs_fuse.c")
        .include(&fuse.include)
        .include("csrc")
        .define("_DARWIN_C_SOURCE", None)
        .flag("-std=c11")
        .warnings(true)
        .extra_warnings(true)
        .warnings_into_errors(true)
        .compile("chonkfs_fuse_shim");
    println!("cargo::rustc-link-search=native={}", fuse.lib.display());
    println!("cargo::rustc-link-lib=dylib=fuse3");
    println!("cargo::rustc-cfg=chonkfs_fuse");
}
