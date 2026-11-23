//! Compiles the C shim against WinFsp's headers and links `winfsp-x64.lib`
//! with the DLL delay-loaded, so the spike can load it by full path first (D4).

use std::env;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=csrc/shim.c");
    println!("cargo:rerun-if-changed=csrc/shim.h");
    println!("cargo:rerun-if-env-changed=WINFSP_DIR");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return; // the spike is Windows-only; other hosts compile the stub main
    }
    // The install dir the MSI recorded; WINFSP_DIR overrides for a non-default one.
    let dir = env::var("WINFSP_DIR").map_or_else(
        |_| {
            let pf = env::var("ProgramFiles(x86)").unwrap_or_else(|_| "C:\\Program Files (x86)".into());
            PathBuf::from(pf).join("WinFsp")
        },
        PathBuf::from,
    );
    if !dir.join("inc").is_dir() {
        // Cross-checking Rust from another OS: no headers, nothing to compile or link.
        println!("cargo:warning=WinFsp not found at {}; shim not built", dir.display());
        return;
    }
    cc::Build::new()
        .file("csrc/shim.c")
        .include(dir.join("inc"))
        .warnings(true)
        .compile("r5shim");
    println!("cargo:rustc-link-search=native={}", dir.join("lib").display());
    println!("cargo:rustc-link-lib=winfsp-x64");
    println!("cargo:rustc-link-lib=delayimp");
    println!("cargo:rustc-link-lib=advapi32");
    println!("cargo:rustc-link-arg-bins=/DELAYLOAD:winfsp-x64.dll");
}
