//! Compiles `probe.c` with the `cc` crate, as r5's `serve` compiles its C shim.

fn main() {
    println!("cargo:rerun-if-changed=probe.c");
    cc::Build::new().file("probe.c").warnings(true).compile("tcprobe");
}
