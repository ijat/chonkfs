//! Mount at start and its one login retry (D23, D29, D49).
//!
//! At every start, once the host asked and the registry has been read once,
//! the images with Mount at start on that aren't live are queued, most
//! recently used first. Started by the login item, the images whose attempt
//! the CLI refused (exit 2) are queued once more `login_retry` after that
//! first pass ended: macFUSE may not be ready the moment the login item fires
//! (P-LOGIN-READY). An unconfirmed outcome (exit 3), a mount that didn't
//! answer, a spawn error or any other failure is never retried: the mount
//! point may be stuck, or retrying can't help.
//!
//! This is the schedule only; the controller thread owns the queue and asks
//! [`AutoStart::due`] on every tick.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::state::images::Images;

/// Where Mount at start is in this session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// The host hasn't asked yet.
    Idle,
    /// Asked; waits for the first reading of the registry.
    Asked,
    /// The first pass is queued or running.
    FirstPass,
    /// The first pass ended at login; the retry is due at this instant.
    Retry(Instant),
    /// Nothing more this session.
    Done,
}

/// What the controller should queue now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Due {
    /// Nothing.
    Nothing,
    /// The first pass: [`first_pass`] lists its images.
    FirstPass,
    /// The login retry: [`retry`] lists its images.
    Retry,
}

/// Mount at start's schedule for one session.
#[derive(Debug)]
pub(crate) struct AutoStart {
    phase: Phase,
    /// Started by the login item: the first pass gets one retry.
    login: bool,
    /// The images the first pass queued; only these can be retried.
    queued: Vec<PathBuf>,
}

impl AutoStart {
    /// A session started by the login item (`login`) or not.
    pub(crate) fn new(login: bool) -> Self {
        Self {
            phase: Phase::Idle,
            login,
            queued: Vec::new(),
        }
    }

    /// The host asks for Mount at start; only the first ask counts.
    pub(crate) fn ask(&mut self) {
        if self.phase == Phase::Idle {
            self.phase = Phase::Asked;
        }
    }

    /// Remembers the images the first pass queued.
    pub(crate) fn first_pass_queued(&mut self, images: &[PathBuf]) {
        self.queued = images.to_vec();
    }

    /// Moves the schedule on. `registry_read`: the registry has been read at
    /// least once (so live images are known); `pass_running`: a Mount-at-start
    /// job is queued or holds the mount slot.
    pub(crate) fn due(
        &mut self,
        now: Instant,
        registry_read: bool,
        pass_running: bool,
        retry_after: Duration,
    ) -> Due {
        match self.phase {
            Phase::Asked if registry_read => {
                self.phase = Phase::FirstPass;
                Due::FirstPass
            }
            Phase::FirstPass if !pass_running => {
                self.phase = if self.login {
                    Phase::Retry(now + retry_after)
                } else {
                    Phase::Done
                };
                Due::Nothing
            }
            Phase::Retry(at) if now >= at => {
                self.phase = Phase::Done;
                Due::Retry
            }
            _ => Due::Nothing,
        }
    }

    /// The user mounted `image` while its Mount-at-start job waited: that
    /// mount is the image's attempt, so the login retry leaves it alone.
    pub(crate) fn taken_by_user(&mut self, image: &Path) {
        self.queued.retain(|p| p != image);
    }

    /// The images the first pass queued.
    pub(crate) fn queued(&self) -> &[PathBuf] {
        &self.queued
    }
}

/// The images of the first pass, most recently used first: Mount at start
/// on and `skip` false (live, blocked, or already queued or running).
pub(crate) fn first_pass(images: &Images, skip: impl Fn(&Path) -> bool) -> Vec<PathBuf> {
    let mut on: Vec<(u64, &Path)> = images
        .iter()
        .filter(|r| r.mount_at_start && !skip(&r.image))
        .map(|r| (r.last_used, r.image.as_path()))
        .collect();
    // Stable: file order breaks ties.
    on.sort_by_key(|(used, _)| std::cmp::Reverse(*used));
    on.into_iter().map(|(_, p)| p.to_owned()).collect()
}

/// The images of the login retry, in the first pass's order: queued by the
/// first pass, refused (exit 2, `refused`), Mount at start still on, and
/// `skip` false.
pub(crate) fn retry(
    queued: &[PathBuf],
    images: &Images,
    refused: impl Fn(&Path) -> bool,
    skip: impl Fn(&Path) -> bool,
) -> Vec<PathBuf> {
    queued
        .iter()
        .filter(|p| images.get(p).is_some_and(|r| r.mount_at_start))
        .filter(|p| refused(p) && !skip(p))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::images::ImageRecord;

    const RETRY: Duration = Duration::from_secs(60);

    fn images(records: &[(&str, u64, bool)]) -> Images {
        let mut images = Images::new();
        for (path, used, on) in records {
            let mut r = ImageRecord::new(PathBuf::from(path), *used);
            r.mount_at_start = *on;
            images.put(r).expect("put");
        }
        images
    }

    #[test]
    fn nothing_is_due_before_the_host_asks_and_the_registry_is_read() {
        let now = Instant::now();
        let mut a = AutoStart::new(true);
        assert_eq!(a.due(now, true, false, RETRY), Due::Nothing, "not asked");
        a.ask();
        assert_eq!(a.due(now, false, false, RETRY), Due::Nothing, "not read");
        assert_eq!(a.due(now, true, false, RETRY), Due::FirstPass);
        a.ask();
        assert_eq!(a.due(now, true, true, RETRY), Due::Nothing, "asked once");
    }

    #[test]
    fn at_login_the_retry_comes_once_after_the_first_pass_ended() {
        let t0 = Instant::now();
        let mut a = AutoStart::new(true);
        a.ask();
        assert_eq!(a.due(t0, true, false, RETRY), Due::FirstPass);
        // Running: the retry's clock hasn't started.
        let t1 = t0 + Duration::from_secs(100);
        assert_eq!(a.due(t1, true, true, RETRY), Due::Nothing);
        // Ended at t1.
        assert_eq!(a.due(t1, true, false, RETRY), Due::Nothing);
        assert_eq!(
            a.due(t1 + RETRY - Duration::from_millis(1), true, false, RETRY),
            Due::Nothing
        );
        assert_eq!(a.due(t1 + RETRY, true, false, RETRY), Due::Retry);
        assert_eq!(a.due(t1 + RETRY * 5, true, false, RETRY), Due::Nothing);
    }

    #[test]
    fn without_login_there_is_no_retry() {
        let t0 = Instant::now();
        let mut a = AutoStart::new(false);
        a.ask();
        assert_eq!(a.due(t0, true, false, RETRY), Due::FirstPass);
        for n in 1..5 {
            assert_eq!(a.due(t0 + RETRY * n, true, false, RETRY), Due::Nothing);
        }
    }

    #[test]
    fn an_image_the_user_mounted_is_no_longer_the_first_passs_to_retry() {
        let mut a = AutoStart::new(true);
        let pass = [PathBuf::from("/a.chonk"), "/b.chonk".into()];
        a.first_pass_queued(&pass);
        a.taken_by_user(Path::new("/a.chonk"));
        a.taken_by_user(Path::new("/other.chonk"));
        assert_eq!(a.queued(), [PathBuf::from("/b.chonk")]);
    }

    #[test]
    fn the_first_pass_is_mount_at_start_images_newest_use_first() {
        let images = images(&[
            ("/old.chonk", 10, true),
            ("/off.chonk", 99, false),
            ("/new.chonk", 30, true),
            ("/live.chonk", 50, true),
            ("/mid.chonk", 20, true),
        ]);
        let pass = first_pass(&images, |p| p == Path::new("/live.chonk"));
        assert_eq!(
            pass,
            [
                PathBuf::from("/new.chonk"),
                "/mid.chonk".into(),
                "/old.chonk".into()
            ]
        );
    }

    #[test]
    fn only_refused_images_of_the_first_pass_still_on_are_retried() {
        let images = images(&[
            ("/refused.chonk", 1, true),
            ("/turned-off.chonk", 1, false),
            ("/unsure.chonk", 1, true),
            ("/mounted-since.chonk", 1, true),
        ]);
        let queued: Vec<PathBuf> = [
            "/refused.chonk",
            "/turned-off.chonk",
            "/unsure.chonk",
            "/mounted-since.chonk",
            "/forgotten.chonk",
        ]
        .map(PathBuf::from)
        .to_vec();
        let refused = |p: &Path| p != Path::new("/unsure.chonk");
        let skip = |p: &Path| p == Path::new("/mounted-since.chonk");
        assert_eq!(
            retry(&queued, &images, refused, skip),
            [PathBuf::from("/refused.chonk")]
        );
    }
}
