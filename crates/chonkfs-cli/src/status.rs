//! `chonkfs status`: what each mounted volume is doing.
//!
//! A serving daemon rewrites a small `key=value` file next to its registry
//! entry every [`EVERY`] ([`StatusWriter`]); `chonkfs status` reads those
//! files. No socket or request to the daemon: like `eject`, the command never
//! touches a mount point (whose daemon may be dead) or the image, so it can't
//! hang.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Result, bail};
use chonkfs_core::{BackgroundState, BackgroundStatus, Volume};
use chonkfs_format::ROOT_RING_LEN;
use chonkfs_registry::entry::{self as registry, Entry, Liveness};
use chonkfs_registry::kv::{self, Fields};
use chonkfs_registry::status::{self as file, Squeeze, Status, key};

use crate::ui;

/// How often a daemon rewrites its status file.
const EVERY: Duration = Duration::from_secs(2);
/// A status older than this means the daemon stopped updating it.
const STALE: Duration = Duration::from_secs(10);

/// The daemon's status file writer: a thread that rewrites the file until
/// [`stop`](Self::stop)ped. Holds a reference to the volume, so stop it
/// before closing the volume.
pub(crate) struct StatusWriter {
    stop: mpsc::Sender<()>,
    thread: JoinHandle<()>,
    path: PathBuf,
}

impl StatusWriter {
    /// Starts writing `entry`'s status file. A failure to start only logs:
    /// status is a convenience, never a reason not to serve.
    pub fn start(volume: Arc<Volume>, entry: &Entry) -> Option<Self> {
        let path = match entry.status_path() {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!("no status file: {e:#}");
                return None;
            }
        };
        let since = unix(SystemTime::now());
        let (stop, stopped) = mpsc::channel::<()>();
        let file = path.clone();
        let thread = std::thread::Builder::new()
            .name("chonkfs-status".into())
            .spawn(move || {
                loop {
                    if let Err(e) = write_status(&file, &volume, since) {
                        tracing::debug!(error = %e, "can't write the status file");
                    }
                    match stopped.recv_timeout(EVERY) {
                        Err(RecvTimeoutError::Timeout) => {}
                        _ => return,
                    }
                }
            });
        match thread {
            Ok(thread) => Some(Self { stop, thread, path }),
            Err(e) => {
                tracing::warn!(error = %e, "no status file: can't start its thread");
                None
            }
        }
    }

    /// Stops the thread (it drops its volume reference) and removes the file.
    pub fn stop(self) {
        drop(self.stop);
        let _ = self.thread.join();
        let _ = fs::remove_file(&self.path);
    }
}

/// Reads the volume has served from recovery data or a mirror copy because the
/// stored bytes were damaged. Either being nonzero means the image needs
/// `chonkfs scrub`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct DamageCounters {
    /// Packs a read rebuilt from their recovery data.
    healed: u64,
    /// Metadata reads served from the second copy.
    degraded: u64,
}

/// Writes one status snapshot atomically (temp file + rename).
fn write_status(path: &Path, volume: &Volume, since: u64) -> std::io::Result<()> {
    let text = encode(
        &volume.background_squeeze(),
        volume.image_position().ok(),
        DamageCounters {
            healed: volume.healed_reads(),
            // The store can't be reached only after a failure that already
            // ended the volume; a status line isn't worth an error.
            degraded: volume.degraded_reads().unwrap_or(0),
        },
        since,
    )
    .map_err(std::io::Error::other)?;
    let tmp = path.with_extension("status.tmp");
    {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(text.as_bytes())?;
    }
    fs::rename(&tmp, path)
}

fn encode(
    b: &BackgroundStatus,
    position: Option<(u64, u64)>,
    damage: DamageCounters,
    since: u64,
) -> Result<String, chonkfs_registry::Error> {
    let mut pairs: Vec<(&str, String)> = vec![
        (key::SINCE, since.to_string()),
        (key::UPDATED, unix(SystemTime::now()).to_string()),
    ];
    if let Some((commit, end)) = position {
        pairs.push((key::COMMIT, commit.to_string()));
        pairs.push((key::DATA_END, end.to_string()));
    }
    pairs.push((key::HEALED, damage.healed.to_string()));
    pairs.push((key::DEGRADED, damage.degraded.to_string()));
    let (state, detail) = match &b.state {
        BackgroundState::Off(why) => (Squeeze::Off, (*why).to_owned()),
        BackgroundState::Waiting { ready_in } => (Squeeze::Waiting, ms(*ready_in).to_string()),
        BackgroundState::Running => (Squeeze::Running, String::new()),
        BackgroundState::Failed(e) => (Squeeze::Failed, e.clone()),
    };
    pairs.push((key::SQUEEZE, state.as_str().into()));
    pairs.push((key::DETAIL, one_line(&detail)));
    pairs.push((key::IDLE_MS, ms(b.idle_for).to_string()));
    if let Some(c) = &b.config {
        pairs.push((key::CFG_IDLE_MS, ms(c.idle).to_string()));
        pairs.push((key::CFG_COLD_MS, ms(c.cold_age).to_string()));
    }
    let t = &b.totals;
    for (k, v) in [
        (key::PASSES, b.passes),
        (key::INTERRUPTED, b.interrupted),
        (key::COMMITS, b.commits),
        (key::FILES, t.files_squeezed),
        (key::BYTES_IN, t.bytes_in),
        (key::BYTES_STORED, t.bytes_stored),
        (key::PACKS, t.packs),
        (key::DEDUP_BYTES, t.dedup_bytes),
        (key::REPACKED_BYTES, t.repacked_bytes),
        (key::MOVED, b.extents_moved),
    ] {
        pairs.push((k, v.to_string()));
    }
    if b.caught_up {
        pairs.push((key::CAUGHT_UP, "1".into()));
    }
    if let Some(d) = b.since_last_pass {
        pairs.push((key::LAST_PASS_AGO_MS, ms(d).to_string()));
    }
    if let Some(p) = &b.current {
        pairs.push((key::PHASE, one_line(p.phase)));
        pairs.push((key::DONE, p.done.to_string()));
        if let Some(t) = p.total {
            pairs.push((key::TOTAL, t.to_string()));
        }
        if let Some(r) = &p.squeeze {
            pairs.push((key::PASS_STORED, r.bytes_stored.to_string()));
        }
    }
    let borrowed: Vec<(&str, &str)> = pairs.iter().map(|(k, v)| (*k, v.as_str())).collect();
    kv::encode(&borrowed)
}

/// What the damage counters say happened, for the status line.
fn damage_text(healed: u64, degraded: u64) -> String {
    let plural = |n: u64| if n == 1 { "" } else { "s" };
    let mut parts = Vec::new();
    if healed > 0 {
        parts.push(format!(
            "{healed} read{} rebuilt a damaged pack from its recovery data",
            plural(healed)
        ));
    }
    if degraded > 0 {
        parts.push(format!(
            "{degraded} metadata read{} fell back to the second copy",
            plural(degraded)
        ));
    }
    parts.join(", ")
}

/// `squeezes files unchanged for 5 minutes`, or `squeezes every file`.
pub(crate) fn files_after(cold: Duration) -> String {
    if cold.is_zero() {
        "squeezes every file".to_owned()
    } else {
        format!("squeezes files unchanged for {}", ui::duration(cold))
    }
}

/// `s` on one line: the one rule for free text in the status file, which
/// `kv` would otherwise refuse.
fn one_line(s: &str) -> String {
    s.replace(['\n', '\r'], " ")
}

fn ms(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

fn unix(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// `chonkfs status [TARGET]`.
pub(crate) fn run(target: Option<&Path>) -> Result<u8> {
    let wanted = target.map(registry::normalize).transpose()?;
    let mut live: Vec<Entry> = Vec::new();
    let mut gone = 0;
    for (entry, liveness) in registry::list()? {
        if wanted
            .as_ref()
            .is_some_and(|w| entry.mountpoint != *w && entry.image != *w)
        {
            continue;
        }
        match liveness {
            Liveness::Alive => live.push(entry),
            Liveness::Gone => gone += 1,
        }
    }
    if live.is_empty() {
        match target {
            Some(t) => bail!("no chonkfs mount is serving {}", t.display()),
            None => crate::out!("no chonkfs volumes are mounted"),
        }
    }
    for (i, entry) in live.iter().enumerate() {
        if i > 0 {
            crate::out!("");
        }
        show(entry);
    }
    if gone > 0 {
        crate::out!("");
        crate::out!(
            "{gone} mount{} ended without closing cleanly; `chonkfs eject` on its mount point \
             clears the record",
            if gone == 1 { "" } else { "s" }
        );
    }
    Ok(0)
}

fn show(entry: &Entry) {
    let mode = match (entry.rollback, entry.read_only) {
        (0, true) => ", read-only".to_owned(),
        (0, false) => String::new(),
        (n, _) => format!(", read-only, rolled back {n}"),
    };
    crate::out!(
        "{}  ({}{mode}, pid {})",
        entry.mountpoint.display(),
        entry.image.display(),
        entry.pid
    );
    let status = entry.status_path().ok().and_then(|p| match file::read(&p) {
        Ok(status) => status,
        Err(e) => {
            tracing::warn!("can't read the status file: {e}");
            None
        }
    });
    let Some(status) = status else {
        crate::out!("  no status yet (the mount just started, or its chonkfs is older)");
        return;
    };
    for line in render(&status, unix(SystemTime::now())) {
        crate::out!("  {line}");
    }
}

/// The status lines of one mount, from its decoded status file, at `now`
/// (seconds since the epoch).
fn render(status: &Status, now: u64) -> Vec<String> {
    let kv: &Fields = status.fields();
    let num = |k: &str| kv.u64(k);
    let secs = |n: u64| ui::duration(Duration::from_secs(n));
    let millis = |n: u64| ui::duration(Duration::from_millis(n));
    let mut lines = Vec::new();

    if let Some(since) = num(key::SINCE) {
        lines.push(format!("mounted   {} ago", secs(now.saturating_sub(since))));
    }
    if let (Some(end), Some(commit)) = (num(key::DATA_END), num(key::COMMIT)) {
        lines.push(format!("image     {}, commit {commit}", ui::bytes(end)));
    }
    // Absent keys (an older chonkfs wrote the file) read as 0.
    let (healed, degraded) = (status.healed(), status.degraded());
    if healed > 0 || degraded > 0 {
        lines.push(format!(
            "damage    {}; the image is damaged: eject it and run `chonkfs scrub` on it",
            damage_text(healed, degraded)
        ));
    }
    let detail = kv.get(key::DETAIL).unwrap_or_default();
    let squeeze = match status.squeeze() {
        Some(Squeeze::Off) => format!("off: {detail}"),
        Some(Squeeze::Failed) => format!("stopped after an error: {detail} (see the mount's log)"),
        Some(Squeeze::Running) => {
            let mut s = format!(
                "running: {} {}",
                status.phase().unwrap_or("starting"),
                ui::bytes(num(key::DONE).unwrap_or(0))
            );
            if let Some(t) = num(key::TOTAL) {
                s.push_str(&format!(" of {}", ui::bytes(t)));
            }
            if let Some(st) = num(key::PASS_STORED) {
                s.push_str(&format!(" → {} stored", ui::bytes(st)));
            }
            s
        }
        Some(Squeeze::Waiting) if kv.get(key::CAUGHT_UP) == Some("1") => {
            "up to date: everything cold enough is squeezed".to_owned()
        }
        Some(Squeeze::Waiting) => {
            let idle = num(key::IDLE_MS).unwrap_or(0);
            match detail.parse::<u64>() {
                Ok(0) => format!("about to start (idle for {})", millis(idle)),
                Ok(left) => format!(
                    "waiting: next pass in {} if no file is touched (idle for {})",
                    millis(left),
                    millis(idle)
                ),
                Err(_) => "waiting".to_owned(),
            }
        }
        _ => "unknown".to_owned(),
    };
    lines.push(format!("squeeze   {squeeze}"));
    if let (Some(idle), Some(cold)) = (num(key::CFG_IDLE_MS), num(key::CFG_COLD_MS)) {
        lines.push(format!(
            "          {} after {} without requests",
            files_after(Duration::from_millis(cold)),
            millis(idle)
        ));
    }
    let passes = num(key::PASSES).unwrap_or(0);
    if passes > 0 && num(key::BYTES_IN).unwrap_or(0) == 0 {
        lines.push(format!(
            "so far    nothing squeezed in {passes} pass{}",
            if passes == 1 { "" } else { "es" }
        ));
    } else if passes > 0 {
        let input = num(key::BYTES_IN).unwrap_or(0);
        let stored = num(key::BYTES_STORED).unwrap_or(0);
        let mut s = format!(
            "so far    {} squeezed into {} ({}) in {} pass{}, {} commit{}",
            ui::bytes(input),
            ui::bytes(stored),
            ui::ratio(input, stored),
            passes,
            if passes == 1 { "" } else { "es" },
            num(key::COMMITS).unwrap_or(0),
            if num(key::COMMITS) == Some(1) {
                ""
            } else {
                "s"
            },
        );
        if let Some(d) = num(key::DEDUP_BYTES).filter(|&d| d > 0) {
            s.push_str(&format!(", {} deduplicated", ui::bytes(d)));
        }
        if let Some(ago) = num(key::LAST_PASS_AGO_MS) {
            s.push_str(&format!("; last pass {} ago", millis(ago)));
        }
        lines.push(s);
        lines.push(format!(
            "          the image keeps the replaced raw data for the rollback history \
             ({ROOT_RING_LEN} commits); it shrinks as later commits age it out, or at once with \
             `chonkfs squeeze --compact` after ejecting"
        ));
    }
    if let Some(updated) = num(key::UPDATED) {
        let age = now.saturating_sub(updated);
        if age > STALE.as_secs() {
            lines.push(format!(
                "warning   this status is {} old: the mount's chonkfs stopped updating it",
                secs(age)
            ));
        }
    }
    lines
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use chonkfs_core::{BackgroundSqueeze, SqueezeReport};

    fn status(state: BackgroundState) -> BackgroundStatus {
        BackgroundStatus {
            state,
            config: Some(BackgroundSqueeze::default()),
            idle_for: Duration::from_secs(12),
            passes: 3,
            completed: 2,
            interrupted: 1,
            commits: 2,
            totals: SqueezeReport {
                bytes_in: 300 << 20,
                bytes_stored: 100 << 20,
                dedup_bytes: 10 << 20,
                ..SqueezeReport::default()
            },
            extents_moved: 0,
            since_last_pass: Some(Duration::from_secs(60)),
            caught_up: false,
            current: None,
        }
    }

    fn lines(b: &BackgroundStatus) -> Vec<String> {
        let text = encode(b, Some((42, 97 << 20)), DamageCounters::default(), 1_000).unwrap();
        let status = Status::decode(&text).unwrap();
        render(&status, status.updated().unwrap())
    }

    #[test]
    fn a_waiting_mount_says_when_and_what_it_did() {
        let out = lines(&status(BackgroundState::Waiting {
            ready_in: Duration::from_secs(18),
        }));
        let all = out.join("\n");
        assert!(all.contains("image     97.00 MiB, commit 42"), "{all}");
        assert!(all.contains("waiting: next pass in 18 seconds"), "{all}");
        assert!(all.contains("idle for 12 seconds"), "{all}");
        assert!(
            all.contains("300.00 MiB squeezed into 100.00 MiB (3.00x) in 3 passes, 2 commits"),
            "{all}"
        );
        assert!(all.contains("10.00 MiB deduplicated"), "{all}");
        assert!(!all.contains("warning"), "{all}");
    }

    #[test]
    fn off_failed_and_stale_states_are_explained() {
        let off = lines(&status(BackgroundState::Off("the volume is read-only"))).join("\n");
        assert!(off.contains("off: the volume is read-only"), "{off}");
        let failed = lines(&status(BackgroundState::Failed("bad\npack".into()))).join("\n");
        assert!(
            failed.contains("stopped after an error: bad pack (see the mount's log)"),
            "{failed}"
        );
        let text = encode(
            &status(BackgroundState::Running),
            None,
            DamageCounters::default(),
            1_000,
        )
        .unwrap();
        let status = Status::decode(&text).unwrap();
        let stale = render(&status, status.updated().unwrap() + 60).join("\n");
        assert!(
            stale.contains("warning   this status is 60 seconds old"),
            "{stale}"
        );
        assert!(stale.contains("running: starting 0 B"), "{stale}");
    }

    fn damage_lines(damage: DamageCounters) -> Vec<String> {
        let b = status(BackgroundState::Running);
        let text = encode(&b, None, damage, 1_000).unwrap();
        let status = Status::decode(&text).unwrap();
        render(&status, status.updated().unwrap())
    }

    #[test]
    fn a_damage_line_appears_only_when_a_counter_is_nonzero() {
        let clean = damage_lines(DamageCounters::default()).join("\n");
        assert!(!clean.contains("damage"), "{clean}");

        let healed = damage_lines(DamageCounters {
            healed: 2,
            degraded: 0,
        })
        .join("\n");
        assert!(
            healed.contains("damage    2 reads rebuilt a damaged pack from its recovery data;")
                && healed.contains("`chonkfs scrub`")
                && healed.contains("eject"),
            "{healed}"
        );

        let both = damage_lines(DamageCounters {
            healed: 1,
            degraded: 1,
        })
        .join("\n");
        assert!(
            both.contains("1 read rebuilt a damaged pack from its recovery data, 1 metadata read"),
            "{both}"
        );
    }

    #[test]
    fn a_status_file_without_the_damage_keys_reads_as_undamaged() {
        let text = "since=1\nupdated=5\nsqueeze=off\ndetail=x\n";
        let all = render(&Status::decode(text).unwrap(), 5).join("\n");
        assert!(!all.contains("damage"), "{all}");
    }
}
