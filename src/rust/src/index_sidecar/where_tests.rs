//! Tests of `select`: the same queries as the TypeScript `where` tests, compared with a scan of
//! the rows the data file was generated from. The expected answers use comparisons written in
//! this file, not the code of the reader.

use super::*;
use crate::FgbFeature;
use crate::{ColumnType, FgbWriter, FgbWriterOptions, GeometryType};
use geozero::{ColumnValue, PropertyProcessor};
use std::collections::HashSet;
use std::io::Cursor;
use std::ops::Bound;
use std::sync::OnceLock;

const N: usize = 20_000;
const ALL: usize = usize::MAX;
const BASE: i64 = 1_577_836_800; // 2020-01-01T00:00:00Z

/// A small deterministic generator, so that failures can be reproduced.
pub(super) struct Rng(pub(super) u32);
impl Rng {
    pub(super) fn next(&mut self) -> f64 {
        self.0 = self.0.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        f64::from(self.0) / 4_294_967_296.0
    }
}

#[derive(Clone, Debug)]
struct Row {
    id: i32,
    cls: Option<i32>,
    flag: bool,
    grp: i16,
    u: u32,
    tag: Option<String>,
    name: String,
    val: Option<f64>,
    fl: f32,
    when: String,
    when_secs: i64,
    big: i64,
    ub: u8,
    by: i8,
    us: u16,
    ul: u64,
    plain: i32,
    dr: i32,
    flt: i32,
}

/// A column value of a generated feature.
pub(super) enum V<'a> {
    Byte(i8),
    UByte(u8),
    Bool(bool),
    Short(i16),
    UShort(u16),
    Int(i32),
    UInt(u32),
    Long(i64),
    ULong(u64),
    Float(f32),
    Double(f64),
    Str(&'a str),
    DateTime(&'a str),
}

impl<'a> V<'a> {
    fn column_value(&self) -> ColumnValue<'a> {
        match *self {
            V::Byte(x) => ColumnValue::Byte(x),
            V::UByte(x) => ColumnValue::UByte(x),
            V::Bool(x) => ColumnValue::Bool(x),
            V::Short(x) => ColumnValue::Short(x),
            V::UShort(x) => ColumnValue::UShort(x),
            V::Int(x) => ColumnValue::Int(x),
            V::UInt(x) => ColumnValue::UInt(x),
            V::Long(x) => ColumnValue::Long(x),
            V::ULong(x) => ColumnValue::ULong(x),
            V::Float(x) => ColumnValue::Float(x),
            V::Double(x) => ColumnValue::Double(x),
            V::Str(x) => ColumnValue::String(x),
            V::DateTime(x) => ColumnValue::DateTime(x),
        }
    }
}

/// A data file of points without a spatial index, and the offset of each feature.
pub(super) struct Data {
    pub(super) bytes: Vec<u8>,
    pub(super) offsets: Vec<u64>,
}

pub(super) fn build_data(columns: &[(&str, ColumnType)], rows: &[Vec<Option<V>>]) -> Data {
    let mut w = FgbWriter::create_with_options(
        "t",
        GeometryType::Point,
        FgbWriterOptions {
            write_index: false,
            ..Default::default()
        },
    )
    .unwrap();
    for (name, t) in columns {
        w.add_column(name, *t, |_, _| {});
    }
    for (i, row) in rows.iter().enumerate() {
        let g: geo_types::Geometry<f64> = geo_types::Point::new(i as f64, i as f64).into();
        w.add_feature_geom(g, |f| {
            for (c, v) in row.iter().enumerate() {
                if let Some(v) = v {
                    f.property(c, columns[c].0, &v.column_value()).unwrap();
                }
            }
        })
        .unwrap();
    }
    let mut bytes = Vec::new();
    w.write(&mut bytes).unwrap();
    // Walk the feature section independently of the sidecar code.
    let hsize = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
    let mut at = 12 + hsize;
    let start = at;
    let mut offsets = Vec::new();
    while at < bytes.len() {
        offsets.push((at - start) as u64);
        at += 4 + u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
    }
    assert_eq!(offsets.len(), rows.len());
    Data { bytes, offsets }
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// The instant written in the zone `minutes` east of UTC (`None` for Z).
fn format_instant(secs: i64, minutes: Option<i64>) -> String {
    let shifted = secs + minutes.unwrap_or(0) * 60;
    let (y, m, d) = civil_from_days(shifted.div_euclid(86_400));
    let rem = shifted.rem_euclid(86_400);
    let zone = match minutes {
        None => "Z".to_string(),
        Some(x) => format!(
            "{}{:02}:{:02}",
            if x < 0 { '-' } else { '+' },
            x.abs() / 60,
            x.abs() % 60
        ),
    };
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}{zone}",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

const SPECIAL: [f64; 9] = [
    -0.0,
    0.0,
    f64::NAN,
    1.5,
    -2.5,
    1e300,
    f64::INFINITY,
    f64::NEG_INFINITY,
    0.1,
];
const WORDS: [&str; 7] = [
    "alpha",
    "Beta",
    "GAMMA",
    "delta",
    "stra\u{df}e",
    "\u{e4}rger",
    "omega",
];

fn make_rows() -> Vec<Row> {
    let mut r = Rng(12_345);
    let mut rows = Vec::new();
    for i in 0..N {
        let p = r.next();
        let cls = if p < 0.7 {
            0
        } else if p < 0.95 {
            1
        } else {
            2
        };
        let q = r.next();
        let tag = if i % 700 == 3 {
            "rare".to_string()
        } else if cls == 1 && q < 0.6 {
            "mid".to_string()
        } else {
            format!("x{}", (r.next() * 7.0) as i32)
        };
        let v = r.next();
        let secs = BASE + i as i64 * 7;
        let zone = match i % 9 {
            0 => Some(120),
            1 => Some(-210),
            _ => None,
        };
        let flag = r.next() < 0.5;
        let grp = (r.next() * 50.0) as i16;
        let word = WORDS[(r.next() * 7.0) as usize];
        let val = if v < 0.03 {
            None
        } else if v < 0.2 {
            Some(SPECIAL[(r.next() * 9.0) as usize])
        } else {
            Some((r.next() * 2000.0).floor() - 1000.0)
        };
        rows.push(Row {
            id: i as i32,
            cls: Some(cls),
            flag,
            grp,
            u: (i % 100) as u32,
            tag: Some(tag),
            name: format!("{} {} {i}", WORDS[i % 7], word),
            val,
            fl: if i % 50 == 0 {
                0.1
            } else {
                ((i % 40) as f32) * 0.25 - 3.0
            },
            when: format_instant(secs, zone),
            when_secs: secs,
            big: if i % 11 == 0 {
                -(1i64 << 53) - (i % 5) as i64
            } else {
                (1i64 << 53) + (i % 5) as i64
            },
            ub: (i % 256) as u8,
            by: ((i % 256) as u8) as i8,
            us: (i % 65_536) as u16,
            ul: u64::MAX - (i % 7) as u64,
            plain: (i % 3) as i32,
            dr: i32::from(i % 2 == 0),
            // The odd rows make this list the longer one; the even rows it holds are the matches.
            flt: i32::from(i % 2 == 1 || (i < 5000 && i % 28 == 0) || (i >= 12_000 && i % 4 == 0)),
        });
    }
    // A few rows without a value for some columns: not in the indexes, and failing every condition.
    for i in [5, 6, 700, 12_001] {
        rows[i].cls = None;
        rows[i].tag = None;
    }
    rows
}

const COLUMNS: [(&str, ColumnType); 20] = [
    ("id", ColumnType::Int),
    ("cls", ColumnType::Int),
    ("flag", ColumnType::Bool),
    ("grp", ColumnType::Short),
    ("u", ColumnType::UInt),
    ("tag", ColumnType::String),
    ("name", ColumnType::String),
    ("val", ColumnType::Double),
    ("fl", ColumnType::Float),
    ("when", ColumnType::DateTime),
    ("big", ColumnType::Long),
    ("ub", ColumnType::UByte),
    ("by", ColumnType::Byte),
    ("us", ColumnType::UShort),
    ("ul", ColumnType::ULong),
    ("plain", ColumnType::Int),
    ("dr", ColumnType::Int),
    ("flt", ColumnType::Int),
    ("blob", ColumnType::Binary),
    ("pad", ColumnType::Int),
];

struct Fixture {
    rows: Vec<Row>,
    data: Data,
    sidecar: Vec<u8>,
}

fn fixture() -> &'static Fixture {
    static F: OnceLock<Fixture> = OnceLock::new();
    F.get_or_init(|| {
        let rows = make_rows();
        let values: Vec<Vec<Option<V>>> = rows
            .iter()
            .map(|r| {
                vec![
                    Some(V::Int(r.id)),
                    r.cls.map(V::Int),
                    Some(V::Bool(r.flag)),
                    Some(V::Short(r.grp)),
                    Some(V::UInt(r.u)),
                    r.tag.as_deref().map(V::Str),
                    Some(V::Str(&r.name)),
                    r.val.map(V::Double),
                    Some(V::Float(r.fl)),
                    Some(V::DateTime(&r.when)),
                    Some(V::Long(r.big)),
                    Some(V::UByte(r.ub)),
                    Some(V::Byte(r.by)),
                    Some(V::UShort(r.us)),
                    Some(V::ULong(r.ul)),
                    Some(V::Int(r.plain)),
                    Some(V::Int(r.dr)),
                    Some(V::Int(r.flt)),
                    None,
                    None,
                ]
            })
            .collect();
        let data = build_data(&COLUMNS, &values);
        let mut specs: Vec<IndexSpec> = [
            "id", "cls", "flag", "grp", "u", "tag", "val", "fl", "when", "big", "ub", "by", "us",
            "ul", "dr", "flt",
        ]
        .iter()
        .map(|c| IndexSpec::btree(c))
        .collect();
        specs.push(IndexSpec::trigram("name"));
        let mut sidecar = Vec::new();
        write_sidecar(Cursor::new(&data.bytes), &specs, &mut sidecar).unwrap();
        Fixture {
            rows,
            data,
            sidecar,
        }
    })
}

type Src = Cursor<Vec<u8>>;

fn readers(f: &Fixture) -> (SidecarReader<Src>, RangeFeatureFetcher<Src>) {
    let sidecar = SidecarReader::open(Cursor::new(f.sidecar.clone()), &f.data.bytes).unwrap();
    let data = RangeFeatureFetcher::open(Cursor::new(f.data.bytes.clone()), FetchConfig::default())
        .unwrap();
    (sidecar, data)
}

/// Offsets selected by `conds` at `limit`, in the order the features were returned, and whether
/// the result was cut.
fn run(f: &Fixture, conds: &[Condition], limit: usize) -> (Vec<u64>, bool) {
    let (mut s, mut d) = readers(f);
    run_with(&mut s, &mut d, conds, limit)
}

fn run_with(
    s: &mut SidecarReader<Src>,
    d: &mut RangeFeatureFetcher<Src>,
    conds: &[Condition],
    limit: usize,
) -> (Vec<u64>, bool) {
    let mut got = Vec::new();
    let truncated = select(s, d, conds, limit, |offset, feature| {
        // The feature is the one at that offset.
        assert!(feature.fbs_feature().properties().is_some());
        got.push(offset);
        Ok(())
    })
    .unwrap();
    (got, truncated)
}

// The order of doubles the format specifies: NaN is equal to NaN and above +Infinity.
fn cmp_double(a: f64, b: f64) -> std::cmp::Ordering {
    match (a.is_nan(), b.is_nan()) {
        (true, true) => std::cmp::Ordering::Equal,
        (true, false) => std::cmp::Ordering::Greater,
        (false, true) => std::cmp::Ordering::Less,
        _ => a.partial_cmp(&b).unwrap(),
    }
}

fn fold(s: &str) -> String {
    s.to_lowercase()
}

type Test = Box<dyn Fn(&Row) -> bool>;

struct Case {
    label: &'static str,
    conds: Vec<Condition<'static>>,
    test: Test,
}

fn inc(v: KeyValue<'static>) -> Bound<KeyValue<'static>> {
    Bound::Included(v)
}
fn exc(v: KeyValue<'static>) -> Bound<KeyValue<'static>> {
    Bound::Excluded(v)
}

fn cases() -> Vec<Case> {
    use KeyValue::*;
    let mut c: Vec<Case> = Vec::new();
    let mut add = |label, conds, test: Test| c.push(Case { label, conds, test });
    add(
        "two common equalities",
        vec![
            Condition::eq("cls", Int(0)),
            Condition::eq("flag", Bool(true)),
        ],
        Box::new(|r| r.cls == Some(0) && r.flag),
    );
    add(
        "three conditions",
        vec![
            Condition::eq("cls", Int(0)),
            Condition::eq("flag", Bool(true)),
            Condition::eq("tag", Str("x3")),
        ],
        Box::new(|r| r.cls == Some(0) && r.flag && r.tag.as_deref() == Some("x3")),
    );
    add(
        "rare tag and common class",
        vec![
            Condition::eq("tag", Str("rare")),
            Condition::eq("cls", Int(0)),
        ],
        Box::new(|r| r.tag.as_deref() == Some("rare") && r.cls == Some(0)),
    );
    add(
        "mid tag that never meets class 0",
        vec![
            Condition::eq("tag", Str("mid")),
            Condition::eq("cls", Int(0)),
        ],
        Box::new(|_| false),
    );
    add(
        "mid tag and class 1",
        vec![
            Condition::eq("tag", Str("mid")),
            Condition::eq("cls", Int(1)),
        ],
        Box::new(|r| r.tag.as_deref() == Some("mid") && r.cls == Some(1)),
    );
    add(
        "a wide range and a class",
        vec![
            Condition::eq("cls", Int(0)),
            Condition::range("id", inc(Int(100)), exc(Int(15_000))),
        ],
        Box::new(|r| r.cls == Some(0) && (100..15_000).contains(&r.id)),
    );
    add(
        "a narrow range and a class",
        vec![
            Condition::eq("cls", Int(0)),
            Condition::range("id", exc(Int(100)), inc(Int(160))),
        ],
        Box::new(|r| r.cls == Some(0) && r.id > 100 && r.id <= 160),
    );
    add(
        "small group and a substring",
        vec![
            Condition::eq("grp", Int(7)),
            Condition::contains("name", "alpha"),
        ],
        Box::new(|r| r.grp == 7 && fold(&r.name).contains("alpha")),
    );
    add(
        "exact trigram and class",
        vec![
            Condition::contains("name", "alp"),
            Condition::eq("cls", Int(0)),
        ],
        Box::new(|r| fold(&r.name).contains("alp") && r.cls == Some(0)),
    );
    add(
        "short pattern checked on features",
        vec![
            Condition::contains("name", "al"),
            Condition::eq("cls", Int(2)),
        ],
        Box::new(|r| fold(&r.name).contains("al") && r.cls == Some(2)),
    );
    add(
        "case sensitive substring",
        vec![
            Condition::contains_case_sensitive("name", "Beta"),
            Condition::eq("cls", Int(0)),
        ],
        Box::new(|r| r.name.contains("Beta") && r.cls == Some(0)),
    );
    add(
        "case folding of a sharp s",
        vec![
            Condition::contains("name", "STRA\u{df}E"),
            Condition::eq("flag", Bool(false)),
        ],
        Box::new(|r| fold(&r.name).contains(&fold("STRA\u{df}E")) && !r.flag),
    );
    add(
        "double equal to negative zero",
        vec![
            Condition::eq("val", Float(-0.0)),
            Condition::eq("cls", Int(0)),
        ],
        Box::new(|r| r.val.is_some_and(|v| cmp_double(v, 0.0).is_eq()) && r.cls == Some(0)),
    );
    add(
        "double equal to NaN",
        vec![
            Condition::eq("val", Float(f64::NAN)),
            Condition::eq("flag", Bool(true)),
        ],
        Box::new(|r| r.val.is_some_and(f64::is_nan) && r.flag),
    );
    add(
        "double above a huge value, which includes NaN and infinity",
        vec![
            Condition::range("val", exc(Float(1e300)), Bound::Unbounded),
            Condition::eq("cls", Int(0)),
        ],
        Box::new(|r| r.val.is_some_and(|v| cmp_double(v, 1e300).is_gt()) && r.cls == Some(0)),
    );
    add(
        "double range from minus infinity",
        vec![
            Condition::range("val", inc(Float(f64::NEG_INFINITY)), inc(Float(0.0))),
            Condition::range("grp", Bound::Unbounded, exc(Int(10))),
        ],
        Box::new(|r| {
            r.val.is_some_and(|v| {
                cmp_double(v, f64::NEG_INFINITY).is_ge() && cmp_double(v, 0.0).is_le()
            }) && r.grp < 10
        }),
    );
    add(
        "float that is not exact",
        vec![
            Condition::eq("fl", Float(0.1)),
            Condition::eq("cls", Int(0)),
        ],
        Box::new(|r| r.fl == 0.1f32 && r.cls == Some(0)),
    );
    add(
        "float range",
        vec![
            Condition::range("fl", inc(Float(-1.0)), exc(Float(2.0))),
            Condition::eq("flag", Bool(true)),
        ],
        Box::new(|r| r.fl >= -1.0 && r.fl < 2.0 && r.flag),
    );
    add(
        "datetime written with another zone",
        vec![
            Condition::eq("when", DateTime("2020-01-01T00:07:00Z")),
            Condition::eq("cls", Int(0)),
        ],
        Box::new(|r| r.when_secs == BASE + 420 && r.cls == Some(0)),
    );
    add(
        "datetime range",
        vec![
            Condition::range(
                "when",
                inc(DateTime("2020-01-02T00:00:00Z")),
                exc(DateTime("2020-01-02T06:00:00+01:00")),
            ),
            Condition::eq("flag", Bool(true)),
        ],
        Box::new(|r| {
            r.when_secs >= BASE + 86_400 && r.when_secs < BASE + 86_400 + 5 * 3600 && r.flag
        }),
    );
    add(
        "64 bit values beyond 2^53",
        vec![
            Condition::eq("big", Int((1i64 << 53) + 1)),
            Condition::eq("cls", Int(0)),
        ],
        Box::new(|r| r.big == (1i64 << 53) + 1 && r.cls == Some(0)),
    );
    add(
        "64 bit range beyond 2^53",
        vec![
            Condition::range("big", exc(Int((1i64 << 53) + 2)), Bound::Unbounded),
            Condition::eq("flag", Bool(true)),
        ],
        Box::new(|r| r.big > (1i64 << 53) + 2 && r.flag),
    );
    add(
        "negative 64 bit values",
        vec![
            Condition::range("big", Bound::Unbounded, inc(Int(-(1i64 << 53) - 3))),
            Condition::eq("cls", Int(0)),
        ],
        Box::new(|r| r.big <= -(1i64 << 53) - 3 && r.cls == Some(0)),
    );
    add(
        "unsigned and small ranges",
        vec![
            Condition::range("u", inc(UInt(10)), exc(UInt(20))),
            Condition::eq("grp", Int(3)),
            Condition::eq("cls", Int(0)),
        ],
        Box::new(|r| (10..20).contains(&r.u) && r.grp == 3 && r.cls == Some(0)),
    );
    add(
        "8 bit, 16 bit and 64 bit unsigned values",
        vec![
            Condition::eq("ub", UInt(200)),
            Condition::range("us", inc(UInt(0)), exc(UInt(60_000))),
            Condition::eq("ul", UInt(u64::MAX - 3)),
        ],
        Box::new(|r| r.ub == 200 && r.us < 60_000 && r.ul == u64::MAX - 3),
    );
    add(
        "signed 8 bit values",
        vec![
            Condition::range("by", inc(Int(-128)), exc(Int(-100))),
            Condition::eq("flag", Bool(false)),
        ],
        Box::new(|r| r.by >= -128 && r.by < -100 && !r.flag),
    );
    add(
        "a driver whose first candidates mostly fail, then matches both before and after the switch",
        vec![Condition::eq("dr", Int(1)), Condition::eq("flt", Int(1))],
        Box::new(|r| r.dr == 1 && r.flt == 1),
    );
    add(
        "nothing matches",
        vec![
            Condition::eq("cls", Int(0)),
            Condition::eq("tag", Str("no such tag")),
        ],
        Box::new(|_| false),
    );
    add(
        "a value that is in no feature",
        vec![
            Condition::eq("cls", Int(99)),
            Condition::eq("flag", Bool(true)),
        ],
        Box::new(|_| false),
    );
    c
}

fn expected(f: &Fixture, test: &Test) -> Vec<u64> {
    f.rows
        .iter()
        .zip(&f.data.offsets)
        .filter(|(r, _)| test(r))
        .map(|(_, o)| *o)
        .collect()
}

#[test]
fn the_fixture_has_the_data_the_tests_need() {
    let f = fixture();
    let count = |t: &dyn Fn(&Row) -> bool| f.rows.iter().filter(|r| t(r)).count();
    assert!(count(&|r| r.cls == Some(0)) > 13_000);
    assert!(count(&|r| r.tag.as_deref() == Some("mid")) > 2_000);
    assert!(count(&|r| r.tag.as_deref() == Some("rare")) < 40);
    assert_eq!(
        count(&|r| r.tag.as_deref() == Some("mid") && r.cls == Some(0)),
        0
    );
    let empty = cases()
        .iter()
        .filter(|c| expected(f, &c.test).is_empty())
        .count();
    assert!(empty <= 5, "{empty} cases match nothing");
}

#[test]
fn the_first_matches_in_file_order_and_the_truncated_flag_at_every_limit() {
    let f = fixture();
    for c in cases() {
        let all = expected(f, &c.test);
        let mut reversed = c.conds.clone();
        reversed.reverse();
        let mut limits: Vec<usize> = vec![1, 5, 100, all.len().saturating_sub(1).max(1)];
        limits.extend([all.len().max(1), all.len() + 1, ALL]);
        limits.sort_unstable();
        limits.dedup();
        for limit in limits {
            for (conds, order) in [(&c.conds, ""), (&reversed, " (reversed)")] {
                let (got, truncated) = run(f, conds, limit);
                let label = format!("{} limit {limit}{order}", c.label);
                let want: Vec<u64> = all.iter().take(limit).copied().collect();
                if limit == ALL {
                    // Without a limit the order is the order of the reads.
                    let mut sorted = got.clone();
                    sorted.sort_unstable();
                    assert_eq!(sorted, want, "{label}");
                } else {
                    assert_eq!(got, want, "{label}");
                }
                assert_eq!(truncated, all.len() > limit, "{label}");
            }
        }
    }
}

#[test]
fn the_default_limit_is_100() {
    let f = fixture();
    assert_eq!(DEFAULT_LIMIT, 100);
    let c = &cases()[0];
    let all = expected(f, &c.test);
    assert!(all.len() > 100);
    let (got, truncated) = run(f, &c.conds, DEFAULT_LIMIT);
    assert_eq!(got, all[..100]);
    assert!(truncated);
}

#[test]
fn a_lone_condition_is_cut_by_the_index() {
    let f = fixture();
    use KeyValue::*;
    // An equality and an exact trigram return the first matches in file order.
    let eq = vec![Condition::eq("cls", Int(0))];
    let all: Vec<u64> = expected(f, &(Box::new(|r: &Row| r.cls == Some(0)) as Test));
    let (got, truncated) = run(f, &eq, 100);
    assert_eq!(got, all[..100]);
    assert!(truncated);
    let tri = vec![Condition::contains("name", "alp")];
    let all: Vec<u64> = expected(
        f,
        &(Box::new(|r: &Row| fold(&r.name).contains("alp")) as Test),
    );
    let (got, truncated) = run(f, &tri, 100);
    assert_eq!(got, all[..100]);
    assert!(truncated);
    // A lone range holds `limit` of the `limit + 1` matches with the smallest values, in file order.
    let range = vec![Condition::range("grp", Bound::Unbounded, exc(Int(10)))];
    let mut by_value: Vec<(i16, u64)> = f
        .rows
        .iter()
        .zip(&f.data.offsets)
        .filter(|(r, _)| r.grp < 10)
        .map(|(r, o)| (r.grp, *o))
        .collect();
    by_value.sort_unstable();
    for limit in [
        1usize,
        7,
        100,
        by_value.len() - 1,
        by_value.len(),
        by_value.len() + 1,
    ] {
        let (got, truncated) = run(f, &range, limit);
        let pool: HashSet<u64> = by_value.iter().take(limit + 1).map(|x| x.1).collect();
        assert_eq!(got.len(), limit.min(by_value.len()), "limit {limit}");
        assert!(got.windows(2).all(|w| w[0] < w[1]), "limit {limit}");
        assert!(got.iter().all(|o| pool.contains(o)), "limit {limit}");
        assert_eq!(truncated, by_value.len() > limit, "limit {limit}");
    }
}

#[test]
fn a_feature_is_checked_with_the_same_values_as_the_index() {
    // Conditions on a column no index is needed for the check, but the check must not disagree
    // with the index: every feature the index offers for these is also accepted by the check.
    let f = fixture();
    use KeyValue::*;
    for conds in [
        vec![
            Condition::eq("val", Float(f64::NAN)),
            Condition::eq("flag", Bool(true)),
        ],
        vec![
            Condition::eq("val", Float(-0.0)),
            Condition::eq("flag", Bool(false)),
        ],
        vec![
            Condition::eq("fl", Float(0.1)),
            Condition::eq("flag", Bool(true)),
        ],
        vec![
            Condition::eq("ul", UInt(u64::MAX)),
            Condition::eq("flag", Bool(true)),
        ],
        vec![
            Condition::eq("by", Int(-1)),
            Condition::eq("flag", Bool(true)),
        ],
    ] {
        let (index_only, _) = run(f, &conds[..1], ALL);
        let with_second: HashSet<u64> = run(f, &conds, ALL).0.into_iter().collect();
        let second: HashSet<u64> = run(f, &conds[1..], ALL).0.into_iter().collect();
        let both: HashSet<u64> = index_only
            .into_iter()
            .filter(|o| second.contains(o))
            .collect();
        assert_eq!(with_second, both, "{conds:?}");
        assert!(!both.is_empty(), "{conds:?}");
    }
}

#[test]
fn the_key_of_a_value_in_a_feature_is_the_key_of_the_index() {
    use super::codec::{KeyKind, key_from_query, key_from_raw};
    let same = |k: KeyKind, raw: &[u8], q: KeyValue| {
        assert_eq!(
            key_from_raw(k, raw).unwrap(),
            key_from_query(k, q).unwrap(),
            "{k:?} {raw:?} {q:?}"
        );
    };
    let f64s = |x: f64| x.to_le_bytes();
    same(KeyKind::Float64, &f64s(-0.0), KeyValue::Float(0.0));
    same(KeyKind::Float64, &f64s(-0.0), KeyValue::Float(-0.0));
    same(KeyKind::Float64, &f64s(1.5), KeyValue::Float(1.5));
    same(KeyKind::Float64, &f64s(f64::NAN), KeyValue::Float(f64::NAN));
    // Other NaN bit patterns are the same key.
    same(
        KeyKind::Float64,
        &0xFFF8_0000_0000_0001u64.to_le_bytes(),
        KeyValue::Float(f64::NAN),
    );
    same(
        KeyKind::Float64,
        &0x7FF0_0000_0000_0007u64.to_le_bytes(),
        KeyValue::Float(f64::NAN),
    );
    same(
        KeyKind::Float32,
        &(-0.0f32).to_le_bytes(),
        KeyValue::Float(0.0),
    );
    same(
        KeyKind::Float32,
        &0.1f32.to_le_bytes(),
        KeyValue::Float(0.1),
    );
    same(
        KeyKind::Float32,
        &0xFFC0_0001u32.to_le_bytes(),
        KeyValue::Float(f64::NAN),
    );
    // Any non-zero byte is true, as in the writer.
    same(KeyKind::Bool, &[0], KeyValue::Bool(false));
    same(KeyKind::Bool, &[1], KeyValue::Bool(true));
    same(KeyKind::Bool, &[2], KeyValue::Bool(true));
    same(KeyKind::Bool, &[255], KeyValue::Bool(true));
    same(
        KeyKind::Signed(4),
        &(-5i32).to_le_bytes(),
        KeyValue::Int(-5),
    );
    same(
        KeyKind::Signed(8),
        &i64::MIN.to_le_bytes(),
        KeyValue::Int(i64::MIN),
    );
    same(KeyKind::Unsigned(1), &[255], KeyValue::UInt(255));
    same(
        KeyKind::Unsigned(8),
        &u64::MAX.to_le_bytes(),
        KeyValue::UInt(u64::MAX),
    );
    same(
        KeyKind::Utf8,
        "Stra\u{df}e".as_bytes(),
        KeyValue::Str("Stra\u{df}e"),
    );
    let dt = KeyValue::DateTime("2020-02-29T12:34:56Z");
    same(KeyKind::DateTime, b"2020-02-29T14:34:56+02:00", dt);
    same(KeyKind::DateTime, b"2020-02-29T12:34:56", dt);
    // A value of the wrong size is an error, not a wrong key.
    assert!(key_from_raw(KeyKind::Signed(4), &[1, 2, 3]).is_err());
    assert!(key_from_raw(KeyKind::Float64, &[0; 4]).is_err());
    assert!(key_from_raw(KeyKind::Bool, &[0, 0]).is_err());
    assert!(key_from_raw(KeyKind::DateTime, b"not a time").is_err());
}

#[test]
fn errors_are_reported() {
    let f = fixture();
    use KeyValue::*;
    let (mut s, mut d) = readers(f);
    let mut sink = |_: u64, _: &FgbFeature| Ok(());
    let err = |r: crate::Result<bool>| r.unwrap_err().to_string();
    assert!(err(select(&mut s, &mut d, &[], 100, &mut sink)).contains("no conditions"));
    let one = [Condition::eq("cls", Int(0))];
    assert!(err(select(&mut s, &mut d, &one, 0, &mut sink)).contains("limit"));
    let no_index = [Condition::eq("plain", Int(0))];
    assert!(err(select(&mut s, &mut d, &no_index, 100, &mut sink)).contains("no B-tree index"));
    let no_trigram = [Condition::contains("tag", "abc")];
    assert!(err(select(&mut s, &mut d, &no_trigram, 100, &mut sink)).contains("no trigram index"));
    let wrong_type = [Condition::eq("cls", Str("zero"))];
    assert!(err(select(&mut s, &mut d, &wrong_type, 100, &mut sink)).contains("does not match"));
    let too_big = [Condition::eq("ub", UInt(300))];
    assert!(err(select(&mut s, &mut d, &too_big, 100, &mut sink)).contains("out of range"));
    // A pattern that is too short, alone: nothing narrows the features.
    let short = [Condition::contains("name", "al")];
    assert!(err(select(&mut s, &mut d, &short, 100, &mut sink)).contains("at least 3"));
    assert!(err(select(&mut s, &mut d, &short, ALL, &mut sink)).contains("at least 3"));
    // The reader works after errors, and keeps its limit.
    assert_eq!(s.limit(), DEFAULT_LIMIT);
    let (got, _) = run_with(&mut s, &mut d, &one, 3);
    assert_eq!(got.len(), 3);
}

#[test]
fn the_callback_can_stop_the_query_with_an_error() {
    let f = fixture();
    let (mut s, mut d) = readers(f);
    let conds = [Condition::eq("cls", KeyValue::Int(0))];
    let mut n = 0;
    let r = select(&mut s, &mut d, &conds, 100, |_, _| {
        n += 1;
        if n == 3 {
            return Err(crate::Error::IndexSidecar("stop".into()));
        }
        Ok(())
    });
    assert!(r.is_err());
    assert_eq!(n, 3);
}

mod what_is_read {
    use super::*;
    use KeyValue::*;

    fn index_bytes(f: &Fixture, conds: &[Condition], limit: usize) -> u64 {
        let (mut s, mut d) = readers(f);
        s.reset_stats();
        run_with(&mut s, &mut d, conds, limit);
        s.stats().bytes
    }

    fn features_read(f: &Fixture, conds: &[Condition], limit: usize) -> u64 {
        let (mut s, mut d) = readers(f);
        d.reset_stats();
        run_with(&mut s, &mut d, conds, limit);
        d.reads
    }

    #[test]
    fn far_less_than_all_the_lists_when_the_conditions_are_common() {
        let f = fixture();
        let conds = [
            Condition::eq("cls", Int(0)),
            Condition::eq("flag", Bool(true)),
        ];
        let full = index_bytes(f, &conds, ALL);
        let cut = index_bytes(f, &conds, 100);
        // Both lists are tens of KB in full; 101 offsets of one of them are a few hundred bytes.
        assert!(full > 15_000, "{full}");
        assert!(cut < full / 5, "{cut} vs {full}");
    }

    #[test]
    fn a_list_is_read_in_full_only_if_that_costs_less_than_the_candidates_it_removes() {
        // One candidate costs about 32 KiB of index, so a list of more than that is not worth
        // reading to check one feature. All 50,000 features have a = 0, a list of about 50 KB.
        let columns = [("a", ColumnType::Int), ("id", ColumnType::Int)];
        let rows: Vec<Vec<Option<V>>> = (0..50_000)
            .map(|i| vec![Some(V::Int(0)), Some(V::Int(i))])
            .collect();
        let data = build_data(&columns, &rows);
        let mut sidecar = Vec::new();
        write_sidecar(
            Cursor::new(&data.bytes),
            &[IndexSpec::btree("a"), IndexSpec::btree("id")],
            &mut sidecar,
        )
        .unwrap();
        let bytes_of = |limit: usize| {
            let mut s = SidecarReader::open(Cursor::new(sidecar.clone()), &data.bytes).unwrap();
            let mut d =
                RangeFeatureFetcher::open(Cursor::new(data.bytes.clone()), FetchConfig::default())
                    .unwrap();
            s.reset_stats();
            let conds = [Condition::eq("id", Int(5)), Condition::eq("a", Int(0))];
            let (got, truncated) = run_with(&mut s, &mut d, &conds, limit);
            assert_eq!(got, vec![data.offsets[5]]);
            assert!(!truncated);
            s.stats().bytes
        };
        let full = bytes_of(ALL);
        assert!(full > 40_000, "{full}");
        assert!(bytes_of(100) < full / 3, "{} vs {full}", bytes_of(100));

        // A shorter list is read: the 20 KB list of class 0 costs less than the one candidate.
        let f = fixture();
        let id = f
            .rows
            .iter()
            .find(|r| r.cls == Some(0))
            .map(|r| i64::from(r.id))
            .unwrap();
        let short = [Condition::eq("id", Int(id)), Condition::eq("cls", Int(0))];
        let (got, truncated) = run(f, &short, 100);
        assert_eq!(got.len(), 1);
        assert!(!truncated);
        let some = [
            Condition::eq("tag", Str("rare")),
            Condition::eq("cls", Int(0)),
        ];
        assert!(index_bytes(f, &some, 100) <= index_bytes(f, &some, ALL));
    }

    #[test]
    fn about_as_many_features_as_the_matches_need_when_the_conditions_agree() {
        let f = fixture();
        let conds = [
            Condition::eq("cls", Int(0)),
            Condition::eq("flag", Bool(true)),
        ];
        let read = features_read(f, &conds, 100);
        // Half of the features pass the second condition: 101 matches need about 200 reads.
        assert!(read >= 101 && read < 700, "{read}");
    }

    #[test]
    fn a_bounded_number_of_features_when_the_conditions_never_meet() {
        let f = fixture();
        let conds = [
            Condition::eq("tag", Str("mid")),
            Condition::eq("cls", Int(0)),
        ];
        let mid = f
            .rows
            .iter()
            .filter(|r| r.tag.as_deref() == Some("mid"))
            .count() as u64;
        let read = features_read(f, &conds, 100);
        let (got, truncated) = run(f, &conds, 100);
        assert!(got.is_empty() && !truncated);
        // 4 * (limit + 1) candidates are checked before the lists are read in full.
        assert!(read > 0 && read <= 4 * 101, "{read}");
        assert!(read < mid);
    }

    #[test]
    fn the_lists_are_read_in_full_without_a_limit() {
        let f = fixture();
        let conds = [
            Condition::eq("cls", Int(0)),
            Condition::eq("flag", Bool(true)),
        ];
        let (mut s, mut d) = readers(f);
        s.reset_stats();
        let (got, _) = run_with(&mut s, &mut d, &conds, ALL);
        let want = f.rows.iter().filter(|r| r.cls == Some(0) && r.flag).count();
        assert_eq!(got.len(), want);
        assert!(s.stats().bytes > 15_000);
    }

    #[test]
    fn starts_from_the_shortest_list() {
        // Every feature has a = 0, and 1 in 16 has b = 1, a list over the small limit. Starting from
        // the list of b, all candidates match; starting from a, only one in 16 does.
        let columns = [("a", ColumnType::Int), ("b", ColumnType::Int)];
        let rows: Vec<Vec<Option<V>>> = (0..20_000)
            .map(|i| vec![Some(V::Int(0)), Some(V::Int(i32::from(i % 16 == 0)))])
            .collect();
        let data = build_data(&columns, &rows);
        let mut sidecar = Vec::new();
        write_sidecar(
            Cursor::new(&data.bytes),
            &[IndexSpec::btree("a"), IndexSpec::btree("b")],
            &mut sidecar,
        )
        .unwrap();
        let mut s = SidecarReader::open(Cursor::new(sidecar), &data.bytes).unwrap();
        let mut d =
            RangeFeatureFetcher::open(Cursor::new(data.bytes.clone()), FetchConfig::default())
                .unwrap();
        let conds = [Condition::eq("a", Int(0)), Condition::eq("b", Int(1))];
        let (got, truncated) = run_with(&mut s, &mut d, &conds, 100);
        assert_eq!(got.len(), 100);
        assert!(truncated);
        assert!(d.reads <= 101 + 202, "{}", d.reads);
    }
}

mod parsing {
    use super::*;
    use KeyValue::*;

    fn header() -> Vec<u8> {
        fixture().data.bytes
            [..12 + u32::from_le_bytes(fixture().data.bytes[8..12].try_into().unwrap()) as usize]
            .to_vec()
    }

    fn parse(specs: &[&str]) -> crate::Result<Vec<String>> {
        let owned: Vec<String> = specs.iter().map(|s| s.to_string()).collect();
        parse_conditions(&header(), &owned).map(|c| c.iter().map(|c| format!("{c:?}")).collect())
    }

    fn run_specs(specs: &[&str], limit: usize) -> (Vec<u64>, bool) {
        let owned: Vec<String> = specs.iter().map(|s| s.to_string()).collect();
        let conds = parse_conditions(&header(), &owned).unwrap();
        run(fixture(), &conds, limit)
    }

    #[test]
    fn every_column_type_is_read_as_its_type() {
        let f = fixture();
        let want = |t: &dyn Fn(&Row) -> bool| -> Vec<u64> {
            f.rows
                .iter()
                .zip(&f.data.offsets)
                .filter(|(r, _)| t(r))
                .map(|(_, o)| *o)
                .collect()
        };
        let cases: Vec<(Vec<&str>, Vec<u64>)> = vec![
            (
                vec!["eq:cls=0", "eq:flag=true"],
                want(&|r| r.cls == Some(0) && r.flag),
            ),
            (
                vec!["eq:cls=1", "eq:flag=false"],
                want(&|r| r.cls == Some(1) && !r.flag),
            ),
            (
                vec!["eq:grp=7", "contains:name=ALPHA"],
                want(&|r| r.grp == 7 && fold(&r.name).contains("alpha")),
            ),
            (
                vec!["eq:grp=7", "contains-cs:name=Beta"],
                want(&|r| r.grp == 7 && r.name.contains("Beta")),
            ),
            (
                vec!["gte:id=100", "lt:id=15000", "eq:cls=0"],
                want(&|r| (100..15_000).contains(&r.id) && r.cls == Some(0)),
            ),
            (
                vec!["gt:id=100", "lte:id=160", "eq:cls=0"],
                want(&|r| r.id > 100 && r.id <= 160 && r.cls == Some(0)),
            ),
            (
                vec!["lt:id=40", "gt:id=10", "eq:flag=true"],
                want(&|r| r.id > 10 && r.id < 40 && r.flag),
            ),
            (
                vec!["eq:ub=200", "gte:us=0", "lt:us=60000"],
                want(&|r| r.ub == 200 && r.us < 60_000),
            ),
            (
                vec!["eq:ul=18446744073709551612", "eq:flag=true"],
                want(&|r| r.ul == u64::MAX - 3 && r.flag),
            ),
            (
                vec!["gte:by=-128", "lt:by=-100", "eq:flag=false"],
                want(&|r| r.by >= -128 && r.by < -100 && !r.flag),
            ),
            (
                vec!["eq:big=9007199254740993", "eq:cls=0"],
                want(&|r| r.big == (1i64 << 53) + 1 && r.cls == Some(0)),
            ),
            (
                vec!["lte:big=-9007199254740995", "eq:cls=0"],
                want(&|r| r.big <= -(1i64 << 53) - 3 && r.cls == Some(0)),
            ),
            (
                vec!["eq:val=-0", "eq:cls=0"],
                want(&|r| r.val.is_some_and(|v| v == 0.0) && r.cls == Some(0)),
            ),
            (
                vec!["eq:val=nan", "eq:flag=true"],
                want(&|r| r.val.is_some_and(f64::is_nan) && r.flag),
            ),
            (
                vec!["gt:val=1e300", "eq:cls=0"],
                want(&|r| r.val.is_some_and(|v| v.is_nan() || v > 1e300) && r.cls == Some(0)),
            ),
            (
                vec!["gte:val=-inf", "lte:val=0", "lt:grp=10"],
                want(&|r| r.val.is_some_and(|v| !v.is_nan() && v <= 0.0) && r.grp < 10),
            ),
            (
                vec!["eq:fl=0.1", "eq:cls=0"],
                want(&|r| r.fl == 0.1f32 && r.cls == Some(0)),
            ),
            (
                vec![
                    "gte:when=2020-01-02T00:00:00Z",
                    "lt:when=2020-01-02T06:00:00+01:00",
                    "eq:flag=true",
                ],
                want(&|r| {
                    r.when_secs >= BASE + 86_400 && r.when_secs < BASE + 86_400 + 5 * 3600 && r.flag
                }),
            ),
            (
                vec!["eq:tag=rare", "eq:cls=0"],
                want(&|r| r.tag.as_deref() == Some("rare") && r.cls == Some(0)),
            ),
        ];
        for (specs, expected) in cases {
            let (got, truncated) = run_specs(&specs, usize::MAX);
            let mut got = got;
            got.sort_unstable();
            assert_eq!(got, expected, "{specs:?}");
            assert!(!truncated, "{specs:?}");
            assert!(!expected.is_empty(), "{specs:?} should match something");
        }
    }

    #[test]
    fn a_datetime_is_compared_as_an_instant() {
        let f = fixture();
        // A row with class 0 whose value was written in another zone than Z.
        let (i, row) = f
            .rows
            .iter()
            .enumerate()
            .find(|(i, r)| r.cls == Some(0) && i % 9 < 2)
            .unwrap();
        assert!(!row.when.ends_with('Z'), "{}", row.when);
        let utc = format_instant(row.when_secs, None);
        let spec = format!("eq:when={utc}");
        let (got, truncated) = run_specs(&[&spec, "eq:cls=0"], 10);
        assert_eq!(got, vec![f.data.offsets[i]]);
        assert!(!truncated);
    }

    #[test]
    fn bounds_of_one_column_make_one_range() {
        let parsed = parse(&["gte:id=1", "eq:cls=0", "lt:id=9"]).unwrap();
        assert_eq!(parsed.len(), 2, "{parsed:?}");
        assert!(
            parsed[0].contains("Range")
                && parsed[0].contains("Included")
                && parsed[0].contains("Excluded")
        );
        // Two ranges on different columns stay two.
        assert_eq!(parse(&["gte:id=1", "gte:grp=1"]).unwrap().len(), 2);
    }

    #[test]
    fn the_text_of_a_value_is_taken_as_it_is() {
        let parsed = parse(&["contains:name=a=b:c", "eq:tag=x=y"]).unwrap();
        assert!(parsed[0].contains("a=b:c"), "{parsed:?}");
        assert!(parsed[1].contains("x=y"), "{parsed:?}");
    }

    #[test]
    fn mistakes_are_reported_with_the_text_that_is_wrong() {
        let err = |specs: &[&str]| parse(specs).unwrap_err().to_string();
        assert!(err(&["eq:cls"]).contains("OP:COLUMN=VALUE"));
        assert!(err(&["cls=1"]).contains("OP:COLUMN=VALUE"));
        assert!(err(&["like:cls=1"]).contains("unknown operator \"like\""));
        assert!(err(&["eq:nope=1"]).contains("no column \"nope\""));
        assert!(err(&["eq:cls=abc"]).contains("cannot read \"abc\" as an integer"));
        assert!(err(&["eq:cls=1.5"]).contains("as an integer"));
        assert!(err(&["eq:ub=-1"]).contains("as an unsigned integer"));
        assert!(err(&["eq:flag=yes"]).contains("true or false"));
        assert!(err(&["eq:val=abc"]).contains("as a number"));
        assert!(err(&["eq:blob=1"]).contains("cannot be compared"));
        assert!(err(&["gt:id=1", "gte:id=2"]).contains("two lower bounds"));
        assert!(err(&["lt:id=1", "lte:id=2"]).contains("two upper bounds"));
        assert!(parse_conditions(&[1, 2, 3], &[]).is_err());
        // Conversions that parse but do not fit the column are errors when the query runs.
        let owned = vec!["eq:ub=300".to_string()];
        let conds = parse_conditions(&header(), &owned).unwrap();
        let (mut s, mut d) = readers(fixture());
        let r = select(&mut s, &mut d, &conds, 10, |_, _| Ok(()));
        assert!(r.unwrap_err().to_string().contains("out of range"));
        let _ = (Int(1), UInt(1));
    }
}
