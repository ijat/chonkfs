//! Compiles the Dokany C shim against Dokany's headers, or falls back to a stub.
//!
//! - Windows with Dokany's SDK headers (`<dir>\include\dokan\dokan.h`, `<dir>` from
//!   `CHONKFS_DOKANY_DIR`, else the `DokanLibrary2` variable the Dokany installer sets): compiles
//!   `csrc/dokany_shim.c` with warnings as errors and sets `cfg(chonkfs_dokany)`. No Dokany
//!   library is linked: the shim loads `dokan2.dll` from System32 at run time and resolves every
//!   function with `GetProcAddress` (plan D2), so neither an import library nor a delay-load
//!   helper can search anywhere else.
//! - Headers missing: a `cargo::warning` and a stub whose backend reports
//!   `MountError::Unavailable`, so hosts without Dokany (CI) still build.
//!   `CHONKFS_REQUIRE_DOKANY=1` turns this into a build error (the Windows mount gate).
//! - Any other OS: nothing is compiled or printed; the crate is the `mapping` module plus a
//!   backend that is never registered there. `CHONKFS_REQUIRE_DOKANY=1` is a build error.

use std::env;
use std::path::{Path, PathBuf};

fn main() {
    println!("cargo::rustc-check-cfg=cfg(chonkfs_dokany)");
    for var in [
        "CHONKFS_DOKANY_DIR",
        "DokanLibrary2",
        "CHONKFS_REQUIRE_DOKANY",
    ] {
        println!("cargo::rerun-if-env-changed={var}");
    }
    println!("cargo::rerun-if-changed=csrc/dokany_shim.c");
    println!("cargo::rerun-if-changed=csrc/dokany_shim.h");

    let required = env::var("CHONKFS_REQUIRE_DOKANY").is_ok_and(|v| v == "1");
    if env::var("CARGO_CFG_TARGET_OS").is_ok_and(|os| os != "windows") {
        if required {
            eprintln!("error: CHONKFS_REQUIRE_DOKANY=1 but Dokany is a Windows mount layer");
            std::process::exit(1);
        }
        println!(
            "cargo::rustc-env=CHONKFS_DOKANY_STUB_REASON=Dokany is the Windows mount layer; \
             this build is for another OS"
        );
        return;
    }

    match find() {
        Ok(include) => build(&include),
        Err(reason) => {
            if required {
                eprintln!("error: CHONKFS_REQUIRE_DOKANY=1 but {reason}");
                std::process::exit(1);
            }
            println!("cargo::warning=chonkfs-mount-dokany builds without Dokany: {reason}");
            println!(
                "cargo::rustc-env=CHONKFS_DOKANY_STUB_REASON=chonkfs was built without Dokany \
                 ({reason})"
            );
        }
    }
}

/// The SDK's `include` directory.
fn find() -> Result<PathBuf, String> {
    let (dir, from) = if let Some(dir) = env::var_os("CHONKFS_DOKANY_DIR") {
        (PathBuf::from(dir), "CHONKFS_DOKANY_DIR")
    } else if let Some(dir) = env::var_os("DokanLibrary2") {
        (PathBuf::from(dir), "DokanLibrary2")
    } else {
        return Err(
            "neither CHONKFS_DOKANY_DIR nor DokanLibrary2 is set (install Dokany 2 with its \
             development files)"
                .into(),
        );
    };
    let include = dir.join("include");
    if !include.join("dokan").join("dokan.h").is_file() {
        return Err(format!(
            "dokan.h not found under {} (from {from})",
            include.display()
        ));
    }
    Ok(include)
}

fn build(include: &Path) {
    cc::Build::new()
        .file("csrc/dokany_shim.c")
        .include(include)
        .include("csrc")
        .define("UNICODE", None)
        .define("_UNICODE", None)
        .warnings(true)
        .warnings_into_errors(true)
        .compile("chonkfs_dokany_shim");
    // Token, SID and security-descriptor calls; kernel32 is linked by default.
    println!("cargo::rustc-link-lib=dylib=advapi32");
    println!("cargo::rustc-cfg=chonkfs_dokany");
}
