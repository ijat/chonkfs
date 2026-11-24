//! The live-bytes sampler (D6): a thread that asks the volume for its totals every few
//! milliseconds and keeps the peaks, so a stress round can be judged against
//! `10 x peak logical bytes + 4 MiB`.
//!
//! `Volume::totals` holds a read snapshot while it runs; the sampler never keeps one between two
//! samples, and it is stopped and joined before the volume is destroyed.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use chonkfs_core::Volume;

/// What the sampler saw.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SampleReport {
    /// Peak `VolumeTotals::logical_bytes`.
    pub live_peak: u64,
    /// Peak `VolumeTotals::image_bytes`.
    pub image_peak: u64,
    /// Samples taken.
    pub samples: u64,
}

impl fmt::Display for SampleReport {
    /// The line `serve` prints before `CLOSED CLEAN`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "live peak={} image peak={} samples={}", self.live_peak, self.image_peak, self.samples)
    }
}

/// A running sampler; [`stop`](Self::stop) ends it and returns its report.
pub struct Sampler {
    stop: Arc<AtomicBool>,
    wake: Sender<()>,
    thread: JoinHandle<SampleReport>,
}

impl Sampler {
    /// Starts sampling `volume` every `every`; the first sample is taken at once.
    pub fn start(volume: Arc<Volume>, every: Duration) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let (wake, asleep) = mpsc::channel::<()>();
        let flag = stop.clone();
        let thread = thread::spawn(move || {
            let mut report = SampleReport::default();
            loop {
                match volume.totals(&flag) {
                    Ok(Some(t)) => {
                        report.live_peak = report.live_peak.max(t.logical_bytes);
                        report.image_peak = report.image_peak.max(t.image_bytes);
                        report.samples += 1;
                    }
                    Ok(None) => break, // stopped mid-scan
                    Err(e) => eprintln!("sampler: totals failed: {e}"),
                }
                // A message (or the sender going away) is the stop; a timeout is the next tick.
                if !matches!(asleep.recv_timeout(every), Err(RecvTimeoutError::Timeout)) {
                    break;
                }
            }
            // `volume` (a clone of the serving Arc) is dropped here, before the join returns.
            report
        });
        Self { stop, wake, thread }
    }

    /// Stops the thread, waits for it and returns what it saw. The volume's `Arc` it held is gone
    /// when this returns.
    pub fn stop(self) -> SampleReport {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.wake.send(());
        self.thread.join().unwrap_or_else(|_| {
            eprintln!("sampler: thread panicked");
            SampleReport::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chonkfs_core::testing::fixture;
    use chonkfs_vfs::{Ctx, Filesystem, Ino, OpenFlags};

    #[test]
    fn peaks_follow_the_volume_and_the_arc_is_released_on_stop() {
        let fx = fixture(true);
        let vol = Arc::new(fx.vol);
        let sampler = Sampler::start(vol.clone(), Duration::from_millis(5));
        let flags = OpenFlags { read: true, write: true, ..OpenFlags::default() };
        let (e, fh) = vol.create(&Ctx::default(), Ino::ROOT, b"f", 0o644, flags, true).unwrap();
        vol.write(e.attr.ino, Some(fh), 0, &vec![7u8; 100_000]).unwrap();
        thread::sleep(Duration::from_millis(60));
        let report = sampler.stop();
        assert!(report.samples >= 2, "{report}");
        assert_eq!(report.live_peak, 100_000, "{report}");
        assert!(report.image_peak > 0, "{report}");
        assert_eq!(Arc::strong_count(&vol), 1, "the sampler's clone is gone after stop");
        assert!(report.to_string().starts_with("live peak=100000 image peak="));
    }
}
