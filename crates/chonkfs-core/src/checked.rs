//! Checked iteration over redb rows that an image supplies.
//!
//! A redb scan returns whatever the image's B-tree holds: rows outside the
//! range asked for, out of order, repeated, or more of them than the format
//! allows. A scan that collects such rows grows without bound, and one that
//! uses a row before checking it acts on data that is not what its bounds
//! promised. [`Checked`] puts the one set of rules in front of every scan:
//! each key must lie inside the requested bounds, be strictly above the
//! previous one (redb's own `&[u8]` order, byte-wise), and, where the format
//! fixes how many rows a scan can meet, stay within that count. A refusal is
//! [`CoreError::Corrupt`], yielded in place of the offending row (so the row
//! never reaches the caller), and the scan then ends.

use std::ops::Bound;

use redb::{AccessGuard, Table};

use crate::error::{CoreError, Result};

/// A scan's key in bytes, whatever holds it (a redb guard, a slice, a `Vec`).
pub(crate) trait KeyBytes {
    fn key_bytes(&self) -> &[u8];
}

impl KeyBytes for AccessGuard<'_, &'static [u8]> {
    fn key_bytes(&self) -> &[u8] {
        self.value()
    }
}

impl KeyBytes for &[u8] {
    fn key_bytes(&self) -> &[u8] {
        self
    }
}

impl KeyBytes for Vec<u8> {
    fn key_bytes(&self) -> &[u8] {
        self
    }
}

/// What a scan may see: key bounds, strictly ascending order, and an optional
/// most number of rows. Pure, so it is tested without redb.
#[derive(Debug)]
pub(crate) struct KeyOrder {
    scan: String,
    lo: Bound<Vec<u8>>,
    hi: Bound<Vec<u8>>,
    /// The previous admitted key; one buffer reused for every row.
    prev: Vec<u8>,
    seen: u64,
    cap: Option<u64>,
}

fn own(b: Bound<&[u8]>) -> Bound<Vec<u8>> {
    match b {
        Bound::Included(k) => Bound::Included(k.to_vec()),
        Bound::Excluded(k) => Bound::Excluded(k.to_vec()),
        Bound::Unbounded => Bound::Unbounded,
    }
}

impl KeyOrder {
    /// A scan named `scan` (it appears in the error) over `bounds`, exactly the
    /// bounds handed to redb.
    pub(crate) fn new(scan: impl Into<String>, bounds: (Bound<&[u8]>, Bound<&[u8]>)) -> Self {
        Self {
            scan: scan.into(),
            lo: own(bounds.0),
            hi: own(bounds.1),
            prev: Vec::new(),
            seen: 0,
            cap: None,
        }
    }

    /// At most `rows` rows; the next one is refused.
    pub(crate) fn capped(mut self, rows: u64) -> Self {
        self.cap = Some(rows);
        self
    }

    fn corrupt(&self, what: impl std::fmt::Display) -> CoreError {
        CoreError::Corrupt(format!("{}: {what}", self.scan))
    }

    /// Accepts `key` as the next row of the scan, or says why it can't be.
    /// A refused key leaves the state as it was.
    pub(crate) fn admit(&mut self, key: &[u8]) -> Result<()> {
        let above_lo = match &self.lo {
            Bound::Included(b) => key >= b.as_slice(),
            Bound::Excluded(b) => key > b.as_slice(),
            Bound::Unbounded => true,
        };
        let below_hi = match &self.hi {
            Bound::Included(b) => key <= b.as_slice(),
            Bound::Excluded(b) => key < b.as_slice(),
            Bound::Unbounded => true,
        };
        if !above_lo || !below_hi {
            return Err(self.corrupt("a row outside the range scanned"));
        }
        if self.seen > 0 && key <= self.prev.as_slice() {
            return Err(self.corrupt("rows not in strictly ascending key order"));
        }
        if let Some(cap) = self.cap
            && self.seen >= cap
        {
            return Err(self.corrupt(format_args!("more than {cap} rows")));
        }
        self.prev.clear();
        self.prev.extend_from_slice(key);
        self.seen += 1;
        Ok(())
    }
}

/// An iterator over `(key, value)` results that yields a row only after its
/// key passed [`KeyOrder::admit`]. The first error, from the inner iterator or
/// from a refusal, is yielded once; the iterator then ends.
pub(crate) struct Checked<I> {
    inner: I,
    order: KeyOrder,
    done: bool,
}

impl<I> Checked<I> {
    pub(crate) fn new(inner: I, order: KeyOrder) -> Self {
        Self {
            inner,
            order,
            done: false,
        }
    }

    /// The wrapped iterator, to finish it (redb's `ExtractIf::close`).
    pub(crate) fn into_inner(self) -> I {
        self.inner
    }
}

/// Removes the rows of `table` in `range` one by one, in key order, handing
/// each to `each` once [`KeyOrder`] admitted it (`cap`: most rows, where the
/// format fixes one).
///
/// One cursor walk (redb's `extract_from_if`, which removes exactly the rows
/// it yields), so the scan stops at the first refused row or error from
/// `each` instead of walking on. The rows removed before that stay removed
/// only inside the write transaction: the caller must let an error abort it
/// (as `run_txn` and a dropped transaction do), which puts them back.
pub(crate) fn drain(
    table: &mut Table<'_, &'static [u8], &'static [u8]>,
    scan: impl Into<String>,
    range: (Bound<&[u8]>, Bound<&[u8]>),
    cap: Option<u64>,
    mut each: impl FnMut(&[u8], &[u8]) -> Result<()>,
) -> Result<()> {
    let mut order = KeyOrder::new(scan, range);
    if let Some(cap) = cap {
        order = order.capped(cap);
    }
    // `|_, _| true`: a predicate that keeps a row makes redb walk on past it,
    // unchecked; every row is yielded and judged here instead.
    let mut rows = Checked::new(
        table.extract_from_if::<&[u8], _>(range, |_, _| true)?,
        order,
    );
    for row in rows.by_ref() {
        let (k, v) = row?;
        each(k.value(), v.value())?;
    }
    rows.into_inner().close()?;
    Ok(())
}

impl<I, K, V, E> Iterator for Checked<I>
where
    I: Iterator<Item = std::result::Result<(K, V), E>>,
    K: KeyBytes,
    E: Into<CoreError>,
{
    type Item = Result<(K, V)>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let item = match self.inner.next()? {
            Ok((k, v)) => match self.order.admit(k.key_bytes()) {
                Ok(()) => return Some(Ok((k, v))),
                Err(e) => e,
            },
            Err(e) => e.into(),
        };
        self.done = true;
        Some(Err(item))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic)]

    use super::*;

    type Row = std::result::Result<(Vec<u8>, ()), CoreError>;

    fn rows(keys: &[&[u8]]) -> impl Iterator<Item = Row> + use<> {
        keys.iter()
            .map(|k| Ok((k.to_vec(), ())))
            .collect::<Vec<_>>()
            .into_iter()
    }

    fn run(order: KeyOrder, iter: impl Iterator<Item = Row>) -> Vec<Result<Vec<u8>>> {
        Checked::new(iter, order)
            .map(|r| r.map(|(k, ())| k))
            .collect()
    }

    fn unbounded() -> (Bound<&'static [u8]>, Bound<&'static [u8]>) {
        (Bound::Unbounded, Bound::Unbounded)
    }

    fn is_corrupt(r: &Result<Vec<u8>>) -> bool {
        matches!(r, Err(CoreError::Corrupt(_)))
    }

    #[test]
    fn rows_inside_the_bounds_in_order_pass() {
        let order = KeyOrder::new(
            "t",
            (Bound::Included(&b"b"[..]), Bound::Excluded(&b"e"[..])),
        );
        let out = run(order, rows(&[b"b", b"c", b"d"]));
        assert_eq!(out.len(), 3);
        assert!(out.iter().all(Result::is_ok));
    }

    #[test]
    fn bounds_are_honoured_exactly() {
        // Included low / excluded high.
        let b = || (Bound::Included(&b"b"[..]), Bound::Excluded(&b"d"[..]));
        assert!(run(KeyOrder::new("t", b()), rows(&[b"b"]))[0].is_ok());
        assert!(is_corrupt(&run(KeyOrder::new("t", b()), rows(&[b"a"]))[0]));
        assert!(is_corrupt(&run(KeyOrder::new("t", b()), rows(&[b"d"]))[0]));
        // Excluded low / included high.
        let b = || (Bound::Excluded(&b"b"[..]), Bound::Included(&b"d"[..]));
        assert!(is_corrupt(&run(KeyOrder::new("t", b()), rows(&[b"b"]))[0]));
        assert!(run(KeyOrder::new("t", b()), rows(&[b"d"]))[0].is_ok());
        assert!(is_corrupt(&run(KeyOrder::new("t", b()), rows(&[b"e"]))[0]));
        // A longer key sorts above its prefix: "bb" is inside [b, c).
        let b = (Bound::Included(&b"b"[..]), Bound::Excluded(&b"c"[..]));
        assert!(run(KeyOrder::new("t", b), rows(&[b"bb"]))[0].is_ok());
    }

    #[test]
    fn unbounded_both_ends_accept_any_key_including_empty() {
        let out = run(
            KeyOrder::new("t", unbounded()),
            rows(&[b"", b"\x00", b"\xff"]),
        );
        assert!(out.iter().all(Result::is_ok), "{out:?}");
    }

    #[test]
    fn an_empty_range_yields_nothing() {
        assert!(run(KeyOrder::new("t", unbounded()), rows(&[])).is_empty());
    }

    #[test]
    fn a_repeated_or_descending_key_is_refused_once_then_the_scan_ends() {
        for keys in [
            &[&b"a"[..], b"b", b"b", b"c"][..],
            &[&b"a"[..], b"c", b"b", b"d"][..],
        ] {
            let out = run(KeyOrder::new("t", unbounded()), rows(keys));
            assert_eq!(out.len(), 3, "{out:?}");
            assert!(out[0].is_ok() && out[1].is_ok());
            assert!(is_corrupt(&out[2]));
        }
    }

    #[test]
    fn the_row_past_the_cap_is_refused_before_it_is_yielded() {
        let out = run(
            KeyOrder::new("t", unbounded()).capped(2),
            rows(&[b"a", b"b", b"c", b"d"]),
        );
        assert_eq!(out.len(), 3);
        assert!(out[0].is_ok() && out[1].is_ok() && is_corrupt(&out[2]));
        // Exactly the cap is fine.
        let out = run(
            KeyOrder::new("t", unbounded()).capped(2),
            rows(&[b"a", b"b"]),
        );
        assert!(out.iter().all(Result::is_ok));
    }

    #[test]
    fn a_cap_of_zero_refuses_the_first_row_and_allows_an_empty_scan() {
        let out = run(KeyOrder::new("t", unbounded()).capped(0), rows(&[b"a"]));
        assert_eq!(out.len(), 1);
        assert!(is_corrupt(&out[0]));
        assert!(run(KeyOrder::new("t", unbounded()).capped(0), rows(&[])).is_empty());
    }

    #[test]
    fn an_inner_error_is_yielded_once_then_the_scan_ends() {
        let iter = vec![
            Ok((b"a".to_vec(), ())),
            Err(CoreError::Corrupt("inner".into())),
            Ok((b"b".to_vec(), ())),
        ]
        .into_iter();
        let out = run(KeyOrder::new("t", unbounded()), iter);
        assert_eq!(out.len(), 2);
        assert!(out[0].is_ok());
        assert!(matches!(&out[1], Err(CoreError::Corrupt(m)) if m == "inner"));
    }

    #[test]
    fn a_refusal_names_the_scan() {
        let out = run(
            KeyOrder::new("xattr scan of inode 7", unbounded()),
            rows(&[b"b", b"a"]),
        );
        assert!(
            matches!(&out[1], Err(CoreError::Corrupt(m)) if m.starts_with("xattr scan of inode 7"))
        );
    }

    #[test]
    fn a_refused_key_does_not_change_the_state() {
        let mut o = KeyOrder::new("t", (Bound::Included(&b"b"[..]), Bound::Unbounded));
        o.admit(b"c").unwrap();
        assert!(o.admit(b"a").is_err());
        assert!(o.admit(b"c").is_err());
        o.admit(b"d").unwrap();
    }

    #[test]
    fn once_a_scan_ended_it_stays_ended() {
        let mut it = Checked::new(rows(&[b"b", b"a", b"z"]), KeyOrder::new("t", unbounded()));
        assert!(it.next().unwrap().is_ok());
        assert!(it.next().unwrap().is_err());
        assert!(it.next().is_none());
        assert!(it.next().is_none());
    }
}
