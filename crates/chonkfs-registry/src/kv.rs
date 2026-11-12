//! The `key=value` text format every small chonkfs state file uses (registry
//! entries, status files, the apps' own records).
//!
//! One rule closes the whole class of "a value that holds the separator": the
//! encoder refuses what the decoder would read back differently, so
//! `decode(encode(x)) == x` for everything that encodes, and a decoder
//! returns exactly what an encoder was given, or an error. Lines end at `\n`
//! only; a `\r` anywhere is malformed, and values are kept byte for byte (no
//! trimming).

use std::collections::HashSet;

use thiserror::Error;

use crate::Error;

/// Why a text is not in the format (see [`decode`]).
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum Malformed {
    /// The text holds a `\r`.
    #[error("it holds a carriage return")]
    CarriageReturn,
    /// The text is not empty and doesn't end with a line break.
    #[error("its last line has no line break")]
    NoFinalNewline,
    /// A line is empty.
    #[error("line {line} is empty")]
    EmptyLine {
        /// 1-based line number, within the record.
        line: usize,
    },
    /// A line has no `=`.
    #[error("line {line} has no `=`")]
    MissingSeparator {
        /// 1-based line number, within the record.
        line: usize,
    },
    /// A line starts with `=`.
    #[error("line {line} has an empty key")]
    EmptyKey {
        /// 1-based line number, within the record.
        line: usize,
    },
    /// A key occurs twice.
    #[error("key {key:?} occurs twice")]
    RepeatedKey {
        /// The repeated key.
        key: String,
    },
}

/// The pairs of one decoded record, in file order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Fields {
    pairs: Vec<(String, String)>,
}

impl Fields {
    /// The value of `key`, if present.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&str> {
        self.pairs
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    /// The value of `key` as a number; `None` when absent or not a `u64`.
    #[must_use]
    pub fn u64(&self, key: &str) -> Option<u64> {
        self.get(key)?.parse().ok()
    }

    /// The pairs in file order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.pairs.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }

    /// How many pairs there are.
    #[must_use]
    pub fn len(&self) -> usize {
        self.pairs.len()
    }

    /// Whether there are no pairs.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.pairs.is_empty()
    }
}

fn check_pairs(pairs: &[(&str, &str)]) -> Result<(), Error> {
    let mut seen = HashSet::new();
    for &(key, value) in pairs {
        if key.is_empty() || key.contains(['=', '\n', '\r']) {
            return Err(Error::BadKey { key: key.into() });
        }
        if value.contains(['\n', '\r']) {
            return Err(Error::BadValue { key: key.into() });
        }
        if !seen.insert(key) {
            return Err(Error::DuplicateKey { key: key.into() });
        }
    }
    Ok(())
}

fn push_pairs(out: &mut String, pairs: &[(&str, &str)]) {
    for (key, value) in pairs {
        out.push_str(key);
        out.push('=');
        out.push_str(value);
        out.push('\n');
    }
}

/// One `key=value\n` per pair, in order. Nothing is produced when a key is
/// empty or holds `=`, `\n` or `\r`, a value holds `\n` or `\r`, or a key
/// repeats.
pub fn encode(pairs: &[(&str, &str)]) -> Result<String, Error> {
    check_pairs(pairs)?;
    let mut out = String::new();
    push_pairs(&mut out, pairs);
    Ok(out)
}

/// Reads one record: `text` is empty or ends with `\n`, each line splits at
/// its first `=`, values are kept as they are.
pub fn decode(text: &str) -> Result<Fields, Malformed> {
    if text.is_empty() {
        return Ok(Fields::default());
    }
    if text.contains('\r') {
        return Err(Malformed::CarriageReturn);
    }
    let body = text.strip_suffix('\n').ok_or(Malformed::NoFinalNewline)?;
    let mut seen = HashSet::new();
    let mut pairs = Vec::new();
    for (i, line) in body.split('\n').enumerate() {
        let line_no = i + 1;
        if line.is_empty() {
            return Err(Malformed::EmptyLine { line: line_no });
        }
        let (key, value) = line
            .split_once('=')
            .ok_or(Malformed::MissingSeparator { line: line_no })?;
        if key.is_empty() {
            return Err(Malformed::EmptyKey { line: line_no });
        }
        if !seen.insert(key) {
            return Err(Malformed::RepeatedKey { key: key.into() });
        }
        pairs.push((key.to_owned(), value.to_owned()));
    }
    Ok(Fields { pairs })
}

/// Several records in one text, separated by one empty line. A record with no
/// pairs can't be told apart from a separator, so it is refused.
pub fn encode_records<'a, I, R>(records: I) -> Result<String, Error>
where
    I: IntoIterator<Item = R>,
    R: AsRef<[(&'a str, &'a str)]>,
{
    let mut out = String::new();
    for (i, record) in records.into_iter().enumerate() {
        let pairs = record.as_ref();
        if pairs.is_empty() {
            return Err(Error::EmptyRecord);
        }
        check_pairs(pairs)?;
        if i > 0 {
            out.push('\n');
        }
        push_pairs(&mut out, pairs);
    }
    Ok(out)
}

/// Reads the records of [`encode_records`], one result per record, so a bad
/// record never hides the good ones. A text that is not empty and doesn't end
/// with `\n` is one bad record.
#[must_use]
pub fn decode_records(text: &str) -> Vec<Result<Fields, Malformed>> {
    if text.is_empty() {
        return Vec::new();
    }
    let Some(body) = text.strip_suffix('\n') else {
        return vec![Err(Malformed::NoFinalNewline)];
    };
    body.split("\n\n")
        .map(|chunk| decode(&format!("{chunk}\n")))
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use proptest::prelude::*;

    use super::*;

    fn pairs(map: &BTreeMap<String, String>) -> Vec<(&str, &str)> {
        map.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect()
    }

    fn check_reads_back(text: &str) -> Result<(), TestCaseError> {
        if let Ok(fields) = decode(text) {
            let again: Vec<(&str, &str)> = fields.iter().collect();
            prop_assert_eq!(encode(&again).unwrap(), text);
        }
        let _ = decode_records(text);
        Ok(())
    }

    fn record() -> impl Strategy<Value = BTreeMap<String, String>> {
        proptest::collection::btree_map("[^=\n\r]{1,12}", "[^\n\r]{0,24}", 1..8)
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(512))]

        #[test]
        fn a_record_round_trips(map in record()) {
            let text = encode(&pairs(&map)).unwrap();
            let back = decode(&text).unwrap();
            prop_assert_eq!(back.iter().collect::<Vec<_>>(), pairs(&map));
        }

        #[test]
        fn records_round_trip(maps in proptest::collection::vec(record(), 0..5)) {
            let borrowed: Vec<Vec<(&str, &str)>> = maps.iter().map(pairs).collect();
            let text = encode_records(&borrowed).unwrap();
            let back = decode_records(&text);
            prop_assert_eq!(back.len(), maps.len());
            for (got, want) in back.iter().zip(&borrowed) {
                prop_assert_eq!(got.as_ref().unwrap().iter().collect::<Vec<_>>(), want.clone());
            }
        }

        #[test]
        fn decode_never_panics_and_what_it_reads_encodes_back(text in any::<String>()) {
            check_reads_back(&text)?;
        }

        #[test]
        fn line_shaped_noise_never_panics_and_what_decodes_encodes_back(
            text in "[a-c=\n\r ]{0,40}"
        ) {
            check_reads_back(&text)?;
        }
    }

    #[test]
    fn a_value_keeps_its_spaces_and_equals_signs() {
        let text = encode(&[("k", " a=b  ")]).unwrap();
        assert_eq!(text, "k= a=b  \n");
        assert_eq!(decode(&text).unwrap().get("k"), Some(" a=b  "));
    }

    #[test]
    fn malformed_texts_are_refused() {
        for bad in [
            "a=1\na=2\n",
            "a=1\r\n",
            "a=1",
            "\n",
            "=x\n",
            "a\n",
            "a=1\n\n",
        ] {
            assert!(decode(bad).is_err(), "{bad:?}");
        }
        assert_eq!(decode("").unwrap(), Fields::default());
    }

    #[test]
    fn unencodable_pairs_are_refused() {
        for bad in [
            vec![("", "x")],
            vec![("a=b", "x")],
            vec![("a\n", "x")],
            vec![("a\r", "x")],
            vec![("a", "x\ny")],
            vec![("a", "x\ry")],
            vec![("a", "1"), ("a", "2")],
        ] {
            assert!(encode(&bad).is_err(), "{bad:?}");
        }
        assert!(encode_records([Vec::<(&str, &str)>::new()]).is_err());
    }

    #[test]
    fn a_bad_record_does_not_hide_the_good_ones() {
        let got = decode_records("a=1\n\nb\n\nc=3\n");
        assert_eq!(got.len(), 3);
        assert_eq!(got[0].as_ref().unwrap().get("a"), Some("1"));
        assert_eq!(got[1], Err(Malformed::MissingSeparator { line: 1 }));
        assert_eq!(got[2].as_ref().unwrap().u64("c"), Some(3));
        assert_eq!(decode_records("a=1"), vec![Err(Malformed::NoFinalNewline)]);
        assert!(decode_records("").is_empty());
    }

    #[test]
    fn numbers_read_only_when_they_are_numbers() {
        let f = decode("a=7\nb=x\nc= 7\n").unwrap();
        assert_eq!(f.u64("a"), Some(7));
        assert_eq!(f.u64("b"), None);
        assert_eq!(f.u64("c"), None);
        assert_eq!(f.u64("missing"), None);
    }
}
