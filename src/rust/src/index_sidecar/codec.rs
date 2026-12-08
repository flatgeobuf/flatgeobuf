//! Encoding helpers: varints, B-tree keys, DateTime parsing, case folding and trigrams.

use super::casefold_table::CASE_FOLD;
use crate::error::{Error, Result};
use crate::header_generated::ColumnType;
use std::cmp::Ordering;

pub(crate) fn fail<T>(msg: impl Into<String>) -> Result<T> {
    Err(Error::IndexSidecar(msg.into()))
}

fn bad(msg: &str) -> Error {
    Error::IndexSidecar(msg.to_string())
}

pub(crate) fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8 & 0x7f) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

pub(crate) fn varint_len(mut v: u64) -> usize {
    let mut n = 1;
    while v >= 0x80 {
        v >>= 7;
        n += 1;
    }
    n
}

pub(crate) fn get_varint(buf: &[u8], pos: &mut usize) -> Result<u64> {
    let mut v = 0u64;
    let mut shift = 0u32;
    loop {
        let b = *buf.get(*pos).ok_or_else(|| bad("truncated varint"))?;
        *pos += 1;
        if shift == 63 && b > 1 {
            return fail("varint overflows 64 bits");
        }
        v |= u64::from(b & 0x7f) << shift;
        if b & 0x80 == 0 {
            return Ok(v);
        }
        shift += 7;
        if shift > 63 {
            return fail("varint overflows 64 bits");
        }
    }
}

/// How the key bytes of an index are interpreted and ordered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KeyKind {
    Bool,
    Signed(usize),
    Unsigned(usize),
    Float32,
    Float64,
    Utf8,
    DateTime,
}

impl KeyKind {
    /// Key kind of a B-tree on a column type, `None` for unsupported types (Json, Binary).
    pub(crate) fn for_column(t: ColumnType) -> Option<KeyKind> {
        Some(match t {
            ColumnType::Bool => KeyKind::Bool,
            ColumnType::Byte => KeyKind::Signed(1),
            ColumnType::Short => KeyKind::Signed(2),
            ColumnType::Int => KeyKind::Signed(4),
            ColumnType::Long => KeyKind::Signed(8),
            ColumnType::UByte => KeyKind::Unsigned(1),
            ColumnType::UShort => KeyKind::Unsigned(2),
            ColumnType::UInt => KeyKind::Unsigned(4),
            ColumnType::ULong => KeyKind::Unsigned(8),
            ColumnType::Float => KeyKind::Float32,
            ColumnType::Double => KeyKind::Float64,
            ColumnType::String => KeyKind::Utf8,
            ColumnType::DateTime => KeyKind::DateTime,
            _ => return None,
        })
    }

    pub(crate) fn valid_len(self, n: usize) -> bool {
        match self {
            KeyKind::Bool => n == 1,
            KeyKind::Signed(w) | KeyKind::Unsigned(w) => n == w,
            KeyKind::Float32 => n == 4,
            KeyKind::Float64 => n == 8,
            KeyKind::DateTime => n == 12,
            KeyKind::Utf8 => true,
        }
    }
}

/// A value to look up in a B-tree index.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum KeyValue<'a> {
    /// For Byte, Short, Int and Long columns.
    Int(i64),
    /// For UByte, UShort, UInt and ULong columns.
    UInt(u64),
    /// For Float and Double columns.
    Float(f64),
    Bool(bool),
    /// For String columns.
    Str(&'a str),
    /// For DateTime columns, an RFC 3339 string.
    DateTime(&'a str),
}

fn le_u64(b: &[u8]) -> u64 {
    let mut x = [0u8; 8];
    x[..b.len()].copy_from_slice(b);
    u64::from_le_bytes(x)
}

fn le_i64(b: &[u8]) -> i64 {
    let s = (64 - 8 * b.len()) as u32;
    ((le_u64(b) << s) as i64) >> s
}

fn cmp_f64(x: f64, y: f64) -> Ordering {
    match (x.is_nan(), y.is_nan()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        _ => x.partial_cmp(&y).unwrap_or(Ordering::Equal),
    }
}

/// Compare two keys of `kind`. Keys must satisfy `KeyKind::valid_len`.
pub(crate) fn cmp_keys(kind: KeyKind, a: &[u8], b: &[u8]) -> Ordering {
    match kind {
        KeyKind::Bool | KeyKind::Unsigned(_) => le_u64(a).cmp(&le_u64(b)),
        KeyKind::Signed(_) => le_i64(a).cmp(&le_i64(b)),
        KeyKind::Float32 => {
            let f = |k: &[u8]| f64::from(f32::from_le_bytes([k[0], k[1], k[2], k[3]]));
            cmp_f64(f(a), f(b))
        }
        KeyKind::Float64 => {
            let f = |k: &[u8]| f64::from_le_bytes([k[0], k[1], k[2], k[3], k[4], k[5], k[6], k[7]]);
            cmp_f64(f(a), f(b))
        }
        KeyKind::Utf8 => a.cmp(b),
        KeyKind::DateTime => {
            (le_i64(&a[..8]), le_u64(&a[8..12])).cmp(&(le_i64(&b[..8]), le_u64(&b[8..12])))
        }
    }
}

fn norm_f64(x: f64) -> f64 {
    if x.is_nan() {
        f64::from_bits(0x7FF8_0000_0000_0000)
    } else if x == 0.0 {
        0.0
    } else {
        x
    }
}

fn norm_f32(x: f32) -> f32 {
    if x.is_nan() {
        f32::from_bits(0x7FC0_0000)
    } else if x == 0.0 {
        0.0
    } else {
        x
    }
}

/// Key bytes for the raw property bytes of a feature.
pub(crate) fn key_from_raw(kind: KeyKind, raw: &[u8]) -> Result<Vec<u8>> {
    match kind {
        KeyKind::Bool => match raw {
            [v] => Ok(vec![u8::from(*v != 0)]),
            _ => fail("bad Bool value"),
        },
        KeyKind::Signed(w) | KeyKind::Unsigned(w) => {
            if raw.len() != w {
                return fail("bad integer value length");
            }
            Ok(raw.to_vec())
        }
        KeyKind::Float32 => {
            let a: [u8; 4] = raw.try_into().map_err(|_| bad("bad Float value"))?;
            Ok(norm_f32(f32::from_le_bytes(a)).to_le_bytes().to_vec())
        }
        KeyKind::Float64 => {
            let a: [u8; 8] = raw.try_into().map_err(|_| bad("bad Double value"))?;
            Ok(norm_f64(f64::from_le_bytes(a)).to_le_bytes().to_vec())
        }
        KeyKind::Utf8 => {
            std::str::from_utf8(raw).map_err(|_| bad("String value is not UTF-8"))?;
            Ok(raw.to_vec())
        }
        KeyKind::DateTime => {
            let s = std::str::from_utf8(raw).map_err(|_| bad("DateTime value is not UTF-8"))?;
            Ok(parse_datetime(s)?.to_vec())
        }
    }
}

/// True if the key is within the bounds. The index and the check on a feature use this one test.
pub(crate) fn within_bounds(
    kind: KeyKind,
    key: &[u8],
    lo: &std::ops::Bound<Vec<u8>>,
    hi: &std::ops::Bound<Vec<u8>>,
) -> bool {
    use std::ops::Bound;
    let above = match lo {
        Bound::Unbounded => true,
        Bound::Included(k) => cmp_keys(kind, key, k) != Ordering::Less,
        Bound::Excluded(k) => cmp_keys(kind, key, k) == Ordering::Greater,
    };
    let below = match hi {
        Bound::Unbounded => true,
        Bound::Included(k) => cmp_keys(kind, key, k) != Ordering::Greater,
        Bound::Excluded(k) => cmp_keys(kind, key, k) == Ordering::Less,
    };
    above && below
}

/// Fixed width size of a property value, or `None` for length prefixed values.
pub(crate) fn fixed_size(t: ColumnType) -> Option<usize> {
    Some(match t {
        ColumnType::Byte | ColumnType::UByte | ColumnType::Bool => 1,
        ColumnType::Short | ColumnType::UShort => 2,
        ColumnType::Int | ColumnType::UInt | ColumnType::Float => 4,
        ColumnType::Long | ColumnType::ULong | ColumnType::Double => 8,
        _ => return None,
    })
}

/// Call `f(column_index, raw_value_bytes)` for each property of a feature, the way the writer
/// reads them when it builds a key, so a value is read the same way when it is checked.
pub(crate) fn scan_properties(
    types: &[ColumnType],
    props: &[u8],
    mut f: impl FnMut(usize, &[u8]) -> Result<()>,
) -> Result<()> {
    let mut pos = 0usize;
    // Same loop condition as the property reader: tolerate one trailing byte.
    while pos + 1 < props.len() {
        let idx = u16::from_le_bytes([props[pos], props[pos + 1]]) as usize;
        pos += 2;
        let t = *types
            .get(idx)
            .ok_or_else(|| Error::IndexSidecar("property column out of range".into()))?;
        let len = match fixed_size(t) {
            Some(n) => n,
            None => {
                let b = props
                    .get(pos..pos + 4)
                    .ok_or_else(|| Error::IndexSidecar("truncated property".into()))?;
                pos += 4;
                u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize
            }
        };
        let end = pos.checked_add(len).filter(|&e| e <= props.len());
        let Some(end) = end else {
            return fail("property runs past the end of the feature");
        };
        f(idx, &props[pos..end])?;
        pos = end;
    }
    Ok(())
}

/// Key bytes for a query value.
pub(crate) fn key_from_query(kind: KeyKind, v: KeyValue) -> Result<Vec<u8>> {
    match (kind, v) {
        (KeyKind::Signed(w), KeyValue::Int(x)) => {
            if w < 8 {
                let lim = 1i64 << (8 * w - 1);
                if x < -lim || x >= lim {
                    return fail("integer out of range for the column type");
                }
            }
            Ok(x.to_le_bytes()[..w].to_vec())
        }
        (KeyKind::Unsigned(w), KeyValue::UInt(x)) => {
            if w < 8 && x >= 1u64 << (8 * w) {
                return fail("integer out of range for the column type");
            }
            Ok(x.to_le_bytes()[..w].to_vec())
        }
        (KeyKind::Bool, KeyValue::Bool(b)) => Ok(vec![u8::from(b)]),
        (KeyKind::Float32, KeyValue::Float(x)) => Ok(norm_f32(x as f32).to_le_bytes().to_vec()),
        (KeyKind::Float64, KeyValue::Float(x)) => Ok(norm_f64(x).to_le_bytes().to_vec()),
        (KeyKind::Utf8, KeyValue::Str(s)) => Ok(s.as_bytes().to_vec()),
        (KeyKind::DateTime, KeyValue::DateTime(s)) => Ok(parse_datetime(s)?.to_vec()),
        _ => fail("query value does not match the column type"),
    }
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn days_in_month(y: i64, m: i64) -> i64 {
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    match m {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Parse `YYYY-MM-DDTHH:MM:SS[.f{1,9}][Z|+HH[:MM]|-HH[:MM]]` into i64 seconds since the
/// epoch and u32 nanoseconds (little-endian). A value without a zone is read as UTC.
pub(crate) fn parse_datetime(s: &str) -> Result<[u8; 12]> {
    let err = || Error::IndexSidecar(format!("cannot parse DateTime value {s:?}"));
    let b = s.as_bytes();
    let digits = |from: usize, to: usize| -> Option<i64> {
        let sl = b.get(from..to)?;
        if sl.iter().all(u8::is_ascii_digit) {
            Some(sl.iter().fold(0i64, |a, c| a * 10 + i64::from(c - b'0')))
        } else {
            None
        }
    };
    let sep = |i: usize, c: u8| -> Option<()> { (b.get(i).copied() == Some(c)).then_some(()) };
    let y = digits(0, 4).ok_or_else(err)?;
    sep(4, b'-').ok_or_else(err)?;
    let mo = digits(5, 7).ok_or_else(err)?;
    sep(7, b'-').ok_or_else(err)?;
    let d = digits(8, 10).ok_or_else(err)?;
    if !matches!(b.get(10).copied(), Some(b'T') | Some(b' ')) {
        return Err(err());
    }
    let h = digits(11, 13).ok_or_else(err)?;
    sep(13, b':').ok_or_else(err)?;
    let mi = digits(14, 16).ok_or_else(err)?;
    sep(16, b':').ok_or_else(err)?;
    let sec = digits(17, 19).ok_or_else(err)?;
    let mut pos = 19;
    let mut nanos = 0i64;
    if b.get(pos).copied() == Some(b'.') {
        let start = pos + 1;
        let mut end = start;
        while end < b.len() && b[end].is_ascii_digit() {
            end += 1;
        }
        let n = end - start;
        if n == 0 {
            return Err(err());
        }
        if n > 9 {
            return fail("DateTime has more than nanosecond precision");
        }
        nanos = digits(start, end).ok_or_else(err)?;
        for _ in n..9 {
            nanos *= 10;
        }
        pos = end;
    }
    let mut off = 0i64;
    match b.get(pos).copied() {
        None => {}
        Some(b'Z') | Some(b'z') => pos += 1,
        Some(sg) if sg == b'+' || sg == b'-' => {
            let hh = digits(pos + 1, pos + 3).ok_or_else(err)?;
            let mut p = pos + 3;
            let mut mm = 0;
            if b.get(p).copied() == Some(b':') {
                mm = digits(p + 1, p + 3).ok_or_else(err)?;
                p += 3;
            } else if b.get(p).is_some_and(u8::is_ascii_digit) {
                mm = digits(p, p + 2).ok_or_else(err)?;
                p += 2;
            }
            if hh > 23 || mm > 59 {
                return Err(err());
            }
            off = (hh * 3600 + mm * 60) * if sg == b'-' { -1 } else { 1 };
            pos = p;
        }
        _ => return Err(err()),
    }
    if pos != b.len() || !(1..=12).contains(&mo) || d < 1 || d > days_in_month(y, mo) {
        return Err(err());
    }
    if h > 23 || mi > 59 || sec > 59 {
        return Err(err());
    }
    let secs = days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60 + sec - off;
    let mut out = [0u8; 12];
    out[..8].copy_from_slice(&secs.to_le_bytes());
    out[8..].copy_from_slice(&(nanos as u32).to_le_bytes());
    Ok(out)
}

fn fold_char(c: char) -> char {
    match CASE_FOLD.binary_search_by_key(&(c as u32), |e| e.0) {
        Ok(i) => char::from_u32(CASE_FOLD[i].1).unwrap_or(c),
        Err(_) => c,
    }
}

/// SimpleCaseFold: Unicode simple case folding (status C and S), no other normalization.
pub(crate) fn case_fold(s: &str) -> String {
    s.chars().map(fold_char).collect()
}

/// The distinct trigrams (3 consecutive code points) of an already folded string, as UTF-8.
pub(crate) fn trigrams(folded: &str) -> Vec<Vec<u8>> {
    let mut idx: Vec<usize> = folded.char_indices().map(|(i, _)| i).collect();
    idx.push(folded.len());
    let n = idx.len() - 1;
    let mut out: Vec<Vec<u8>> = (0..n.saturating_sub(2))
        .map(|i| folded.as_bytes()[idx[i]..idx[i + 3]].to_vec())
        .collect();
    out.sort();
    out.dedup();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secs(s: &str) -> (i64, u32) {
        let b = parse_datetime(s).unwrap();
        (le_i64(&b[..8]), le_u64(&b[8..]) as u32)
    }

    #[test]
    fn varint_round_trip() {
        for v in [
            0u64,
            1,
            127,
            128,
            300,
            16_383,
            16_384,
            u64::from(u32::MAX),
            u64::MAX,
        ] {
            let mut buf = Vec::new();
            put_varint(&mut buf, v);
            assert_eq!(buf.len(), varint_len(v));
            let mut pos = 0;
            assert_eq!(get_varint(&buf, &mut pos).unwrap(), v);
            assert_eq!(pos, buf.len());
        }
        assert!(get_varint(&[0x80], &mut 0).is_err());
        assert!(get_varint(&[0xff; 10], &mut 0).is_err());
    }

    #[test]
    fn datetime() {
        assert_eq!(secs("1970-01-01T00:00:00Z"), (0, 0));
        assert_eq!(secs("1970-01-01T00:00:00"), (0, 0));
        assert_eq!(secs("1970-01-01T01:00:00+01:00"), (0, 0));
        assert_eq!(secs("1969-12-31T23:59:59.5Z"), (-1, 500_000_000));
        assert_eq!(secs("2000-03-01 00:00:00.000000001Z"), (951_868_800, 1));
        assert_eq!(secs("2024-02-29T12:00:00-0530"), (1_709_227_800, 0));
        assert!(parse_datetime("2023-02-29T00:00:00Z").is_err());
        assert!(parse_datetime("2023-01-01").is_err());
        assert!(parse_datetime("2023-01-01T00:00:00.1234567891Z").is_err());
    }

    #[test]
    fn float_keys() {
        let k = |x: f64| key_from_raw(KeyKind::Float64, &x.to_le_bytes()).unwrap();
        assert_eq!(k(-0.0), k(0.0));
        assert_eq!(k(f64::NAN), k(-f64::NAN));
        let c = |a: f64, b: f64| cmp_keys(KeyKind::Float64, &k(a), &k(b));
        assert_eq!(c(f64::INFINITY, f64::NAN), Ordering::Less);
        assert_eq!(c(f64::NAN, f64::NAN), Ordering::Equal);
        assert_eq!(c(-1.5, 2.0), Ordering::Less);
    }

    #[test]
    fn signed_order() {
        let k = |x: i64| key_from_query(KeyKind::Signed(2), KeyValue::Int(x)).unwrap();
        assert_eq!(cmp_keys(KeyKind::Signed(2), &k(-2), &k(1)), Ordering::Less);
        assert!(key_from_query(KeyKind::Signed(2), KeyValue::Int(40_000)).is_err());
        assert!(key_from_query(KeyKind::Unsigned(1), KeyValue::UInt(256)).is_err());
    }

    #[test]
    fn folding_and_trigrams() {
        assert_eq!(case_fold("Straße Ärger"), "straße ärger");
        assert_eq!(case_fold("ẞ"), "ß");
        let t = trigrams("abab");
        assert_eq!(t, vec![b"aba".to_vec(), b"bab".to_vec()]);
        assert!(trigrams("ab").is_empty());
        assert_eq!(trigrams("äöü"), vec!["äöü".as_bytes().to_vec()]);
    }
}
