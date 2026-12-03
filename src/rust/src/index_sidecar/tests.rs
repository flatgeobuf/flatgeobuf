use super::*;
use crate::{ColumnType, FgbWriter, FgbWriterOptions, GeometryType};
use geozero::{ColumnValue, FeatureProperties, PropertyProcessor};
use std::io::Cursor;

struct Row {
    id: i32,
    grp: i32,
    name: String,
    score: f64,
    ts: String,
}

fn rows(n: usize) -> Vec<Row> {
    let words = [
        "Alpha",
        "BETA",
        "gamma",
        "Delta",
        "Stra\u{df}e",
        "\u{c4}rger",
        "omega",
    ];
    (0..n)
        .map(|i| Row {
            id: i as i32 * 3 - 100,
            grp: (i % 10) as i32,
            name: format!(
                "{} {} #{i:05}",
                words[i % words.len()],
                words[(i / 7) % words.len()]
            ),
            score: if i % 50 == 0 {
                -0.0
            } else {
                (i % 97) as f64 / 4.0 - 5.0
            },
            ts: format!("20{:02}-{:02}-15T10:00:00Z", i % 30, i % 12 + 1),
        })
        .collect()
}

fn build(rows: &[Row], spatial: bool) -> Vec<u8> {
    let mut w = FgbWriter::create_with_options(
        "t",
        GeometryType::Point,
        FgbWriterOptions {
            write_index: spatial,
            ..Default::default()
        },
    )
    .unwrap();
    w.add_column("id", ColumnType::Int, |_, _| {});
    w.add_column("grp", ColumnType::Int, |_, _| {});
    w.add_column("name", ColumnType::String, |_, _| {});
    w.add_column("score", ColumnType::Double, |_, _| {});
    w.add_column("ts", ColumnType::DateTime, |_, _| {});
    w.add_column("blob", ColumnType::Binary, |_, _| {});
    for (i, r) in rows.iter().enumerate() {
        let g: geo_types::Geometry<f64> =
            geo_types::Point::new((i % 360) as f64 - 180.0, (i % 170) as f64 - 85.0).into();
        w.add_feature_geom(g, |f| {
            f.property(0, "id", &ColumnValue::Int(r.id)).unwrap();
            f.property(1, "grp", &ColumnValue::Int(r.grp)).unwrap();
            f.property(2, "name", &ColumnValue::String(&r.name))
                .unwrap();
            f.property(3, "score", &ColumnValue::Double(r.score))
                .unwrap();
            f.property(4, "ts", &ColumnValue::DateTime(&r.ts)).unwrap();
            f.property(5, "blob", &ColumnValue::Binary(&[1, 2, 3]))
                .unwrap();
        })
        .unwrap();
    }
    let mut out = Vec::new();
    w.write(&mut out).unwrap();
    out
}

fn sidecar(data: &[u8], specs: &[IndexSpec]) -> Vec<u8> {
    let mut out = Vec::new();
    write_sidecar(Cursor::new(data), specs, &mut out).unwrap();
    out
}

/// (offset, id, name, grp) of each feature in file order, found by walking the feature
/// section independently of the sidecar code.
fn scan(data: &[u8]) -> Vec<(u64, i32, String, i32)> {
    let mut f = fetcher(data);
    let h = crate::header_generated::size_prefixed_root_as_header(&data[8..]).unwrap();
    let n = h.features_count() as usize;
    let idx = if h.index_node_size() > 0 && n > 0 {
        crate::packed_r_tree::PackedRTree::index_size(n, h.index_node_size())
    } else {
        0
    };
    let mut at = 12 + u32::from_le_bytes(data[8..12].try_into().unwrap()) as usize + idx;
    let mut pos = 0u64;
    let mut out = Vec::new();
    while at < data.len() {
        let size = u32::from_le_bytes(data[at..at + 4].try_into().unwrap()) as usize;
        let feat = f.get(pos).unwrap();
        out.push((
            pos,
            feat.property::<i32>("id").unwrap(),
            feat.property::<String>("name").unwrap(),
            feat.property::<i32>("grp").unwrap(),
        ));
        pos += 4 + size as u64;
        at += 4 + size;
    }
    out
}

fn open(sc: &[u8], data: &[u8]) -> SidecarReader<Cursor<Vec<u8>>> {
    open_with(Cursor::new(sc.to_vec()), data).unwrap()
}

/// Open with an arbitrary sidecar source, giving the reader the data file header and size.
fn open_with<R: RangeRead>(src: R, data: &[u8]) -> crate::Result<SidecarReader<R>> {
    SidecarReader::open(src, data, data.len() as u64)
}

/// Reads features of an in-memory data file one at a time.
fn fetcher(data: &[u8]) -> RangeFeatureFetcher<Cursor<Vec<u8>>> {
    RangeFeatureFetcher::open(Cursor::new(data.to_vec()), FetchConfig::default()).unwrap()
}

#[test]
fn naming() {
    assert_eq!(sidecar_name("parcels.fgb"), "parcels.fgb.fgx");
}

#[test]
fn btree_lookup_and_range_with_and_without_spatial_index() {
    let rs = rows(2500);
    for spatial in [true, false] {
        let data = build(&rs, spatial);
        let sc = sidecar(
            &data,
            &[IndexSpec::unique_btree("id"), IndexSpec::btree("grp")],
        );
        let mut r = open(&sc, &data);
        let all = scan(&data);
        assert_eq!(all.len(), 2500);
        for want in [-100, -97, 4, 1000, 7397, 7400] {
            let exp: Vec<u64> = all.iter().filter(|x| x.1 == want).map(|x| x.0).collect();
            assert_eq!(
                r.lookup("id", KeyValue::Int(i64::from(want))).unwrap(),
                exp,
                "id {want}"
            );
        }
        for g in 0..10 {
            let mut exp: Vec<u64> = all.iter().filter(|x| x.3 == g).map(|x| x.0).collect();
            exp.sort();
            assert_eq!(r.lookup("grp", KeyValue::Int(i64::from(g))).unwrap(), exp);
        }
        let mut exp: Vec<u64> = all
            .iter()
            .filter(|x| x.1 >= 500 && x.1 < 900)
            .map(|x| x.0)
            .collect();
        exp.sort();
        let got = r
            .range(
                "id",
                Bound::Included(KeyValue::Int(500)),
                Bound::Excluded(KeyValue::Int(900)),
            )
            .unwrap();
        assert_eq!(got, exp);
        assert_eq!(
            r.range("id", Bound::Unbounded, Bound::Unbounded)
                .unwrap()
                .len(),
            2500
        );
        let got = r
            .range("grp", Bound::Excluded(KeyValue::Int(7)), Bound::Unbounded)
            .unwrap();
        assert_eq!(got.len(), 500);
        let empty = r
            .range(
                "id",
                Bound::Included(KeyValue::Int(9)),
                Bound::Excluded(KeyValue::Int(9)),
            )
            .unwrap();
        assert!(empty.is_empty());
        let mut f = fetcher(&data);
        let o = r.lookup("id", KeyValue::Int(497)).unwrap()[0];
        assert_eq!(f.get(o).unwrap().property::<i32>("id").unwrap(), 497);
    }
}

#[test]
fn float_and_datetime_indexes() {
    let rs = rows(600);
    let data = build(&rs, true);
    let sc = sidecar(&data, &[IndexSpec::btree("score"), IndexSpec::btree("ts")]);
    let mut r = open(&sc, &data);
    let exp = rs.iter().filter(|x| x.score == 0.0).count();
    assert!(exp > 0);
    assert_eq!(r.lookup("score", KeyValue::Float(0.0)).unwrap().len(), exp);
    assert_eq!(r.lookup("score", KeyValue::Float(-0.0)).unwrap().len(), exp);
    let n = rs.iter().filter(|x| x.ts == "2003-04-15T10:00:00Z").count();
    assert!(n > 0);
    let same_instant = KeyValue::DateTime("2003-04-15T12:00:00+02:00");
    assert_eq!(r.lookup("ts", same_instant).unwrap().len(), n);
    let from = Bound::Included(KeyValue::DateTime("2010-01-01T00:00:00Z"));
    let got = r.range("ts", from, Bound::Unbounded).unwrap();
    assert_eq!(
        got.len(),
        rs.iter().filter(|x| x.ts.as_str() >= "2010").count()
    );
}

#[test]
fn trigram_candidates_are_a_superset_and_exact_after_check() {
    let rs = rows(3000);
    let data = build(&rs, true);
    let sc = sidecar(&data, &[IndexSpec::trigram("name")]);
    let mut r = open(&sc, &data);
    // Requests are free, so the planner always prefers the index over a scan.
    r.set_cost_model(CostModel::FREE);
    let all = scan(&data);
    let folded = |s: &str| super::codec::case_fold(s);
    let pats = [
        "alpha",
        "BETA gam",
        "#00042",
        "stra\u{df}e",
        "\u{e4}rger o",
        "zzz",
        "a #0",
        "mega #02999",
    ];
    let mut used_index = 0;
    for pat in pats {
        // The planner scans when a pattern matches most features; nothing to check then.
        let Some(cand) = r.substring("name", pat).unwrap() else {
            continue;
        };
        used_index += 1;
        let exp: Vec<u64> = all
            .iter()
            .filter(|x| folded(&x.2).contains(&folded(pat)))
            .map(|x| x.0)
            .collect();
        assert!(
            exp.iter().all(|o| cand.contains(o)),
            "missing candidates for {pat:?}"
        );
        let mut f = fetcher(&data);
        let checked: Vec<u64> = cand
            .iter()
            .copied()
            .filter(|&o| {
                let name = f.get(o).unwrap().property::<String>("name").unwrap();
                folded(&name).contains(&folded(pat))
            })
            .collect();
        assert_eq!(checked, exp, "{pat:?}");
    }
    assert!(
        used_index >= 5,
        "only {used_index} of {} patterns used the index",
        pats.len()
    );
    assert!(r.substring("name", "ab").unwrap().is_none());
    assert!(r.substring("name", "\u{c4}\u{e4}").unwrap().is_none());
}

#[test]
fn empty_index() {
    let data = build(&[], true);
    let sc = sidecar(
        &data,
        &[IndexSpec::unique_btree("id"), IndexSpec::trigram("name")],
    );
    let mut r = open(&sc, &data);
    assert!(r.lookup("id", KeyValue::Int(1)).unwrap().is_empty());
    assert!(
        r.range("id", Bound::Unbounded, Bound::Unbounded)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        r.substring("name", "abc").unwrap().unwrap(),
        Vec::<u64>::new()
    );
}

#[test]
fn single_feature_is_a_root_leaf() {
    let data = build(&rows(1), false);
    let sc = sidecar(&data, &[IndexSpec::unique_btree("id")]);
    let mut r = open(&sc, &data);
    assert_eq!(r.lookup("id", KeyValue::Int(-100)).unwrap(), vec![0]);
    assert!(r.lookup("id", KeyValue::Int(-99)).unwrap().is_empty());
}

#[test]
fn deep_tree_with_long_keys() {
    let rs: Vec<Row> = (0..12_000)
        .map(|i| Row {
            id: i,
            grp: 0,
            name: format!("{:0>150}", i * 7919 % 100_003),
            score: 0.0,
            ts: "2000-01-01T00:00:00Z".into(),
        })
        .collect();
    let data = build(&rs, true);
    let sc = sidecar(&data, &[IndexSpec::btree("name")]);
    let dir = super::index_generated::size_prefixed_root_as_directory(&sc[8..]).unwrap();
    let height = dir.indexes().get(0).height();
    assert!(height >= 3, "height {height}");
    let mut r = open(&sc, &data);
    r.reset_stats();
    let k = format!("{:0>150}", 39_595);
    assert_eq!(r.lookup("name", KeyValue::Str(&k)).unwrap().len(), 1);
    // Root-first layout: one request for all internal pages, one for the leaf.
    let idx = dir.indexes().get(0);
    assert_eq!(idx.root_offset(), 0);
    assert!(idx.upper_length() >= idx.root_length());
    assert_eq!(r.stats().requests, 2);
    assert_eq!(r.stats().rounds, 2);
    // The internal pages are now cached: only the leaf is fetched.
    r.reset_stats();
    let k2 = format!("{:0>150}", 7_919);
    assert_eq!(r.lookup("name", KeyValue::Str(&k2)).unwrap().len(), 1);
    assert_eq!(r.stats().requests, 1);
    assert_eq!(
        r.range("name", Bound::Unbounded, Bound::Unbounded)
            .unwrap()
            .len(),
        12_000
    );
}

#[test]
fn rejects_bad_magic_and_truncated_sidecar() {
    let a = build(&rows(50), true);
    let sc = sidecar(&a, &[IndexSpec::btree("id")]);
    let mut bad = sc.clone();
    bad[0] = b'x';
    assert!(open_with(Cursor::new(bad), &a).is_err());
    assert!(open_with(Cursor::new(sc[..10].to_vec()), &a).is_err());
    // Matching the data file is the caller's job: another file with the same columns opens.
    let b = build(&rows(51), true);
    assert!(open_with(Cursor::new(sc), &b).is_ok());
}

#[test]
fn writer_rejects_bad_input() {
    let data = build(&rows(20), true);
    let fails = |spec: IndexSpec| write_sidecar(Cursor::new(&data), &[spec], Vec::new()).is_err();
    assert!(fails(IndexSpec::btree("nope")));
    assert!(fails(IndexSpec::btree("blob")));
    assert!(fails(IndexSpec::trigram("id")));
    assert!(fails(IndexSpec::unique_btree("grp")));
    assert!(!fails(IndexSpec::btree("id")));
}

#[test]
fn query_errors() {
    let data = build(&rows(30), true);
    let sc = sidecar(&data, &[IndexSpec::btree("id")]);
    let mut r = open(&sc, &data);
    assert!(r.has_btree("id"));
    assert!(!r.has_trigram("id"));
    assert!(r.lookup("grp", KeyValue::Int(1)).is_err());
    assert!(r.lookup("id", KeyValue::Str("x")).is_err());
}

#[test]
fn corrupt_pages_error_instead_of_panicking() {
    let data = build(&rows(500), true);
    let sc = sidecar(
        &data,
        &[IndexSpec::btree("grp"), IndexSpec::trigram("name")],
    );
    let start = sc.len() - 3000;
    for i in (start..sc.len()).step_by(7) {
        let mut bad = sc.clone();
        bad[i] ^= 0xff;
        if let Ok(mut r) = open_with(Cursor::new(bad), &data) {
            let _ = r.lookup("grp", KeyValue::Int(3));
            let _ = r.range("grp", Bound::Unbounded, Bound::Unbounded);
            let _ = r.substring("name", "alpha");
        }
    }
}

#[test]
fn intersect_lists() {
    assert_eq!(intersect(&[1, 3, 5, 9], &[3, 4, 9, 10]), vec![3, 9]);
    assert!(intersect(&[], &[1]).is_empty());
}

#[allow(dead_code)]
fn _unused(_: &dyn PropertyProcessor) {}

/// A source that counts calls, to check opening and batching.
struct Counting {
    data: Vec<u8>,
    calls: std::rc::Rc<std::cell::Cell<(u64, u64)>>, // (read_range calls, read_ranges calls)
}

impl RangeRead for Counting {
    fn read_range(&mut self, offset: u64, len: u64) -> crate::Result<Vec<u8>> {
        let (a, b) = self.calls.get();
        self.calls.set((a + 1, b));
        let s = (offset as usize).min(self.data.len());
        let e = (s + len as usize).min(self.data.len());
        Ok(self.data[s..e].to_vec())
    }
    fn read_ranges(&mut self, ranges: &[(u64, u64)]) -> crate::Result<Vec<Vec<u8>>> {
        let (a, b) = self.calls.get();
        self.calls.set((a, b + 1));
        ranges
            .iter()
            .map(|&(o, l)| {
                let s = (o as usize).min(self.data.len());
                let e = (s + l as usize).min(self.data.len());
                Ok(self.data[s..e].to_vec())
            })
            .collect()
    }
}

#[test]
fn open_is_one_request_and_trigram_lookups_are_batched() {
    let rs = rows(3000);
    let data = build(&rs, true);
    let sc = sidecar(
        &data,
        &[IndexSpec::unique_btree("id"), IndexSpec::trigram("name")],
    );
    let calls = std::rc::Rc::new(std::cell::Cell::new((0, 0)));
    let src = Counting {
        data: sc.clone(),
        calls: calls.clone(),
    };
    let mut r = open_with(src, &data).unwrap();
    assert_eq!(calls.get(), (1, 0), "open needs one read");
    assert_eq!(r.stats().requests, 1);
    r.set_cost_model(CostModel::FREE);
    // A multi-trigram substring query descends all keys together: a few batches, however
    // many trigrams the pattern has.
    r.reset_stats();
    let cand = r.substring("name", "alpha beta #000").unwrap().unwrap();
    assert!(!cand.is_empty());
    let rounds = r.stats().rounds;
    assert!(rounds <= 8, "rounds {rounds}");
    assert!(
        r.stats().requests > rounds,
        "requests should be batched into fewer rounds"
    );
    let (single, batches) = calls.get();
    assert_eq!(single, 1);
    assert!(batches >= 1);
}

#[test]
fn short_reads_are_rejected() {
    struct Short(Vec<u8>);
    impl RangeRead for Short {
        fn read_range(&mut self, offset: u64, len: u64) -> crate::Result<Vec<u8>> {
            let s = (offset as usize).min(self.0.len());
            let e = (s + len as usize).min(self.0.len());
            // Drops the last byte of every range after the open prefix.
            Ok(self.0[s..e.saturating_sub(usize::from(offset > 0))].to_vec())
        }
    }
    let data = build(&rows(2000), true);
    let sc = sidecar(&data, &[IndexSpec::btree("grp")]);
    if let Ok(mut r) = open_with(Short(sc), &data) {
        assert!(r.range("grp", Bound::Unbounded, Bound::Unbounded).is_err());
    }
}

#[test]
fn planner_chooses_between_index_and_scan() {
    let rs = rows(20_000);
    let data = build(&rs, true);
    let sc = sidecar(&data, &[IndexSpec::trigram("name")]);
    let mut r = open(&sc, &data);
    r.set_cost_model(CostModel::LOCAL);

    assert_eq!(
        r.plan_substring("name", "ab").unwrap(),
        SubstringPlan::TooShort
    );
    assert_eq!(
        r.plan_substring("name", "zzzq").unwrap(),
        SubstringPlan::NoMatch
    );
    assert_eq!(r.substring("name", "zzzq").unwrap(), Some(Vec::new()));

    // A selective pattern uses the index.
    match r.plan_substring("name", "#12345").unwrap() {
        SubstringPlan::Lookup { max_candidates, .. } => assert!(max_candidates < 200),
        p => panic!("{p:?}"),
    }
    let all = scan(&data);
    let cand = r.substring("name", "#12345").unwrap().unwrap();
    let exp: Vec<u64> = all
        .iter()
        .filter(|x| x.2.contains("#12345"))
        .map(|x| x.0)
        .collect();
    assert_eq!(exp.len(), 1);
    assert!(exp.iter().all(|o| cand.contains(o)));

    // " #1" occurs in half of all names. Reading half of the features in merged ranges costs
    // about as much as a scan, so either answer is fine, but an index answer must be complete.
    if let Some(cand) = r.substring("name", " #1").unwrap() {
        let exp = all.iter().filter(|x| x.2.contains(" #1")).map(|x| x.0);
        assert!(exp.into_iter().all(|o| cand.contains(&o)));
    }
    // The estimate for reading every feature is about the size of the feature section, and
    // grows with the number of candidates.
    let section = (data.len() - all[0].0 as usize) as f64;
    let every = r.estimate_fetch_cost(rs.len() as f64);
    assert!(
        every > 0.5 * section && every < 2.0 * section + 1e6,
        "{every} vs {section}"
    );
    assert!(r.estimate_fetch_cost(10.0) < r.estimate_fetch_cost(1000.0));

    // Planning fetches no posting list: only tree pages.
    r.reset_stats();
    r.plan_substring("name", "alpha beta").unwrap();
    assert!(r.stats().bytes < 100_000, "{:?}", r.stats());
}

#[test]
fn planner_scans_when_everything_matches_and_uses_the_index_for_one_candidate() {
    let data = build(&rows(100), true);
    let sc = sidecar(&data, &[IndexSpec::trigram("name")]);
    let mut r = open(&sc, &data);
    // "#000" occurs in every name: reading all features one group at a time costs more than
    // scanning them, with remote and with free requests.
    assert!(r.substring("name", "#000").unwrap().is_none());
    r.set_cost_model(CostModel::FREE);
    assert!(r.substring("name", "#000").unwrap().is_none());
    // One candidate is cheaper than the whole feature section either way.
    assert!(r.substring("name", "#00042").unwrap().is_some());
    r.set_cost_model(CostModel::REMOTE);
    assert!(r.substring("name", "#00042").unwrap().is_some());
}

/// A source over an in-memory file that records the ranges it was asked for.
struct Recording {
    data: Vec<u8>,
    log: std::rc::Rc<std::cell::RefCell<Vec<(u64, u64)>>>,
}

impl RangeRead for Recording {
    fn read_range(&mut self, offset: u64, len: u64) -> crate::Result<Vec<u8>> {
        self.log.borrow_mut().push((offset, len));
        let s = (offset as usize).min(self.data.len());
        let e = (s + len as usize).min(self.data.len());
        Ok(self.data[s..e].to_vec())
    }
}

#[test]
fn range_fetcher_matches_the_plain_fetcher() {
    let rs = rows(3000);
    let data = build(&rs, true);
    let all = scan(&data);
    let log = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let src = Recording {
        data: data.clone(),
        log: log.clone(),
    };
    let cfg = FetchConfig {
        merge_gap: 2048,
        tail: 256,
        max_span: 1 << 20,
        parallel: 4,
    };
    let mut f = RangeFeatureFetcher::open(src, cfg).unwrap();
    assert_eq!(
        log.borrow().len(),
        1,
        "open reads the header in one request"
    );

    // Every 7th feature, given out of order and with a duplicate.
    let mut want: Vec<u64> = all.iter().step_by(7).map(|x| x.0).collect();
    want.reverse();
    want.push(want[0]);
    let mut got = Vec::new();
    f.get_many(&want, |off, feat| {
        got.push((off, feat.property::<i32>("id").unwrap()));
        Ok(())
    })
    .unwrap();
    let mut exp: Vec<(u64, i32)> = all.iter().step_by(7).map(|x| (x.0, x.1)).collect();
    got.sort();
    exp.sort();
    assert_eq!(got, exp);
    // Nearby features share requests: far fewer requests than features.
    let requests = f.stats().requests - 1;
    assert!(requests * 4 < exp.len() as u64, "{requests} requests");
    assert_eq!(f.stats().rounds - 1, requests.div_ceil(4));
}

#[test]
fn range_fetcher_rereads_features_longer_than_the_tail() {
    let data = build(&rows(50), false);
    let all = scan(&data);
    let log = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let src = Recording {
        data: data.clone(),
        log: log.clone(),
    };
    // A tail of 8 bytes is shorter than any feature, so every feature needs a second read.
    let cfg = FetchConfig {
        merge_gap: 0,
        tail: 8,
        max_span: 1 << 20,
        parallel: 1,
    };
    let mut f = RangeFeatureFetcher::open(src, cfg).unwrap();
    let offs = [all[3].0, all[30].0];
    let mut ids = Vec::new();
    f.get_many(&offs, |_, feat| {
        ids.push(feat.property::<i32>("id").unwrap());
        Ok(())
    })
    .unwrap();
    assert_eq!(ids, vec![all[3].1, all[30].1]);
    assert_eq!(f.stats().requests, 1 + 2 + 2);
}

#[test]
fn range_fetcher_rejects_bad_offsets() {
    let data = build(&rows(20), true);
    let log = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let mut f = RangeFeatureFetcher::open(
        Recording {
            data: data.clone(),
            log,
        },
        FetchConfig::default(),
    )
    .unwrap();
    let past_end = data.len() as u64 + 100;
    assert!(f.get_many(&[past_end], |_, _| Ok(())).is_err());
    // An offset in the middle of a feature reads garbage and must fail, not panic.
    let _ = f.get_many(&[1], |_, _| Ok(()));
    let _ = f.get_many(&[u64::MAX], |_, _| Ok(()));
}

#[test]
fn merge_gap_follows_the_cost_model() {
    assert_eq!(CostModel::FREE.merge_gap(), 0);
    assert_eq!(CostModel::LOCAL.merge_gap(), 512);
    assert_eq!(CostModel::REMOTE.merge_gap(), 8192);
    let data = build(&rows(100), true);
    let sc = sidecar(&data, &[IndexSpec::trigram("name")]);
    let r = open(&sc, &data);
    let cfg = r.fetch_config();
    assert_eq!(cfg.merge_gap, 8192);
    assert_eq!(cfg.parallel, 8);
    assert!((64..=65_536).contains(&cfg.tail), "{}", cfg.tail);
}

#[test]
fn read_header_and_open_without_the_data_file() {
    let data = build(&rows(300), true);
    let sc = sidecar(&data, &[IndexSpec::unique_btree("id")]);
    let log = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let mut src = Recording {
        data: data.clone(),
        log: log.clone(),
    };
    // A remote client reads the header and learns the size without opening the whole file.
    let header = read_header(&mut src).unwrap();
    assert_eq!(log.borrow().len(), 1, "a small header takes one request");
    assert_eq!(&header[..8], &data[..8]);
    assert!(header.len() < data.len());
    // Extra bytes after the header are accepted and ignored.
    let r = SidecarReader::open(
        Cursor::new(sc.clone()),
        &data[..4096.min(data.len())],
        data.len() as u64,
    );
    assert!(r.is_ok());
    let mut r = SidecarReader::open(Cursor::new(sc), &header, data.len() as u64).unwrap();
    assert_eq!(
        r.lookup("id", KeyValue::Int(-100 + 3 * 7)).unwrap().len(),
        1
    );
    // A truncated header is an error, not a panic.
    assert!(SidecarReader::open(Cursor::new(Vec::new()), &header[..header.len() - 1], 1).is_err());
    assert!(SidecarReader::open(Cursor::new(Vec::new()), &[], 1).is_err());
    assert!(SidecarReader::open(Cursor::new(Vec::new()), b"not a flatgeobuf", 1).is_err());
}

#[test]
fn read_header_takes_two_requests_for_a_large_header() {
    // Many columns make a header longer than the 4 KiB first read.
    let mut w = FgbWriter::create_with_options(
        "wide",
        GeometryType::Point,
        FgbWriterOptions {
            write_index: false,
            ..Default::default()
        },
    )
    .unwrap();
    for i in 0..400 {
        w.add_column(
            &format!("column_with_a_long_name_{i}"),
            ColumnType::Int,
            |_, _| {},
        );
    }
    let g: geo_types::Geometry<f64> = geo_types::Point::new(1.0, 2.0).into();
    w.add_feature_geom(g, |_| {}).unwrap();
    let mut data = Vec::new();
    w.write(&mut data).unwrap();
    let log = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let mut src = Recording {
        data: data.clone(),
        log: log.clone(),
    };
    let header = read_header(&mut src).unwrap();
    assert!(header.len() > 4096);
    assert_eq!(log.borrow().len(), 2);
    let f = RangeFeatureFetcher::open(Cursor::new(data.clone()), FetchConfig::default()).unwrap();
    assert_eq!(f.header_bytes(), &header[..]);
}

#[test]
fn single_feature_get_matches_get_many() {
    let data = build(&rows(200), true);
    let all = scan(&data);
    let mut f = RangeFeatureFetcher::open(
        Cursor::new(data.clone()),
        FetchConfig {
            merge_gap: 0,
            tail: 16,
            max_span: 1 << 20,
            parallel: 1,
        },
    )
    .unwrap();
    f.reset_stats();
    // The tail is shorter than a feature, so each get needs a second request.
    let feat = f.get(all[10].0).unwrap();
    assert_eq!(feat.property::<i32>("id").unwrap(), all[10].1);
    assert_eq!(f.stats().requests, 2);
    assert!(f.get(data.len() as u64 + 10).is_err());
}
