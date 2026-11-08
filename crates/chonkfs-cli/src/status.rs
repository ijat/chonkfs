//! `chonkfs status`: what each mounted volume is doing.
//!
//! A serving daemon rewrites a small `key=value` file next to its registry
//! entry every [`EVERY`] ([`StatusWriter`]); `chonkfs status` reads those
//! files. No socket or request to the daemon: like `eject`, the command never
//! touches a mount point (whose daemon may be dead) or the image, so it can't
//! hang.

use std::collections::HashMap;
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Result, bail};
use chonkfs_core::{BackgroundState, BackgroundStatus, Volume};
use chonkfs_format::ROOT_RING_LEN;

use crate::registry::{self, Entry, Liveness};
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
    );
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
) -> String {
    let mut kv: Vec<(&str, String)> = vec![
        ("since", since.to_string()),
        ("updated", unix(SystemTime::now()).to_string()),
    ];
    if let Some((commit, end)) = position {
        kv.push(("commit", commit.to_string()));
        kv.push(("data_end", end.to_string()));
    }
    kv.push(("healed", damage.healed.to_string()));
    kv.push(("degraded", damage.degraded.to_string()));
    let (state, detail) = match &b.state {
        BackgroundState::Off(why) => ("off", (*why).to_owned()),
        BackgroundState::Waiting { ready_in } => ("waiting", ms(*ready_in).to_string()),
        BackgroundState::Running => ("running", String::new()),
        BackgroundState::Failed(e) => ("failed", e.clone()),
    };
    kv.push(("squeeze", state.into()));
    kv.push(("detail", one_line(&detail)));
    kv.push(("idle_ms", ms(b.idle_for).to_string()));
    if let Some(c) = &b.config {
        kv.push(("cfg_idle_ms", ms(c.idle).to_string()));
        kv.push(("cfg_cold_ms", ms(c.cold_age).to_string()));
    }
    let t = &b.totals;
    for (k, v) in [
        ("passes", b.passes),
        ("interrupted", b.interrupted),
        ("commits", b.commits),
        ("files", t.files_squeezed),
        ("bytes_in", t.bytes_in),
        ("bytes_stored", t.bytes_stored),
        ("packs", t.packs),
        ("dedup_bytes", t.dedup_bytes),
        ("repacked_bytes", t.repacked_bytes),
        ("moved", b.extents_moved),
    ] {
        kv.push((k, v.to_string()));
    }
    if b.caught_up {
        kv.push(("caught_up", "1".into()));
    }
    if let Some(d) = b.since_last_pass {
        kv.push(("last_pass_ago_ms", ms(d).to_string()));
    }
    if let Some(p) = &b.current {
        kv.push(("phase", p.phase.to_owned()));
        kv.push(("done", p.done.to_string()));
        if let Some(t) = p.total {
            kv.push(("total", t.to_string()));
        }
        if let Some(r) = &p.squeeze {
            kv.push(("pass_stored", r.bytes_stored.to_string()));
        }
    }
    kv.into_iter().map(|(k, v)| format!("{k}={v}\n")).collect()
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
    let text = entry
        .status_path()
        .ok()
        .and_then(|p| match fs::read_to_string(p) {
            Ok(t) => Some(t),
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(e) => {
                tracing::warn!(error = %e, "can't read the status file");
                None
            }
        });
    let Some(text) = text else {
        crate::out!("  no status yet (the mount just started, or its chonkfs is older)");
        return;
    };
    for line in render(&parse(&text), unix(SystemTime::now())) {
        crate::out!("  {line}");
    }
}

fn parse(text: &str) -> HashMap<&str, &str> {
    text.lines().filter_map(|l| l.split_once('=')).collect()
}

/// The status lines of one mount, from its status file's fields, at `now`
/// (seconds since the epoch).
fn render(kv: &HashMap<&str, &str>, now: u64) -> Vec<String> {
    let num = |k: &str| kv.get(k).and_then(|v| v.parse::<u64>().ok());
    let secs = |n: u64| ui::duration(Duration::from_secs(n));
    let millis = |n: u64| ui::duration(Duration::from_millis(n));
    let mut lines = Vec::new();

    if let Some(since) = num("since") {
        lines.push(format!("mounted   {} ago", secs(now.saturating_sub(since))));
    }
    if let (Some(end), Some(commit)) = (num("data_end"), num("commit")) {
        lines.push(format!("image     {}, commit {commit}", ui::bytes(end)));
    }
    // Absent keys (an older chonkfs wrote the file) read as 0.
    let (healed, degraded) = (num("healed").unwrap_or(0), num("degraded").unwrap_or(0));
    if healed > 0 || degraded > 0 {
        lines.push(format!(
            "damage    {}; the image is damaged: eject it and run `chonkfs scrub` on it",
            damage_text(healed, degraded)
        ));
    }
    let detail = kv.get("detail").copied().unwrap_or_default();
    let squeeze = match kv.get("squeeze").copied() {
        Some("off") => format!("off: {detail}"),
        Some("failed") => format!("stopped after an error: {detail} (see the mount's log)"),
        Some("running") => {
            let mut s = format!(
                "running: {} {}",
                kv.get("phase").copied().unwrap_or("starting"),
                ui::bytes(num("done").unwrap_or(0))
            );
            if let Some(t) = num("total") {
                s.push_str(&format!(" of {}", ui::bytes(t)));
            }
            if let Some(st) = num("pass_stored") {
                s.push_str(&format!(" → {} stored", ui::bytes(st)));
            }
            s
        }
        Some("waiting") if kv.get("caught_up") == Some(&"1") => {
            "up to date: everything cold enough is squeezed".to_owned()
        }
        Some("waiting") => {
            let idle = num("idle_ms").unwrap_or(0);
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
    if let (Some(idle), Some(cold)) = (num("cfg_idle_ms"), num("cfg_cold_ms")) {
        lines.push(format!(
            "          {} after {} without requests",
            files_after(Duration::from_millis(cold)),
            millis(idle)
        ));
    }
    let passes = num("passes").unwrap_or(0);
    if passes > 0 && num("bytes_in").unwrap_or(0) == 0 {
        lines.push(format!(
            "so far    nothing squeezed in {passes} pass{}",
            if passes == 1 { "" } else { "es" }
        ));
    } else if passes > 0 {
        let input = num("bytes_in").unwrap_or(0);
        let stored = num("bytes_stored").unwrap_or(0);
        let mut s = format!(
            "so far    {} squeezed into {} ({}) in {} pass{}, {} commit{}",
            ui::bytes(input),
            ui::bytes(stored),
            ui::ratio(input, stored),
            passes,
            if passes == 1 { "" } else { "es" },
            num("commits").unwrap_or(0),
            if num("commits") == Some(1) { "" } else { "s" },
        );
        if let Some(d) = num("dedup_bytes").filter(|&d| d > 0) {
            s.push_str(&format!(", {} deduplicated", ui::bytes(d)));
        }
        if let Some(ago) = num("last_pass_ago_ms") {
            s.push_str(&format!("; last pass {} ago", millis(ago)));
        }
        lines.push(s);
        lines.push(format!(
            "          the image keeps the replaced raw data for the rollback history \
             ({ROOT_RING_LEN} commits); it shrinks as later commits age it out, or at once with \
             `chonkfs squeeze --compact` after ejecting"
        ));
    }
    if let Some(updated) = num("updated") {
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
        let text = encode(b, Some((42, 97 << 20)), DamageCounters::default(), 1_000);
        let now: u64 = parse(&text)["updated"].parse().unwrap();
        render(&parse(&text), now)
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
        );
        let updated: u64 = parse(&text)["updated"].parse().unwrap();
        let stale = render(&parse(&text), updated + 60).join("\n");
        assert!(
            stale.contains("warning   this status is 60 seconds old"),
            "{stale}"
        );
        assert!(stale.contains("running: starting 0 B"), "{stale}");
    }

    fn damage_lines(damage: DamageCounters) -> Vec<String> {
        let b = status(BackgroundState::Running);
        let text = encode(&b, None, damage, 1_000);
        let now: u64 = parse(&text)["updated"].parse().unwrap();
        render(&parse(&text), now)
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
        let all = render(&parse(text), 5).join("\n");
        assert!(!all.contains("damage"), "{all}");
    }
}
