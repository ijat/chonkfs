fn main() {
    println!("cargo:rerun-if-changed=src/fuse_hl.c");
    cc::Build::new()
        .file("src/fuse_hl.c")
        .include("/usr/local/include/fuse")
        .define("_FILE_OFFSET_BITS", "64")
        .warnings(false)
        .compile("fuse_hl");
    println!("cargo:rustc-link-search=native=/usr/local/lib");
    println!("cargo:rustc-link-lib=dylib=fuse");
}
