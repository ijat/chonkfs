//! What the CLI tells the user, and where.
//!
//! - Results (what a command did) go to stdout through [`out!`](crate::out).
//! - Steps (what it is doing now), progress and log lines go to stderr.
//! - On a terminal, progress is a live bar or spinner; otherwise (piped, a
//!   log file, CI) it is a plain line every few seconds and at each phase.
//! - `-q` keeps only errors; `-v`/`-vv`/`-vvv` add info, debug and trace
//!   logs. `CHONKFS_LOG` (a `tracing` filter) overrides the log level.
//!
//! Log lines and bars share stderr: every log line is written with the bars
//! suspended, so neither tears the other.

use std::fmt::Write as _;
use std::io::{self, IsTerminal, Write};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use chonkfs_core::{Progress, ProgressState, SqueezeReport, Unit};
use indicatif::{
    HumanBytes, HumanDuration, MultiProgress, ProgressBar, ProgressDrawTarget, ProgressStyle,
};
use tracing_subscriber::fmt::MakeWriter;

/// How a bar is redrawn and a non-terminal line repeated.
const REDRAW: Duration = Duration::from_millis(100);
const PLAIN_EVERY: Duration = Duration::from_secs(5);

/// How much the user asked to hear.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Verbosity {
    /// `-q`: errors only.
    Quiet,
    /// Results, steps, progress and warnings.
    Normal,
    /// `-v` and more: also logs at info (1), debug (2) or trace (3+).
    Verbose(u8),
}

impl Verbosity {
    pub fn from_flags(verbose: u8, quiet: bool) -> Self {
        match (quiet, verbose) {
            (true, _) => Self::Quiet,
            (false, 0) => Self::Normal,
            (false, n) => Self::Verbose(n),
        }
    }

    /// The default `tracing` filter for this verbosity.
    pub fn log_filter(self) -> &'static str {
        match self {
            Self::Quiet => "error",
            Self::Normal => "warn",
            Self::Verbose(1) => "info",
            Self::Verbose(2) => "debug",
            Self::Verbose(_) => "trace",
        }
    }
}

/// The process's output settings.
pub(crate) struct Ui {
    verbosity: Verbosity,
    /// stderr is a terminal: draw bars.
    interactive: bool,
    bars: MultiProgress,
}

static UI: OnceLock<Ui> = OnceLock::new();

/// Sets the output settings; the first call wins.
pub(crate) fn init(verbosity: Verbosity) -> &'static Ui {
    UI.get_or_init(|| {
        let interactive = io::stderr().is_terminal() && verbosity != Verbosity::Quiet;
        let target = if interactive {
            ProgressDrawTarget::stderr_with_hz(10)
        } else {
            ProgressDrawTarget::hidden()
        };
        Ui {
            verbosity,
            interactive,
            bars: MultiProgress::with_draw_target(target),
        }
    })
}

/// The output settings ([`init`]'s, or the defaults before it ran).
pub(crate) fn ui() -> &'static Ui {
    init(Verbosity::Normal)
}

/// Prints a result line to stdout unless `-q`.
#[macro_export]
macro_rules! out {
    ($($arg:tt)*) => {
        $crate::ui::ui().result(format_args!($($arg)*))
    };
}

/// Prints a step line ("what I'm doing") to stderr unless `-q`.
#[macro_export]
macro_rules! step {
    ($($arg:tt)*) => {
        $crate::ui::ui().step(format_args!($($arg)*))
    };
}

impl Ui {
    pub fn verbosity(&self) -> Verbosity {
        self.verbosity
    }

    pub fn result(&self, line: std::fmt::Arguments<'_>) {
        if self.verbosity == Verbosity::Quiet {
            return;
        }
        self.bars.suspend(|| {
            let mut out = io::stdout().lock();
            let _ = writeln!(out, "{line}");
            let _ = out.flush();
        });
    }

    pub fn step(&self, line: std::fmt::Arguments<'_>) {
        if self.verbosity == Verbosity::Quiet {
            return;
        }
        self.write_err(&format!("• {line}\n"));
    }

    /// Prints a warning line to stderr unless `-q`: something the user should
    /// know that doesn't stop the command.
    pub fn warning(&self, line: std::fmt::Arguments<'_>) {
        if self.verbosity == Verbosity::Quiet {
            return;
        }
        self.write_err(&format!("warning: {line}\n"));
    }

    /// Prints `line` to stderr, `-q` or not, and takes the bars away for good:
    /// for a thread about to end the process while another draws.
    pub fn last_words(&self, line: std::fmt::Arguments<'_>) {
        let _ = self.bars.clear();
        self.bars.set_draw_target(ProgressDrawTarget::hidden());
        let _ = writeln!(io::stderr().lock(), "{line}");
    }

    fn write_err(&self, text: &str) {
        self.bars.suspend(|| {
            let _ = io::stderr().lock().write_all(text.as_bytes());
        });
    }

    /// Runs `op`, showing `progress` while it runs, and a closing line with
    /// the time it took. `what` names the operation ("squeeze").
    pub fn track<T>(&self, what: &str, progress: &Progress, op: impl FnOnce() -> T) -> T {
        if self.verbosity == Verbosity::Quiet {
            return op();
        }
        let start = Instant::now();
        let done = AtomicBool::new(false);
        let res = std::thread::scope(|s| {
            s.spawn(|| {
                if self.interactive {
                    self.draw_bar(what, progress, &done);
                } else {
                    self.draw_plain(what, progress, &done, start);
                }
            });
            // Set on unwind too: if `op` panics, the scope still waits for
            // the drawer, which would otherwise redraw forever.
            let _stop = StopOnDrop(&done);
            op()
        });
        self.step(format_args!(
            "{what} took {}",
            HumanDuration(start.elapsed())
        ));
        res
    }

    /// A live bar (known total) or spinner, redrawn until `done`.
    fn draw_bar(&self, what: &str, progress: &Progress, done: &AtomicBool) {
        let bar = self.bars.add(ProgressBar::new_spinner());
        bar.set_style(style(false, Unit::Items));
        bar.set_prefix(format!("{what}: starting"));
        let mut shape = None;
        while !done.load(Ordering::Acquire) {
            let s = progress.snapshot();
            let now = (s.phase, s.total.is_some(), s.unit);
            if !s.phase.is_empty() && shape != Some(now) {
                bar.set_style(style(s.total.is_some(), s.unit));
                bar.set_prefix(s.phase);
                bar.reset_elapsed();
                bar.reset_eta();
                shape = Some(now);
            }
            if let Some(t) = s.total {
                bar.set_length(t.max(s.done));
            }
            bar.set_position(s.done);
            bar.set_message(detail(&s));
            std::thread::sleep(REDRAW);
        }
        bar.finish_and_clear();
        self.bars.remove(&bar);
    }

    /// A line at each new phase and every [`PLAIN_EVERY`], until `done`.
    fn draw_plain(&self, what: &str, progress: &Progress, done: &AtomicBool, start: Instant) {
        let mut phase = "";
        let mut last = Instant::now();
        while !done.load(Ordering::Acquire) {
            let s = progress.snapshot();
            if !s.phase.is_empty() && (s.phase != phase || last.elapsed() >= PLAIN_EVERY) {
                phase = s.phase;
                last = Instant::now();
                self.write_err(&format!(
                    "  [{what} {}] {}\n",
                    HumanDuration(start.elapsed()),
                    plain_line(&s)
                ));
            }
            std::thread::sleep(REDRAW);
        }
    }
}

/// Runs `op`, handing `show` the state of `progress` every `every` while it
/// runs: for output other than a bar or a line for people.
pub(crate) fn watch<T>(
    progress: &Progress,
    every: Duration,
    show: impl Fn(&ProgressState) + Sync,
    op: impl FnOnce() -> T,
) -> T {
    let done = AtomicBool::new(false);
    std::thread::scope(|s| {
        s.spawn(|| {
            let mut next = Instant::now();
            while !done.load(Ordering::Acquire) {
                if Instant::now() >= next {
                    show(&progress.snapshot());
                    next = Instant::now() + every;
                }
                // Short, so that a quick `op` isn't kept waiting.
                std::thread::sleep(every.min(Duration::from_millis(20)));
            }
        });
        let _stop = StopOnDrop(&done);
        op()
    })
}

/// Sets the flag when dropped, so a panic in the tracked operation also
/// ends the drawer thread the scope is waiting for.
struct StopOnDrop<'a>(&'a AtomicBool);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

fn style(with_total: bool, unit: Unit) -> ProgressStyle {
    let template = match (with_total, unit) {
        (true, Unit::Bytes) => {
            "{spinner:.cyan} {prefix:.bold} [{bar:28.cyan/blue}] {bytes}/{total_bytes} \
             {binary_bytes_per_sec} ETA {eta} {wide_msg}"
        }
        (true, Unit::Items) => {
            "{spinner:.cyan} {prefix:.bold} [{bar:28.cyan/blue}] {pos}/{len} ETA {eta} {wide_msg}"
        }
        (false, Unit::Bytes) => "{spinner:.cyan} {prefix:.bold} {bytes} {elapsed} {wide_msg}",
        (false, Unit::Items) => "{spinner:.cyan} {prefix:.bold} {pos} {elapsed} {wide_msg}",
    };
    ProgressStyle::with_template(template)
        .unwrap_or_else(|_| ProgressStyle::default_spinner())
        .progress_chars("=> ")
}

/// The bar's message: the phase's note, or the running squeeze totals.
fn detail(s: &ProgressState) -> String {
    if let Some(note) = &s.note {
        return note.clone();
    }
    s.squeeze.as_ref().map(squeeze_line).unwrap_or_default()
}

/// `→ 41.2 MiB stored, 3.1x, 812 dups`
pub(crate) fn squeeze_line(r: &SqueezeReport) -> String {
    let mut line = format!("→ {} stored", HumanBytes(r.bytes_stored));
    if r.bytes_stored > 0 {
        let _ = write!(line, ", {}", ratio(r.bytes_in, r.bytes_stored));
    }
    if r.dedup_hits > 0 {
        let _ = write!(line, ", {} dup units", r.dedup_hits);
    }
    line
}

fn plain_line(s: &ProgressState) -> String {
    let amount = |n: u64| match s.unit {
        Unit::Bytes => HumanBytes(n).to_string(),
        Unit::Items => n.to_string(),
    };
    let mut line = format!("{} {}", s.phase, amount(s.done));
    if let Some(t) = s.total.filter(|&t| t > 0) {
        let pct = s.done.saturating_mul(100) / t;
        let _ = write!(line, " of {} ({}%)", amount(t), pct.min(100));
    }
    let more = detail(s);
    if !more.is_empty() {
        let _ = write!(line, " {more}");
    }
    line
}

/// `3.21x`: `input` bytes per `stored` byte.
pub(crate) fn ratio(input: u64, stored: u64) -> String {
    if stored == 0 {
        return "-".into();
    }
    // Display only: the precision of f64 is plenty for a ratio.
    let r = input as f64 / stored as f64;
    format!("{r:.2}x")
}

/// `1.4 GiB`.
pub(crate) fn bytes(n: u64) -> String {
    HumanBytes(n).to_string()
}

/// `2 minutes`.
pub(crate) fn duration(d: Duration) -> String {
    HumanDuration(d).to_string()
}

/// Where `tracing` writes: stderr, with the bars suspended per line.
#[derive(Clone, Copy)]
pub(crate) struct LogWriter;

/// One log event, written when dropped.
pub(crate) struct LogLine(Vec<u8>);

impl Write for LogLine {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for LogLine {
    fn drop(&mut self) {
        let line = std::mem::take(&mut self.0);
        ui().bars.suspend(|| {
            let _ = io::stderr().lock().write_all(&line);
        });
    }
}

impl<'a> MakeWriter<'a> for LogWriter {
    type Writer = LogLine;

    fn make_writer(&'a self) -> Self::Writer {
        LogLine(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verbosity_maps_to_log_levels() {
        assert_eq!(Verbosity::from_flags(0, true).log_filter(), "error");
        assert_eq!(Verbosity::from_flags(3, true).log_filter(), "error");
        assert_eq!(Verbosity::from_flags(0, false).log_filter(), "warn");
        assert_eq!(Verbosity::from_flags(1, false).log_filter(), "info");
        assert_eq!(Verbosity::from_flags(2, false).log_filter(), "debug");
        assert_eq!(Verbosity::from_flags(9, false).log_filter(), "trace");
    }

    #[test]
    fn ratios_and_plain_lines() {
        assert_eq!(ratio(10, 0), "-");
        assert_eq!(ratio(321, 100), "3.21x");
        let s = ProgressState {
            phase: "squeezing",
            done: 50,
            total: Some(200),
            unit: Unit::Items,
            squeeze: None,
            note: None,
        };
        assert_eq!(plain_line(&s), "squeezing 50 of 200 (25%)");
        let over = ProgressState {
            done: 300,
            ..s.clone()
        };
        assert_eq!(plain_line(&over), "squeezing 300 of 200 (100%)");
        let noted = ProgressState {
            note: Some("pass 2".into()),
            total: None,
            ..s
        };
        assert_eq!(plain_line(&noted), "squeezing 50 pass 2");
    }
}
