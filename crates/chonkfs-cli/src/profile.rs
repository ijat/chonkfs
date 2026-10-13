//! `chonkfs mount --profile`: per-request latency from the trace spans that
//! the adapter, core, meta and store open (`fuse`, `core.*`, `redb.*`,
//! `meta.*`, `store.*`).
//!
//! A [`tracing_subscriber::Layer`] times every span from creation to close
//! and folds the duration into a histogram per span name (plus the `op` field
//! for `fuse` spans). The report is written when the mount ends. Spans nest,
//! so totals overlap: `fuse write` includes the `core.write_txn` inside it.
//! Off unless asked for: without this layer the spans are disabled callsites
//! and cost an atomic load each.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use tracing::Subscriber;
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id};
use tracing_subscriber::Layer;
use tracing_subscriber::layer::Context;
use tracing_subscriber::registry::LookupSpan;

/// Log2 buckets of nanoseconds: bucket `i` holds durations below `2^i` ns.
const BUCKETS: usize = 40;

/// Shared profile data; cheap to clone. The layer writes, the report reads.
#[derive(Debug, Clone)]
pub(crate) struct Profile {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    started: Instant,
    stats: Mutex<HashMap<String, Stats>>,
}

#[derive(Debug, Clone)]
struct Stats {
    count: u64,
    total: Duration,
    max: Duration,
    buckets: [u64; BUCKETS],
}

impl Default for Stats {
    fn default() -> Self {
        Self {
            count: 0,
            total: Duration::ZERO,
            max: Duration::ZERO,
            buckets: [0; BUCKETS],
        }
    }
}

impl Stats {
    fn add(&mut self, d: Duration) {
        self.count += 1;
        self.total += d;
        self.max = self.max.max(d);
        let ns = u64::try_from(d.as_nanos()).unwrap_or(u64::MAX);
        let bucket = (u64::BITS - ns.leading_zeros()) as usize;
        self.buckets[bucket.min(BUCKETS - 1)] += 1;
    }

    /// Upper bound of the bucket holding the `q` quantile (within 2x).
    fn quantile(&self, q: f64) -> Duration {
        let rank = (self.count as f64 * q).ceil() as u64;
        let mut seen = 0;
        for (i, n) in self.buckets.iter().enumerate() {
            seen += n;
            if seen >= rank.max(1) {
                return Duration::from_nanos(1u64 << i).min(self.max);
            }
        }
        self.max
    }
}

impl Profile {
    pub(crate) fn new() -> Self {
        Self {
            inner: Arc::new(Inner {
                started: Instant::now(),
                stats: Mutex::new(HashMap::new()),
            }),
        }
    }

    /// The layer that feeds this profile.
    pub(crate) fn layer(&self) -> ProfileLayer {
        ProfileLayer {
            profile: self.clone(),
        }
    }

    fn record(&self, key: &str, d: Duration) {
        let mut stats = self
            .inner
            .stats
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match stats.get_mut(key) {
            Some(s) => s.add(d),
            None => stats.entry(key.to_owned()).or_default().add(d),
        }
    }

    /// A text table, slowest total first.
    pub(crate) fn report(&self) -> String {
        let wall = self.inner.started.elapsed();
        let stats = self
            .inner
            .stats
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let mut rows: Vec<_> = stats.into_iter().collect();
        rows.sort_by_key(|(_, s)| std::cmp::Reverse(s.total));
        let fuse_total: Duration = rows
            .iter()
            .filter(|(k, _)| k.starts_with("fuse "))
            .map(|(_, s)| s.total)
            .sum();
        let fuse_count: u64 = rows
            .iter()
            .filter(|(k, _)| k.starts_with("fuse "))
            .map(|(_, s)| s.count)
            .sum();
        let mut out = String::new();
        let _ = writeln!(
            out,
            "# chonkfs profile: {:.3} s mounted, {fuse_count} FUSE requests, {:.3} s inside them",
            wall.as_secs_f64(),
            fuse_total.as_secs_f64()
        );
        let _ = writeln!(
            out,
            "# spans nest: a row's total includes the rows it calls; p50/p99 are log2-bucket upper bounds"
        );
        let _ = writeln!(
            out,
            "{:<28} {:>10} {:>11} {:>10} {:>10} {:>10} {:>10}",
            "span", "count", "total_ms", "mean_us", "p50_us", "p99_us", "max_us"
        );
        let us = |d: Duration| d.as_secs_f64() * 1e6;
        for (key, s) in rows {
            let _ = writeln!(
                out,
                "{:<28} {:>10} {:>11.1} {:>10.1} {:>10.1} {:>10.1} {:>10.1}",
                key,
                s.count,
                s.total.as_secs_f64() * 1e3,
                us(s.total) / s.count.max(1) as f64,
                us(s.quantile(0.5)),
                us(s.quantile(0.99)),
                us(s.max)
            );
        }
        out
    }
}

/// Feeds a [`Profile`]; see the module docs.
#[derive(Debug)]
pub(crate) struct ProfileLayer {
    profile: Profile,
}

/// Per-span state kept in the span's extensions.
struct Timing {
    key: String,
    start: Instant,
}

/// Picks up a span's `op` field.
#[derive(Default)]
struct OpField(Option<String>);

impl Visit for OpField {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "op" {
            self.0 = Some(value.to_owned());
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "op" {
            self.0 = Some(format!("{value:?}"));
        }
    }
}

impl<S> Layer<S> for ProfileLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(id) else { return };
        let mut op = OpField::default();
        attrs.record(&mut op);
        let name = attrs.metadata().name();
        let key = match op.0 {
            Some(op) => format!("{name} {op}"),
            None => name.to_owned(),
        };
        span.extensions_mut().insert(Timing {
            key,
            start: Instant::now(),
        });
    }

    fn on_close(&self, id: Id, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(&id) else { return };
        if let Some(t) = span.extensions().get::<Timing>() {
            self.profile.record(&t.key, t.start.elapsed());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracing_subscriber::layer::SubscriberExt;

    #[test]
    fn spans_are_counted_per_name_and_op() {
        let profile = Profile::new();
        let subscriber = tracing_subscriber::registry().with(profile.layer());
        tracing::subscriber::with_default(subscriber, || {
            for op in ["lookup", "lookup", "write"] {
                let _s = tracing::trace_span!("fuse", op).entered();
                let _inner = tracing::trace_span!("core.write_txn").entered();
            }
        });
        let report = profile.report();
        let count = |key: &str| {
            report
                .lines()
                .find(|l| l.starts_with(&format!("{key} ")))
                .and_then(|l| l[28..].split_whitespace().next())
                .and_then(|n| n.parse::<u64>().ok())
        };
        assert_eq!(count("fuse lookup"), Some(2));
        assert_eq!(count("fuse write"), Some(1));
        assert_eq!(count("core.write_txn"), Some(3));
        assert!(report.contains("3 FUSE requests"), "{report}");
    }

    #[test]
    fn quantiles_land_in_the_right_bucket() {
        let mut s = Stats::default();
        for _ in 0..99 {
            s.add(Duration::from_micros(10));
        }
        s.add(Duration::from_millis(5));
        assert_eq!(s.quantile(0.5), Duration::from_nanos(16_384));
        assert_eq!(s.quantile(1.0), Duration::from_millis(5));
    }
}
