//! Compiles the C shim against Dokany's headers and links `dokan2.lib` with the DLL delay-loaded,
//! so the spike can load it from System32 first (D9).

use std::env;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=csrc/dshim.c");
    println!("cargo:rerun-if-changed=csrc/dshim.h");
    println!("cargo:rerun-if-env-changed=DOKAN_DIR");
    println!("cargo:rerun-if-env-changed=DokanLibrary2");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return; // the spike is Windows-only; other hosts compile the stub main
    }
    // The install dir the MSI recorded in the system variable `DokanLibrary2`; DOKAN_DIR overrides it.
    let Some(dir) = env::var_os("DOKAN_DIR").or_else(|| env::var_os("DokanLibrary2")).map(PathBuf::from) else {
        println!("cargo:warning=neither DOKAN_DIR nor DokanLibrary2 is set; shim not built");
        return;
    };
    if !dir.join("include").join("dokan").join("dokan.h").is_file() {
        // Cross-checking Rust from another OS: no headers, nothing to compile or link.
        println!("cargo:warning=Dokany headers not found under {}; shim not built", dir.display());
        return;
    }
    cc::Build::new()
        .file("csrc/dshim.c")
        .include(dir.join("include"))
        .warnings(true)
        .compile("r6dshim");
    println!("cargo:rustc-link-search=native={}", dir.join("lib").display());
    println!("cargo:rustc-link-lib=dokan2");
    println!("cargo:rustc-link-lib=delayimp");
    println!("cargo:rustc-link-lib=advapi32");
    println!("cargo:rustc-link-arg-bins=/DELAYLOAD:dokan2.dll");
}
