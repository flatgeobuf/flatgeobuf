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
    /// Key of an index on several columns: components in the byte comparable encoding of
    /// [`composite_component`], compared as bytes.
    Composite,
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
            KeyKind::Utf8 | KeyKind::Composite => true,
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
        KeyKind::Utf8 | KeyKind::Composite => a.cmp(b),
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
        KeyKind::Composite => fail("a composite key is built from the keys of its columns"),
    }
}

/// Append the byte comparable form of `key`, the key of a column of `kind` as built by
/// [`key_from_raw`] or [`key_from_query`], to the key of a composite index (spec section 8).
///
/// Comparing the results as bytes orders the values the way [`cmp_keys`] orders the keys of
/// `kind`, and a component is self delimiting, so a composite key is the concatenation of its
/// components and a prefix of components is a prefix of bytes.
pub(crate) fn composite_component(kind: KeyKind, key: &[u8], out: &mut Vec<u8>) -> Result<()> {
    match kind {
        KeyKind::Bool => out.push(key[0]),
        KeyKind::Unsigned(_) => out.extend(key.iter().rev()),
        KeyKind::Signed(_) => {
            let at = out.len();
            out.extend(key.iter().rev());
            out[at] ^= 0x80;
        }
        KeyKind::Float32 => {
            let bits = u32::from_le_bytes([key[0], key[1], key[2], key[3]]);
            let ordered = if bits >> 31 == 1 {
                !bits
            } else {
                bits ^ (1 << 31)
            };
            out.extend(ordered.to_be_bytes());
        }
        KeyKind::Float64 => {
            let bits = le_u64(key);
            let ordered = if bits >> 63 == 1 {
                !bits
            } else {
                bits ^ (1 << 63)
            };
            out.extend(ordered.to_be_bytes());
        }
        KeyKind::Utf8 => {
            for &b in key {
                out.push(b);
                if b == 0 {
                    out.push(0xFF);
                }
            }
            out.extend([0, 1]);
        }
        KeyKind::DateTime => {
            out.extend(((le_i64(&key[..8]) as u64) ^ (1 << 63)).to_be_bytes());
            out.extend(le_u64(&key[8..12]).to_be_bytes()[4..].iter());
        }
        KeyKind::Composite => return fail("a composite key cannot be a component"),
    }
    Ok(())
}

/// The smallest byte string that is greater than every string that starts with `prefix`, or
/// `None` if there is none (`prefix` is empty or all `0xFF`).
pub(crate) fn prefix_successor(prefix: &[u8]) -> Option<Vec<u8>> {
    let end = prefix.iter().rposition(|&b| b != 0xFF)?;
    let mut out = prefix[..=end].to_vec();
    out[end] += 1;
    Some(out)
}

/// A bound on key bytes.
pub(crate) type ByteBound = std::ops::Bound<Vec<u8>>;

/// Bounds on the keys of a composite index for the features whose first components equal
/// `prefix` and, if `range` is given, whose next component is within it. `None` if no key can
/// be within them.
///
/// A key stops at the first column without a value, so the key that is exactly `prefix` belongs
/// to a feature without a value for the next column: it is in a prefix scan, and not in a range.
pub(crate) fn composite_bounds(
    prefix: &[u8],
    range: Option<(&ByteBound, &ByteBound)>,
) -> Option<(ByteBound, ByteBound)> {
    use std::ops::Bound::{Excluded, Included, Unbounded};
    let with = |x: &[u8]| [prefix, x].concat();
    let after = |x: &[u8]| prefix_successor(x).map_or(Unbounded, Excluded);
    let Some((lower, upper)) = range else {
        return Some((Included(prefix.to_vec()), after(prefix)));
    };
    let lo = match lower {
        // The smallest key that is longer than the prefix.
        Unbounded => Included(with(&[0])),
        Included(x) => Included(with(x)),
        // Skip the keys that continue after the excluded value, too.
        Excluded(x) => Included(prefix_successor(&with(x))?),
    };
    let hi = match upper {
        Unbounded => after(prefix),
        Included(x) => after(&with(x)),
        Excluded(x) => Excluded(with(x)),
    };
    Some((lo, hi))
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

#[cfg(test)]
mod composite_tests {
    use super::*;
    use std::ops::Bound;

    fn comp(kind: KeyKind, key: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        composite_component(kind, key, &mut out).unwrap();
        out
    }

    /// Byte order of the components is the order of `cmp_keys`, for values of each type.
    #[test]
    fn component_bytes_order_like_the_keys() {
        let i64s = [i64::MIN, -300, -1, 0, 1, 255, 256, i64::MAX];
        let keys: Vec<Vec<u8>> = i64s.iter().map(|v| v.to_le_bytes().to_vec()).collect();
        check(KeyKind::Signed(8), &keys);
        let i16s: Vec<Vec<u8>> = [-32768i16, -1, 0, 1, 32767]
            .iter()
            .map(|v| v.to_le_bytes().to_vec())
            .collect();
        check(KeyKind::Signed(2), &i16s);
        let u64s: Vec<Vec<u8>> = [0u64, 1, 255, 256, u64::MAX]
            .iter()
            .map(|v| v.to_le_bytes().to_vec())
            .collect();
        check(KeyKind::Unsigned(8), &u64s);
        let f64s = [
            f64::NEG_INFINITY,
            -1e300,
            -2.5,
            -0.0,
            0.0,
            1e-300,
            2.5,
            f64::INFINITY,
            f64::NAN,
        ];
        let keys: Vec<Vec<u8>> = f64s
            .iter()
            .map(|v| key_from_raw(KeyKind::Float64, &v.to_le_bytes()).unwrap())
            .collect();
        check(KeyKind::Float64, &keys);
        let f32s = [
            f32::NEG_INFINITY,
            -2.5,
            0.0,
            1e-30,
            2.5,
            f32::INFINITY,
            f32::NAN,
        ];
        let keys: Vec<Vec<u8>> = f32s
            .iter()
            .map(|v| key_from_raw(KeyKind::Float32, &v.to_le_bytes()).unwrap())
            .collect();
        check(KeyKind::Float32, &keys);
        let dts = [
            "1969-12-31T23:59:59.5Z",
            "1970-01-01T00:00:00Z",
            "1970-01-01T00:00:00.000000001Z",
            "2020-01-01T00:00:00Z",
            "2262-04-11T23:47:16Z",
        ];
        let keys: Vec<Vec<u8>> = dts
            .iter()
            .map(|s| parse_datetime(s).unwrap().to_vec())
            .collect();
        check(KeyKind::DateTime, &keys);
        check(KeyKind::Bool, &[vec![0], vec![1]]);
    }

    fn check(kind: KeyKind, keys: &[Vec<u8>]) {
        for a in keys {
            for b in keys {
                assert_eq!(
                    comp(kind, a).cmp(&comp(kind, b)),
                    cmp_keys(kind, a, b),
                    "{kind:?} {a:?} {b:?}"
                );
            }
        }
    }

    /// A string component is self delimiting and orders like the string, also with a zero byte,
    /// and when it is followed by another component.
    #[test]
    fn string_components_are_self_delimiting() {
        let words: [&[u8]; 8] = [b"", b"a", b"a\0", b"a\0b", b"a\x01", b"ab", b"b", b"\0"];
        for a in words {
            for b in words {
                assert_eq!(
                    comp(KeyKind::Utf8, a).cmp(&comp(KeyKind::Utf8, b)),
                    a.cmp(b)
                );
                // With a following component, the order is still that of the first string.
                for (x, y) in [(0u8, 255u8), (255, 0), (7, 7)] {
                    let mut ka = comp(KeyKind::Utf8, a);
                    ka.push(x);
                    let mut kb = comp(KeyKind::Utf8, b);
                    kb.push(y);
                    if a != b {
                        assert_eq!(ka.cmp(&kb), a.cmp(b), "{a:?} {b:?}");
                    }
                }
                // No component is a prefix of another unless they are equal.
                let (ca, cb) = (comp(KeyKind::Utf8, a), comp(KeyKind::Utf8, b));
                assert!(a == b || !cb.starts_with(&ca));
            }
        }
    }

    #[test]
    fn prefix_successor_is_the_next_string_after_the_prefix() {
        assert_eq!(prefix_successor(b"ab"), Some(b"ac".to_vec()));
        assert_eq!(prefix_successor(&[1, 0xFF]), Some(vec![2]));
        assert_eq!(prefix_successor(&[0xFF, 0xFF]), None);
        assert_eq!(prefix_successor(&[]), None);
    }

    /// `composite_bounds` against a brute force over all short byte strings.
    #[test]
    fn bounds_select_the_keys_of_the_query() {
        use Bound::{Excluded, Included, Unbounded};
        // Keys: a one byte first component, and an optional one byte second component.
        let vals = [0u8, 1, 2, 254, 255];
        let mut keys: Vec<Vec<u8>> = Vec::new();
        for &a in &vals {
            keys.push(vec![a]);
            for &b in &vals {
                keys.push(vec![a, b]);
                // Keys that continue with a third component after the range column.
                for &c in &[0u8, 255] {
                    keys.push(vec![a, b, c]);
                }
            }
        }
        let inside = |k: &[u8], lo: &Bound<Vec<u8>>, hi: &Bound<Vec<u8>>| {
            (match lo {
                Unbounded => true,
                Included(x) => k >= x.as_slice(),
                Excluded(x) => k > x.as_slice(),
            }) && (match hi {
                Unbounded => true,
                Included(x) => k <= x.as_slice(),
                Excluded(x) => k < x.as_slice(),
            })
        };
        let bounds: Vec<Bound<Vec<u8>>> = std::iter::once(Unbounded)
            .chain(vals.iter().map(|&v| Included(vec![v])))
            .chain(vals.iter().map(|&v| Excluded(vec![v])))
            .collect();
        for &a in &vals {
            let prefix = vec![a];
            // Equality on the first column only.
            let (lo, hi) = composite_bounds(&prefix, None).unwrap();
            for k in &keys {
                assert_eq!(
                    inside(k, &lo, &hi),
                    k.first() == Some(&a),
                    "prefix {a} key {k:?}"
                );
            }
            // A range on the second column. Keys that end after the prefix have no value for it.
            for l in &bounds {
                for h in &bounds {
                    let want = |k: &Vec<u8>| {
                        k.len() >= 2
                            && k[0] == a
                            && match l {
                                Unbounded => true,
                                Included(x) => k[1] >= x[0],
                                Excluded(x) => k[1] > x[0],
                            }
                            && match h {
                                Unbounded => true,
                                Included(x) => k[1] <= x[0],
                                Excluded(x) => k[1] < x[0],
                            }
                    };
                    match composite_bounds(&prefix, Some((l, h))) {
                        None => assert!(keys.iter().all(|k| !want(k)), "{a} {l:?} {h:?}"),
                        Some((lo, hi)) => {
                            for k in &keys {
                                assert_eq!(
                                    inside(k, &lo, &hi),
                                    want(k),
                                    "prefix {a} range {l:?}..{h:?} key {k:?}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }
}
