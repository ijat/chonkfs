//! What both serve binaries share before a mount exists: the options they take from the command
//! line, and the image-open sequence of r5's `serve` (store, metadata, volume, init).

use std::fmt;
use std::sync::Arc;

use chonkfs_core::{Volume, VolumeOptions};
use chonkfs_meta::Meta;
use chonkfs_store::{Backing, OpenOptions, Store};
use chonkfs_vfs::Filesystem;

use crate::names::DEFAULT_NAME_CAP;

/// Which mapping a serve binary runs (D2): `V1` is r5's behaviour, `V2` adds Q18's work (the
/// name cap and the stored spelling, step 3). Printed in `READY`, so every log says which.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mapping {
    V1,
    #[default]
    V2,
}

impl Mapping {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::V1 => "v1",
            Self::V2 => "v2",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "v1" => Some(Self::V1),
            "v2" => Some(Self::V2),
            _ => None,
        }
    }
}

/// The options both serve binaries take (`--mapping`, `--name-cap`, `--sample-live-ms`, `--ro`,
/// `--stop-event`, `--trace`); a layer's own flags (`--regkey`, ...) stay in its `main`.
#[derive(Clone, Debug, Default)]
pub struct Options {
    pub mapping: Mapping,
    /// `--name-cap <units>`: v2's name cap (default [`DEFAULT_NAME_CAP`]); not allowed under v1.
    pub name_cap: Option<u32>,
    /// `--sample-live-ms <n>`: the live-bytes sampler's period, 0 (default) = off.
    pub sample_live_ms: u64,
    pub ro: bool,
    pub stop_event: Option<String>,
    pub trace: bool,
}

impl Options {
    /// Takes `flag` (and its value from `rest`) when it is one of the shared options. `Ok(true)`: taken;
    /// `Ok(false)`: not a shared option, the caller looks at it; `Err`: a shared option with no or a bad value.
    pub fn take(&mut self, flag: &str, rest: &mut impl Iterator<Item = String>) -> Result<bool, String> {
        match flag {
            "--ro" => self.ro = true,
            "--trace" => self.trace = true,
            "--stop-event" => self.stop_event = Some(rest.next().ok_or("--stop-event needs a name")?),
            "--name-cap" => {
                let v = rest.next().ok_or("--name-cap needs a number of UTF-16 units")?;
                self.name_cap = Some(
                    v.parse::<u32>().ok().filter(|n| *n > 0).ok_or_else(|| format!("--name-cap {v}: expected a positive number"))?,
                );
            }
            "--sample-live-ms" => {
                let v = rest.next().ok_or("--sample-live-ms needs milliseconds")?;
                self.sample_live_ms = v.parse().map_err(|_| format!("--sample-live-ms {v}: expected a number"))?;
            }
            "--mapping" => {
                let v = rest.next().ok_or("--mapping needs v1 or v2")?;
                self.mapping = Mapping::parse(&v).ok_or_else(|| format!("--mapping {v}: expected v1 or v2"))?;
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
}

impl Options {
    /// Checks the options against each other once they are all taken: v1 has no name check, so a
    /// cap with it would be silently ignored.
    pub fn validate(&self) -> Result<(), String> {
        if self.mapping == Mapping::V1 && self.name_cap.is_some() {
            return Err("--name-cap needs --mapping v2 (v1 never checks a name)".to_owned());
        }
        Ok(())
    }

    /// The name cap this run checks new names against (v2) and advertises as a unit count.
    pub fn name_cap_or_default(&self) -> u32 {
        self.name_cap.unwrap_or(DEFAULT_NAME_CAP)
    }

    /// The `MaximumComponentLength` the layer advertises: the cap under v2; under v1 what r5's
    /// shim advertised (`v1_advert`, a layer's own number: 510 on WinFsp, 255 on Dokany).
    pub fn advertised_cap(&self, v1_advert: u32) -> u32 {
        match self.mapping {
            Mapping::V2 => self.name_cap_or_default(),
            Mapping::V1 => v1_advert,
        }
    }
}

/// A failed open: the exit code the serve binary ends with, and what to print.
#[derive(Debug)]
pub struct OpenError {
    pub code: u8,
    pub message: String,
}

impl fmt::Display for OpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

fn failed(what: &str, e: impl fmt::Display) -> OpenError {
    OpenError { code: 3, message: format!("{what}: {e}") }
}

/// The image-open sequence of r5's `serve` (`main.rs` 130-140): store, metadata, volume, `init`.
/// Exit code 3 on any failure.
pub fn open_volume(backing: impl Backing + 'static, writable: bool) -> Result<Arc<Volume>, OpenError> {
    let (store, _report) = Store::open(backing, OpenOptions { writable, rollback: 0 })
        .map_err(|e| failed("can't open the image", e))?;
    let meta = Meta::open(Arc::new(store)).map_err(|e| failed("can't open the metadata", e))?;
    let volume = Volume::open(meta, VolumeOptions::default()).map_err(|e| failed("can't open the volume", e))?;
    volume.init().map_err(|e| failed("volume init", e))?;
    Ok(Arc::new(volume))
}

/// [`open_volume`] over the image file at `path` (Windows file backing).
#[cfg(windows)]
pub fn open_image(path: &std::path::Path, writable: bool) -> Result<Arc<Volume>, OpenError> {
    let backing = crate::backing::WinFileBacking::open(path, writable)
        .map_err(|e| failed(&format!("can't open {}", path.display()), e))?;
    open_volume(backing, writable)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<(Options, Vec<String>), String> {
        let mut it = args.iter().map(|s| (*s).to_owned());
        let mut o = Options::default();
        let mut other = Vec::new();
        while let Some(f) = it.next() {
            if !o.take(&f, &mut it)? {
                other.push(f);
            }
        }
        Ok((o, other))
    }

    #[test]
    fn shared_options_are_taken_and_others_are_left_to_the_layer() {
        let (o, other) = parse(&["--ro", "--mapping", "v1", "--stop-event", "Local\\x", "--regkey", "k", "--trace"]).unwrap();
        assert!(o.ro && o.trace);
        assert_eq!((o.mapping, o.stop_event.as_deref()), (Mapping::V1, Some("Local\\x")));
        assert_eq!(other, ["--regkey", "k"]);
        assert_eq!(parse(&[]).unwrap().0.mapping, Mapping::V2);
        assert!(parse(&["--mapping", "v3"]).is_err());
        let (o, _) = parse(&["--name-cap", "85", "--sample-live-ms", "1000"]).unwrap();
        assert_eq!((o.name_cap, o.sample_live_ms, o.advertised_cap(510)), (Some(85), 1000, 85));
        assert!(o.validate().is_ok());
        let (o, _) = parse(&["--mapping", "v1", "--name-cap", "85"]).unwrap();
        assert!(o.validate().is_err());
        let (o, _) = parse(&["--mapping", "v1"]).unwrap();
        assert_eq!((o.advertised_cap(510), o.advertised_cap(255)), (510, 255));
        assert_eq!(parse(&[]).unwrap().0.advertised_cap(510), 255);
        assert!(parse(&["--name-cap", "0"]).is_err() && parse(&["--name-cap", "x"]).is_err());
        assert!(parse(&["--stop-event"]).is_err());
    }

    #[test]
    fn open_volume_opens_a_formatted_image_and_reports_a_blank_one() {
        use chonkfs_core::testing::fixture;
        let fx = fixture(false);
        let disk = fx.disk.clone();
        fx.vol.close().unwrap();
        let v = open_volume(disk, true).unwrap();
        assert!(!v.properties().case_sensitive);
        Arc::try_unwrap(v).ok().unwrap().close().unwrap();

        let blank = chonkfs_store::testing::SimDisk::new();
        let err = open_volume(blank, true).unwrap_err();
        assert_eq!(err.code, 3);
    }
}
