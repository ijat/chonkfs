//! Fails when the probe or the bundle changes, so nobody ships a behaviour
//! change without bumping `BUNDLE_VERSION`: installed bundles are only
//! reinstalled (and so only pick up the new probe) when the version moves.

/// BLAKE3 over the files that define what DA runs as root.
const RECORDED: &str = "d91d6c5a81b117d19c8305369d63de63932d86d2384e8fecb1a575e1a161aaba";

#[test]
fn probe_sources_match_the_recorded_version() -> std::io::Result<()> {
    let mut hasher = blake3::Hasher::new();
    for file in ["src/probe.rs", "src/main.rs", "bundle/Info.plist"] {
        let bytes = std::fs::read(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(file))?;
        hasher.update(file.as_bytes());
        hasher.update(&(bytes.len() as u64).to_le_bytes());
        hasher.update(&bytes);
    }
    let actual = hasher.finalize().to_hex();
    assert_eq!(
        actual.as_str(),
        RECORDED,
        "probe or bundle changed: if behaviour changed, bump BUNDLE_VERSION and \
         CFBundleVersion, then update this hash"
    );
    Ok(())
}
