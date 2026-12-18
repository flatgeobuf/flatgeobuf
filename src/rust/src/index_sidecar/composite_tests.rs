//! Tests of composite B-tree indexes (spec section 8.1): results are compared with a scan of the
//! rows the data file was generated from, and with the same query on single column indexes.

use super::where_tests::{Data, Rng, V, build_data};
use super::*;
use crate::ColumnType;
use std::io::Cursor;
use std::ops::Bound;

use KeyValue::{Int, Str};

const ALL: usize = usize::MAX;

#[derive(Clone, Debug)]
struct Row {
    /// Group: few values, so that a key has many features.
    grp: Option<i32>,
    /// A string with zero bytes and shared prefixes, to check that components are delimited.
    name: Option<String>,
    num: Option<i32>,
    /// A column of a different type after the others.
    when: Option<String>,
    id: i32,
}

const COLUMNS: [(&str, ColumnType); 5] = [
    ("grp", ColumnType::Int),
    ("name", ColumnType::String),
    ("num", ColumnType::Int),
    ("when", ColumnType::DateTime),
    ("id", ColumnType::Int),
];

const NAMES: [&str; 9] = ["", "a", "a\0", "a\0b", "ab", "b", "\0", "\u{e4}", "zz"];

fn make_rows(n: usize) -> Vec<Row> {
    let mut r = Rng(777);
    (0..n)
        .map(|i| {
            let g = (r.next() * 6.0) as i32 - 2;
            let nm = NAMES[(r.next() * 9.0) as usize];
            let nu = (r.next() * 12.0) as i32 - 6;
            // About one in eight rows lacks the second column, one in eight the third, and a few
            // the first: those have shorter keys, or none.
            let miss = r.next();
            let secs = 1_600_000_000 + (r.next() * 5.0) as i64 * 86_400;
            Row {
                grp: (miss > 0.03).then_some(g),
                name: (miss > 0.12 || miss < 0.03).then(|| nm.to_string()),
                num: (miss > 0.25 || miss < 0.12).then_some(nu),
                when: (r.next() > 0.1).then(|| format!("2020-09-{:02}T00:00:00Z", 1 + secs % 5)),
                id: i as i32,
            }
        })
        .collect()
}

struct Fixture {
    rows: Vec<Row>,
    data: Data,
    /// Composite indexes only (and one trigram, to check it is left alone).
    composite: Vec<u8>,
    /// Single column indexes on the same columns.
    single: Vec<u8>,
}

fn build(n: usize) -> Fixture {
    let rows = make_rows(n);
    let values: Vec<Vec<Option<V>>> = rows
        .iter()
        .map(|r| {
            vec![
                r.grp.map(V::Int),
                r.name.as_deref().map(V::Str),
                r.num.map(V::Int),
                r.when.as_deref().map(V::DateTime),
                Some(V::Int(r.id)),
            ]
        })
        .collect();
    let data = build_data(&COLUMNS, &values);
    let write = |specs: &[IndexSpec]| {
        let mut out = Vec::new();
        write_sidecar(Cursor::new(&data.bytes), specs, &mut out).unwrap();
        out
    };
    let composite = write(&[
        IndexSpec::composite_btree(&["grp", "name", "num", "when"]),
        IndexSpec::composite_btree(&["num", "grp"]),
        IndexSpec::trigram("name"),
    ]);
    let single = write(&[
        IndexSpec::btree("grp"),
        IndexSpec::btree("name"),
        IndexSpec::btree("num"),
        IndexSpec::btree("when"),
        IndexSpec::trigram("name"),
    ]);
    Fixture {
        rows,
        data,
        composite,
        single,
    }
}

type Src = Cursor<Vec<u8>>;

fn readers(f: &Fixture, sidecar: &[u8]) -> (SidecarReader<Src>, RangeFeatureFetcher<Src>) {
    (
        SidecarReader::open(Cursor::new(sidecar.to_vec()), &f.data.bytes).unwrap(),
        RangeFeatureFetcher::open(Cursor::new(f.data.bytes.clone()), FetchConfig::default())
            .unwrap(),
    )
}

/// Offsets selected by `conds`, and whether the result was cut.
fn run(f: &Fixture, sidecar: &[u8], conds: &[Condition], limit: usize) -> (Vec<u64>, bool, Stats) {
    let (mut s, mut d) = readers(f, sidecar);
    s.reset_stats();
    let mut got = Vec::new();
    let cut = select(&mut s, &mut d, conds, limit, |o, _| {
        got.push(o);
        Ok(())
    })
    .unwrap();
    (got, cut, s.stats())
}

fn is(v: Option<i32>, x: i64) -> bool {
    v.is_some_and(|v| i64::from(v) == x)
}

fn expected(f: &Fixture, test: impl Fn(&Row) -> bool) -> Vec<u64> {
    f.rows
        .iter()
        .zip(&f.data.offsets)
        .filter(|(r, _)| test(r))
        .map(|(_, o)| *o)
        .collect()
}

fn sorted(mut v: Vec<u64>) -> Vec<u64> {
    v.sort_unstable();
    v
}

fn inc(v: KeyValue<'static>) -> Bound<KeyValue<'static>> {
    Bound::Included(v)
}
fn exc(v: KeyValue<'static>) -> Bound<KeyValue<'static>> {
    Bound::Excluded(v)
}

/// A condition that the data satisfies for a value, from a row, for random queries.
#[test]
fn the_directory_lists_the_columns_in_order() {
    let f = build(50);
    let (s, _) = readers(&f, &f.composite);
    assert_eq!(
        s.composite_btrees(),
        vec![vec!["grp", "name", "num", "when"], vec!["num", "grp"]]
    );
    assert!(s.has_composite_btree(&["num", "grp"]));
    assert!(!s.has_composite_btree(&["grp", "num"]));
    // A composite index is not an index of its columns, and the single index file has none.
    assert!(!s.has_btree("grp") && !s.has_btree("num"));
    let (s, _) = readers(&f, &f.single);
    assert!(s.composite_btrees().is_empty());
}

#[test]
fn equality_on_a_prefix_of_the_columns() {
    let f = build(4000);
    for g in -2..4 {
        // The first column only: a prefix scan of the index.
        let conds = [Condition::eq("grp", Int(g))];
        // A single condition has no single column index here, so the composite one serves it.
        let want = expected(&f, |r| is(r.grp, g));
        assert!(!want.is_empty());
        let (got, cut, _) = run(&f, &f.composite, &conds, ALL);
        assert_eq!((sorted(got), cut), (want.clone(), false), "grp {g}");
        for name in NAMES {
            let conds = [
                Condition::eq("grp", Int(g)),
                Condition::eq("name", Str(name)),
            ];
            let want = expected(&f, |r| is(r.grp, g) && r.name.as_deref() == Some(name));
            let (got, _, _) = run(&f, &f.composite, &conds, ALL);
            assert_eq!(sorted(got), want, "grp {g} name {name:?}");
            for num in [-6, 0, 5] {
                let conds = [
                    Condition::eq("grp", Int(g)),
                    Condition::eq("name", Str(name)),
                    Condition::eq("num", Int(num)),
                ];
                let want = expected(&f, |r| {
                    is(r.grp, g) && r.name.as_deref() == Some(name) && is(r.num, num)
                });
                let (got, _, _) = run(&f, &f.composite, &conds, ALL);
                assert_eq!(sorted(got), want, "grp {g} name {name:?} num {num}");
            }
        }
    }
}

#[test]
fn equality_on_all_columns_with_a_datetime() {
    let f = build(4000);
    let when = "2020-09-03T00:00:00Z";
    let conds = [
        Condition::eq("grp", Int(1)),
        Condition::eq("name", Str("a")),
        Condition::eq("num", Int(3)),
        Condition::eq("when", KeyValue::DateTime(when)),
    ];
    let want = expected(&f, |r| {
        is(r.grp, 1)
            && r.name.as_deref() == Some("a")
            && is(r.num, 3)
            && r.when.as_deref() == Some(when)
    });
    let (got, _, _) = run(&f, &f.composite, &conds, ALL);
    assert_eq!(sorted(got), want);
}

#[test]
fn the_order_of_the_conditions_does_not_matter() {
    let f = build(3000);
    let a = [
        Condition::eq("name", Str("a\0")),
        Condition::eq("grp", Int(0)),
    ];
    let b = [
        Condition::eq("grp", Int(0)),
        Condition::eq("name", Str("a\0")),
    ];
    let want = expected(&f, |r| is(r.grp, 0) && r.name.as_deref() == Some("a\0"));
    for conds in [&a, &b] {
        assert_eq!(sorted(run(&f, &f.composite, conds, ALL).0), want);
    }
}

#[test]
fn range_on_the_column_after_the_equalities() {
    let f = build(5000);
    let bounds: Vec<(Bound<KeyValue>, Bound<KeyValue>)> = vec![
        (inc(Int(-2)), inc(Int(2))),
        (exc(Int(-2)), exc(Int(2))),
        (inc(Int(1)), Bound::Unbounded),
        (Bound::Unbounded, exc(Int(0))),
        (Bound::Unbounded, Bound::Unbounded),
        (inc(Int(3)), inc(Int(3))),
        (exc(Int(3)), inc(Int(3))),
        (inc(Int(100)), Bound::Unbounded),
        (Bound::Unbounded, inc(Int(-100))),
    ];
    let ok = |b: &Bound<KeyValue>, v: i32, lower: bool| match (b, lower) {
        (Bound::Unbounded, _) => true,
        (Bound::Included(Int(x)), true) => i64::from(v) >= *x,
        (Bound::Excluded(Int(x)), true) => i64::from(v) > *x,
        (Bound::Included(Int(x)), false) => i64::from(v) <= *x,
        (Bound::Excluded(Int(x)), false) => i64::from(v) < *x,
        _ => unreachable!(),
    };
    for g in [-2, 0, 3] {
        for (lo, hi) in &bounds {
            // Equality on the first column and a range on the second: `num` follows `grp` in
            // the second index, `name` follows it in the first.
            let conds = [
                Condition::eq("grp", Int(g)),
                Condition::range("num", *lo, *hi),
            ];
            // The `num, grp` index serves this one only with `num` first, so it is the first
            // index with its range, and the equality on `grp` is a check on each feature.
            let want = expected(&f, |r| {
                is(r.grp, g) && r.num.is_some_and(|v| ok(lo, v, true) && ok(hi, v, false))
            });
            let (got, _, _) = run(&f, &f.composite, &conds, ALL);
            assert_eq!(sorted(got), want, "grp {g} num {lo:?}..{hi:?}");
            // Equality on `num`, a range on `grp` after it.
            let conds = [
                Condition::eq("num", Int(g)),
                Condition::range("grp", *lo, *hi),
            ];
            let want = expected(&f, |r| {
                is(r.num, g) && r.grp.is_some_and(|v| ok(lo, v, true) && ok(hi, v, false))
            });
            let (got, _, _) = run(&f, &f.composite, &conds, ALL);
            assert_eq!(sorted(got), want, "num {g} grp {lo:?}..{hi:?}");
        }
    }
}

/// A range on a column in the middle of an index: keys continue after the bound with the later
/// columns, and an excluded bound must skip them, an included one must keep them.
#[test]
fn range_on_a_middle_column_with_later_columns_in_the_key() {
    let f = build(6000);
    let names: Vec<&'static str> = NAMES.to_vec();
    for g in [-1i64, 0, 2] {
        for lo in [
            None,
            Some("a"),
            Some("a\0"),
            Some("ab"),
            Some("zz"),
            Some("~"),
        ] {
            for hi in [None, Some("a"), Some("a\0b"), Some("b"), Some("zz")] {
                for (lo_inc, hi_inc) in [(true, true), (true, false), (false, true), (false, false)]
                {
                    let lower = lo.map_or(Bound::Unbounded, |v| {
                        if lo_inc { inc(Str(v)) } else { exc(Str(v)) }
                    });
                    let upper = hi.map_or(Bound::Unbounded, |v| {
                        if hi_inc { inc(Str(v)) } else { exc(Str(v)) }
                    });
                    let conds = [
                        Condition::eq("grp", Int(g)),
                        Condition::range("name", lower, upper),
                    ];
                    let want = expected(&f, |r| {
                        let Some(n) = r.name.as_deref() else {
                            return false;
                        };
                        is(r.grp, g)
                            && lo.is_none_or(|v| if lo_inc { n >= v } else { n > v })
                            && hi.is_none_or(|v| if hi_inc { n <= v } else { n < v })
                    });
                    let (got, _, _) = run(&f, &f.composite, &conds, ALL);
                    assert_eq!(
                        sorted(got),
                        want,
                        "grp {g} name {lo:?}..{hi:?} {lo_inc} {hi_inc}"
                    );
                }
            }
        }
    }
    assert!(!names.is_empty());
}

/// `composite_scan` returns exactly the features of the query, not a superset that `select`
/// would then filter.
#[test]
fn composite_scan_is_exact() {
    let f = build(6000);
    let (mut s, _) = readers(&f, &f.composite);
    s.set_limit(usize::MAX);
    let cols = ["grp", "name", "num", "when"];
    for g in [-2i64, 0, 3] {
        for lo in [
            exc(Str("a")),
            inc(Str("a")),
            exc(Str("a\0")),
            inc(Str("ab")),
        ] {
            for hi in [inc(Str("b")), exc(Str("b")), Bound::Unbounded] {
                let got = s.composite_scan(&cols, &[Int(g)], Some((lo, hi))).unwrap();
                let in_lo = |n: &str| match lo {
                    Bound::Included(Str(v)) => n >= v,
                    Bound::Excluded(Str(v)) => n > v,
                    _ => true,
                };
                let in_hi = |n: &str| match hi {
                    Bound::Included(Str(v)) => n <= v,
                    Bound::Excluded(Str(v)) => n < v,
                    _ => true,
                };
                let want = expected(&f, |r| {
                    is(r.grp, g) && r.name.as_deref().is_some_and(|n| in_lo(n) && in_hi(n))
                });
                assert_eq!(sorted(got), want, "grp {g} {lo:?}..{hi:?}");
            }
        }
        // A prefix, and a prefix of two columns.
        let got = s.composite_scan(&cols, &[Int(g)], None).unwrap();
        assert_eq!(sorted(got), expected(&f, |r| is(r.grp, g)));
        let got = s.composite_scan(&cols, &[Int(g), Str("a")], None).unwrap();
        assert_eq!(
            sorted(got),
            expected(&f, |r| is(r.grp, g) && r.name.as_deref() == Some("a"))
        );
    }
}

/// A range on the third column, after equalities on two with a string between.
#[test]
fn range_after_two_equalities() {
    let f = build(8000);
    for name in ["a", "a\0", ""] {
        let conds = [
            Condition::eq("grp", Int(0)),
            Condition::eq("name", Str(name)),
            Condition::range("num", exc(Int(-3)), inc(Int(2))),
        ];
        let want = expected(&f, |r| {
            is(r.grp, 0)
                && r.name.as_deref() == Some(name)
                && r.num.is_some_and(|v| v > -3 && v <= 2)
        });
        let (got, _, _) = run(&f, &f.composite, &conds, ALL);
        assert_eq!(sorted(got), want, "name {name:?}");
    }
}

/// A range on a column excludes the features that end the key before that column, and an equality
/// prefix includes them.
#[test]
fn features_without_a_later_value_are_found_by_the_prefix_and_not_by_a_range() {
    let f = build(6000);
    assert!(f.rows.iter().any(|r| r.grp.is_some() && r.name.is_none()));
    let g = 1i64;
    let prefix = expected(&f, |r| is(r.grp, g));
    let with_name = expected(&f, |r| is(r.grp, g) && r.name.is_some());
    assert!(prefix.len() > with_name.len());
    let (got, _, _) = run(&f, &f.composite, &[Condition::eq("grp", Int(g))], ALL);
    assert_eq!(sorted(got), prefix);
    let all_names = Condition::range("name", Bound::Unbounded, Bound::Unbounded);
    let (got, _, _) = run(
        &f,
        &f.composite,
        &[Condition::eq("grp", Int(g)), all_names],
        ALL,
    );
    assert_eq!(sorted(got), with_name);
}

#[test]
fn a_query_the_index_cannot_serve_still_works_through_single_column_indexes() {
    let f = build(3000);
    // `num` alone is not a leftmost prefix of the first index, but the second one starts with it.
    let (got, _, _) = run(&f, &f.composite, &[Condition::eq("num", Int(2))], ALL);
    assert_eq!(sorted(got), expected(&f, |r| is(r.num, 2)));
    // `name` alone has no index but the trigram one in the composite file, and a condition on
    // `id` has none: the query fails the same way it does without composite indexes.
    let (mut s, mut d) = readers(&f, &f.composite);
    let conds = [Condition::eq("id", Int(1))];
    assert!(select(&mut s, &mut d, &conds, ALL, |_, _| Ok(())).is_err());
    // A condition on a column with no index at all is an error, as without composite indexes.
    let conds = [Condition::eq("grp", Int(0)), Condition::eq("id", Int(30))];
    assert!(select(&mut s, &mut d, &conds, ALL, |_, _| Ok(())).is_err());
    // A condition that no composite index answers uses a single column index, and is checked on
    // the features the composite index finds.
    let mixed = write_mixed(&f);
    let conds = [
        Condition::eq("grp", Int(0)),
        Condition::eq("name", Str("a")),
        Condition::eq("id", Int(30)),
    ];
    let (got, _, _) = run(&f, &mixed, &conds, ALL);
    assert_eq!(
        sorted(got),
        expected(&f, |r| is(r.grp, 0)
            && r.name.as_deref() == Some("a")
            && r.id == 30)
    );
    // A substring condition combines with the composite index.
    let conds = [
        Condition::eq("grp", Int(0)),
        Condition::contains("name", "zz"),
    ];
    let (got, _, _) = run(&f, &f.composite, &conds, ALL);
    assert_eq!(
        sorted(got),
        expected(&f, |r| is(r.grp, 0) && r.name.as_deref() == Some("zz"))
    );
}

/// Composite indexes beside a single column index of a column that they do not start with.
fn write_mixed(f: &Fixture) -> Vec<u8> {
    let mut out = Vec::new();
    write_sidecar(
        Cursor::new(&f.data.bytes),
        &[
            IndexSpec::composite_btree(&["grp", "name"]),
            IndexSpec::unique_btree("id"),
        ],
        &mut out,
    )
    .unwrap();
    out
}

#[test]
fn limits_give_the_same_features_as_the_single_column_plan() {
    let f = build(8000);
    let cases: Vec<Vec<Condition>> = vec![
        vec![
            Condition::eq("grp", Int(0)),
            Condition::eq("name", Str("a")),
        ],
        vec![
            Condition::eq("grp", Int(0)),
            Condition::eq("name", Str("zz")),
            Condition::eq("num", Int(2)),
        ],
        vec![Condition::eq("grp", Int(1))],
        vec![
            Condition::eq("num", Int(1)),
            Condition::range("grp", inc(Int(-1)), exc(Int(2))),
        ],
    ];
    for conds in &cases {
        let full = sorted(run(&f, &f.single, conds, ALL).0);
        for limit in [1, 5, 40, 100, 100_000] {
            let (a, cut_a, _) = run(&f, &f.composite, conds, limit);
            let (b, cut_b, _) = run(&f, &f.single, conds, limit);
            assert_eq!(
                (a.len(), cut_a),
                (b.len(), cut_b),
                "limit {limit} {conds:?}"
            );
            assert_eq!(cut_a, full.len() > limit);
            // Features come in file order, and are all matches.
            assert!(a.windows(2).all(|w| w[0] < w[1]), "{a:?}");
            assert!(a.iter().all(|o| full.contains(o)));
        }
    }
}

#[test]
fn a_composite_lookup_reads_less_than_the_single_column_plan() {
    // Many features per `grp` and per `name`, few per pair, as in the issue.
    let n = 60_000usize;
    let rows: Vec<Vec<Option<V>>> = (0..n)
        .map(|i| {
            vec![
                Some(V::Int((i % 40) as i32)),
                Some(V::Str(match i % 3 {
                    0 => "x",
                    1 => "y",
                    _ => "z",
                })),
                None,
                None,
                Some(V::Int(i as i32)),
            ]
        })
        .collect();
    let data = build_data(&COLUMNS, &rows);
    let write = |specs: &[IndexSpec]| {
        let mut out = Vec::new();
        write_sidecar(Cursor::new(&data.bytes), specs, &mut out).unwrap();
        out
    };
    let composite = write(&[IndexSpec::unique_composite_btree(&["grp", "name", "id"])]);
    let pair = write(&[IndexSpec::composite_btree(&["grp", "name"])]);
    let single = write(&[IndexSpec::btree("grp"), IndexSpec::btree("name")]);
    let rows_of = |i: usize| (i % 40, i % 3);
    let f = Fixture {
        rows: Vec::new(),
        data,
        composite: pair,
        single,
    };
    let conds = [
        Condition::eq("grp", Int(7)),
        Condition::eq("name", Str("y")),
    ];
    let want: Vec<u64> = (0..n)
        .filter(|&i| rows_of(i) == (7, 1))
        .map(|i| f.data.offsets[i])
        .collect();
    assert_eq!(want.len(), n / 120);
    for limit in [ALL, 100] {
        let (a, _, sa) = run(&f, &f.composite, &conds, limit);
        let (b, _, sb) = run(&f, &f.single, &conds, limit);
        assert_eq!(sorted(a), sorted(b));
        assert!(sa.bytes < sb.bytes, "limit {limit}: {sa:?} vs {sb:?}");
        assert!(
            sa.requests <= sb.requests,
            "limit {limit}: {sa:?} vs {sb:?}"
        );
    }
    // The key of three columns is unique, so a point lookup is one list of one feature.
    let (mut s, _) = readers(&f, &composite);
    let ids = s
        .composite_scan(
            &["grp", "name", "id"],
            &[Int(7), Str("y"), Int(7 + 120)],
            None,
        )
        .unwrap();
    assert_eq!(ids, vec![f.data.offsets[127]]);
}

#[test]
fn the_writer_checks_the_columns() {
    let f = build(200);
    let try_write = |spec: IndexSpec| {
        let mut out = Vec::new();
        write_sidecar(Cursor::new(&f.data.bytes), &[spec], &mut out)
    };
    assert!(try_write(IndexSpec::composite_btree(&["grp", "grp"])).is_err());
    assert!(try_write(IndexSpec::composite_btree(&["grp", "nope"])).is_err());
    assert!(try_write(IndexSpec::composite_btree(&[])).is_err());
    // One column is the single column index.
    assert!(try_write(IndexSpec::composite_btree(&["grp"])).is_ok());
    // A uniqueness check includes the shorter keys.
    assert!(try_write(IndexSpec::unique_composite_btree(&["grp", "name"])).is_err());
    assert!(try_write(IndexSpec::unique_composite_btree(&["id", "grp"])).is_ok());
    let mut bad = IndexSpec::trigram("name");
    bad.columns.push("grp".into());
    assert!(try_write(bad).is_err());
}

/// A reader that only knows one column skips an index with more. Here, the check is the other
/// way around: the composite index of one column is the same bytes as a single column index.
#[test]
fn a_composite_index_of_one_column_is_the_single_column_index() {
    let f = build(500);
    let mut a = Vec::new();
    let mut b = Vec::new();
    write_sidecar(
        Cursor::new(&f.data.bytes),
        &[IndexSpec::btree("num")],
        &mut a,
    )
    .unwrap();
    write_sidecar(
        Cursor::new(&f.data.bytes),
        &[IndexSpec::composite_btree(&["num"])],
        &mut b,
    )
    .unwrap();
    assert_eq!(a, b);
}

#[test]
fn random_queries_agree_with_a_scan() {
    let f = build(3000);
    let mut r = Rng(4242);
    for _ in 0..300 {
        let g = (r.next() * 6.0) as i64 - 2;
        let nm = NAMES[(r.next() * 9.0) as usize];
        let nu = (r.next() * 12.0) as i64 - 6;
        let use_name = r.next() < 0.7;
        let use_num = r.next() < 0.5;
        let lim = [ALL, 3, 100][(r.next() * 3.0) as usize];
        let mut conds = vec![Condition::eq("grp", Int(g))];
        if use_name {
            conds.push(Condition::eq("name", Str(nm)));
        }
        if use_num {
            conds.push(Condition::eq("num", Int(nu)));
        }
        let want = expected(&f, |x| {
            is(x.grp, g)
                && (!use_name || x.name.as_deref() == Some(nm))
                && (!use_num || is(x.num, nu))
        });
        let (got, cut, _) = run(&f, &f.composite, &conds, lim);
        assert_eq!(cut, want.len() > lim, "{conds:?} {lim}");
        assert_eq!(got.len(), want.len().min(lim), "{conds:?} {lim}");
        assert!(got.iter().all(|o| want.contains(o)), "{conds:?}");
        if lim == ALL {
            assert_eq!(sorted(got), want, "{conds:?}");
        }
    }
}
