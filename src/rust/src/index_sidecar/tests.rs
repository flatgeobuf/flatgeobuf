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

/// Open with an arbitrary sidecar source, giving the reader the data file header.
fn open_with<R: RangeRead>(src: R, data: &[u8]) -> crate::Result<SidecarReader<R>> {
    SidecarReader::open(src, data)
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
        r.set_limit(usize::MAX);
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
    r.set_limit(usize::MAX);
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
    r.set_limit(usize::MAX);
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
    for pat in pats {
        let cand = r.substring("name", pat).unwrap().unwrap();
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
    r.set_limit(usize::MAX);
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
    r.set_limit(usize::MAX);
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
    r.set_limit(usize::MAX);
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
fn large_internal_pages_are_read_along_the_path() {
    // 300 byte keys make the internal pages of 12,000 entries more than 64 KiB, so lookups
    // walk down from the root instead of fetching every internal page at once.
    let key = |i: u64| format!("{i:0>300}");
    let rs: Vec<Row> = (0..12_000)
        .map(|i| Row {
            id: i,
            grp: 0,
            name: key(i as u64 * 7919 % 100_003),
            score: 0.0,
            ts: "2000-01-01T00:00:00Z".into(),
        })
        .collect();
    let data = build(&rs, true);
    let sc = sidecar(&data, &[IndexSpec::btree("name")]);
    let dir = super::index_generated::size_prefixed_root_as_directory(&sc[8..]).unwrap();
    let idx = dir.indexes().get(0);
    assert!(idx.height() >= 3, "height {}", idx.height());
    assert!(idx.upper_length() > 64 * 1024, "{}", idx.upper_length());

    let mut r = open(&sc, &data);
    r.set_limit(usize::MAX);
    r.reset_stats();
    let k = key(39_595);
    assert_eq!(r.lookup("name", KeyValue::Str(&k)).unwrap().len(), 1);
    // One request per level below the root, which arrived with the open prefix.
    let cold = r.stats();
    assert!(
        (2..=idx.height() as u64).contains(&cold.requests),
        "{cold:?}"
    );
    assert_eq!(cold.rounds, cold.requests);
    assert!(
        cold.bytes < idx.upper_length() / 2,
        "{cold:?} vs {}",
        idx.upper_length()
    );

    // The same leaf again: every internal page is cached, so only the leaf is read.
    r.reset_stats();
    assert_eq!(r.lookup("name", KeyValue::Str(&k)).unwrap().len(), 1);
    assert_eq!(r.stats().requests, 1);

    // Every key is found, and a full range returns all of them.
    for i in (0..12_000).step_by(997) {
        let k = key(i as u64 * 7919 % 100_003);
        assert_eq!(r.lookup("name", KeyValue::Str(&k)).unwrap().len(), 1);
    }
    assert!(
        r.lookup("name", KeyValue::Str(&key(100_004)))
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        r.range("name", Bound::Unbounded, Bound::Unbounded)
            .unwrap()
            .len(),
        12_000
    );
}

#[test]
fn the_limit_cuts_lookups_ranges_and_substrings() {
    // 20 groups of 2000 features: every group is a long posting list, far longer than the 4 KiB
    // that open reads, so lists are read with their own requests.
    let rs: Vec<Row> = (0..40_000)
        .map(|i| Row {
            id: i,
            grp: i % 20,
            name: format!("item {:05}", i),
            score: 0.0,
            ts: "2000-01-01T00:00:00Z".into(),
        })
        .collect();
    let data = build(&rs, true);
    let sc = sidecar(
        &data,
        &[
            IndexSpec::btree("grp"),
            IndexSpec::unique_btree("id"),
            IndexSpec::trigram("name"),
        ],
    );
    let all = scan(&data);
    let group = |g: i32| -> Vec<u64> { all.iter().filter(|x| x.3 == g).map(|x| x.0).collect() };

    let mut r = open(&sc, &data);
    assert_eq!(r.limit(), DEFAULT_LIMIT);
    assert_eq!(DEFAULT_LIMIT, 100);

    // A lookup returns the first limit + 1 offsets of a longer list, and reads only that part.
    let full = {
        r.set_limit(usize::MAX);
        r.reset_stats();
        let v = r.lookup("grp", KeyValue::Int(3)).unwrap();
        assert_eq!(v, group(3));
        assert_eq!(v.len(), 2000);
        v
    };
    let full_bytes = r.stats().bytes;
    r.set_limit(100);
    r.reset_stats();
    assert_eq!(r.lookup("grp", KeyValue::Int(3)).unwrap(), full[..101]);
    assert!(r.stats().bytes < full_bytes, "{:?}", r.stats());
    // The boundary: exactly the limit is complete, one more is visibly longer.
    r.set_limit(2000);
    assert_eq!(r.lookup("grp", KeyValue::Int(3)).unwrap(), full);
    r.set_limit(1999);
    assert_eq!(r.lookup("grp", KeyValue::Int(3)).unwrap(), full);
    r.set_limit(1998);
    assert_eq!(r.lookup("grp", KeyValue::Int(3)).unwrap(), full[..1999]);
    r.set_limit(1);
    assert_eq!(r.lookup("grp", KeyValue::Int(3)).unwrap(), full[..2]);
    r.set_limit(0);
    assert_eq!(r.limit(), 1, "a limit of 0 is raised to 1");

    // A range stops once it has limit + 1 offsets, taking the smallest keys, and reads less.
    r.set_limit(usize::MAX);
    r.reset_stats();
    let everything = r.range("grp", Bound::Unbounded, Bound::Unbounded).unwrap();
    assert_eq!(everything.len(), 40_000);
    let full_range = r.stats();
    r.set_limit(100);
    r.reset_stats();
    let cut = r.range("grp", Bound::Unbounded, Bound::Unbounded).unwrap();
    assert_eq!(cut, group(0)[..101]);
    assert!(r.stats().bytes < full_range.bytes / 4);
    // Many single feature keys: the features of the 101 smallest ids, with offsets in ascending
    // order (the file is in spatial order, so that is not id order). The leaf pages beyond the
    // first few are not read.
    r.set_limit(usize::MAX);
    r.reset_stats();
    let all_ids = r.range("id", Bound::Unbounded, Bound::Unbounded).unwrap();
    assert_eq!(all_ids.len(), 40_000);
    let all_ids_stats = r.stats();
    r.set_limit(100);
    r.reset_stats();
    let by_id = r
        .range("id", Bound::Included(KeyValue::Int(10)), Bound::Unbounded)
        .unwrap();
    assert!(
        r.stats().bytes < all_ids_stats.bytes / 10,
        "{:?} vs {all_ids_stats:?}",
        r.stats()
    );
    let mut ids: Vec<&(u64, i32, String, i32)> = all.iter().filter(|x| x.1 >= 10).collect();
    ids.sort_by_key(|x| x.1);
    let mut expect: Vec<u64> = ids.iter().take(101).map(|x| x.0).collect();
    expect.sort_unstable();
    assert_eq!(by_id, expect);
    r.set_limit(39_990);
    let rest = r
        .range("id", Bound::Included(KeyValue::Int(10)), Bound::Unbounded)
        .unwrap();
    assert_eq!(rest.len(), 39_990, "exactly the limit is complete");
    r.set_limit(39_989);
    let rest = r
        .range("id", Bound::Included(KeyValue::Int(10)), Bound::Unbounded)
        .unwrap();
    assert_eq!(rest.len(), 39_990, "one more than the limit is visible");

    // Substring: a pattern of 3 code points reads the start of its one list.
    r.set_limit(100);
    r.reset_stats();
    let cand = r.substring("name", "tem").unwrap().unwrap();
    assert_eq!(cand.len(), 101);
    assert!(cand.windows(2).all(|w| w[0] < w[1]));
    let cut_bytes = r.stats().bytes;
    r.set_limit(usize::MAX);
    r.reset_stats();
    assert_eq!(r.substring("name", "tem").unwrap().unwrap().len(), 40_000);
    assert!(
        cut_bytes < r.stats().bytes / 4,
        "{cut_bytes} {:?}",
        r.stats()
    );
    // A longer pattern has candidates cut at limit + 1 too.
    r.set_limit(10);
    assert_eq!(r.substring("name", "item 0").unwrap().unwrap().len(), 11);
    assert_eq!(r.substring("name", "item 00042").unwrap().unwrap().len(), 1);
}

#[test]
fn a_prefix_of_a_list_of_wide_offsets_is_long_enough() {
    use super::tree::{MAX_OFFSET_VARINT, decode_list_prefix, encode_list};
    // Offsets near the top of the u64 range take the longest varints, so a read sized for fewer
    // bytes per offset would cut one of them.
    let wide: Vec<u64> = (0..40u64)
        .map(|i| (u64::MAX / 2) + i * (1 << 40))
        .chain([u64::MAX - 2, u64::MAX - 1, u64::MAX])
        .collect();
    let bytes = encode_list(&wide);
    for n in [1u64, 2, 5, 41, 42, 43] {
        // The bytes a reader reads for `n` offsets.
        let read = (bytes.len() as u64).min(n * MAX_OFFSET_VARINT) as usize;
        let got = decode_list_prefix(&bytes[..read], wide.len() as u64, n).unwrap();
        assert_eq!(got, wide[..n as usize], "n {n}");
    }
    // The tightest case: the first offset takes 10 bytes and the second delta 9, so the two
    // offsets need 19 of the 20 bytes the bound allows. A bound of 9 bytes per offset fails here.
    let tight = vec![1u64 << 63, u64::MAX - 1, u64::MAX];
    let bytes = encode_list(&tight);
    assert_eq!(bytes.len(), 10 + 9 + 1);
    let read = (bytes.len() as u64).min(2 * MAX_OFFSET_VARINT) as usize;
    assert_eq!(
        decode_list_prefix(&bytes[..read], 3, 2).unwrap(),
        tight[..2]
    );
    // Fewer bytes than one offset needs is an error, not a wrong answer.
    assert!(decode_list_prefix(&bytes[..3], wide.len() as u64, 2).is_err());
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

/// A copy of `sc` whose directory is rebuilt from `entries`: each is the list of column names of
/// an index entry, and which index of `sc` it copies the blob description from.
fn with_directory(sc: &[u8], entries: &[(&[&str], usize)]) -> Vec<u8> {
    use super::index_generated::{
        Directory, DirectoryArgs, Index, IndexArgs, finish_size_prefixed_directory_buffer,
        size_prefixed_root_as_directory,
    };
    let dsize = u32::from_le_bytes(sc[8..12].try_into().unwrap()) as usize;
    let dir = size_prefixed_root_as_directory(&sc[8..12 + dsize]).unwrap();
    let mut fbb = flatbuffers::FlatBufferBuilder::new();
    let mut offsets = Vec::new();
    for (names, from) in entries {
        let src = dir.indexes().get(*from);
        let strings: Vec<_> = names.iter().map(|n| fbb.create_string(n)).collect();
        let columns = fbb.create_vector(&strings);
        offsets.push(Index::create(
            &mut fbb,
            &IndexArgs {
                type_: src.type_(),
                columns: Some(columns),
                normalization: src.normalization(),
                unique: src.unique(),
                offset: src.offset(),
                length: src.length(),
                root_offset: src.root_offset(),
                root_length: src.root_length(),
                height: src.height(),
                upper_length: src.upper_length(),
            },
        ));
    }
    let indexes = fbb.create_vector(&offsets);
    let dir = Directory::create(
        &mut fbb,
        &DirectoryArgs {
            indexes: Some(indexes),
        },
    );
    finish_size_prefixed_directory_buffer(&mut fbb, dir);
    let mut out = MAGIC.to_vec();
    out.extend_from_slice(fbb.finished_data());
    out.extend_from_slice(&sc[12 + dsize..]);
    out
}

#[test]
fn an_index_of_several_columns_or_none_is_skipped() {
    // A reader of version 1 must skip an index with a number of columns it does not support, and
    // use the others. The unsupported entries describe the blob of the real index on `id` and
    // name `id` first, so a reader that looked only at the first column would use them.
    let data = build(&rows(300), true);
    let sc = sidecar(&data, &[IndexSpec::unique_btree("id")]);
    let mut plain = open(&sc, &data);
    plain.set_limit(usize::MAX);
    let want = plain.lookup("id", KeyValue::Int(-97)).unwrap();
    assert_eq!(want.len(), 1);

    // Unsupported entries before the real one.
    let both = with_directory(
        &sc,
        &[
            (&["id", "grp"], 0),
            (&[], 0),
            (&["grp", "id"], 0),
            (&["id"], 0),
        ],
    );
    let mut r = open(&both, &data);
    r.set_limit(usize::MAX);
    assert!(r.has_btree("id"));
    assert!(
        !r.has_btree("grp"),
        "the second column of a composite index is not indexed"
    );
    assert_eq!(r.lookup("id", KeyValue::Int(-97)).unwrap(), want);

    // With only unsupported entries there is no index on the column at all.
    let only = with_directory(&sc, &[(&["id", "grp"], 0), (&[], 0)]);
    let r = open(&only, &data);
    assert!(!r.has_btree("id"));
    assert!(!r.has_btree("grp"));
}

/// A sidecar with one B-tree index on `id` whose keys and posting lists are given, bypassing the
/// writer so that offsets can be as large as a u64: the writer only produces real file offsets.
fn sidecar_from_entries(entries: &[(i32, Vec<u64>)]) -> Vec<u8> {
    use super::index_generated::{
        Directory, DirectoryArgs, Index, IndexArgs, finish_size_prefixed_directory_buffer,
    };
    use super::tree::build_tree;
    let pairs: Vec<(Vec<u8>, Vec<u64>)> = entries
        .iter()
        .map(|(k, o)| (k.to_le_bytes().to_vec(), o.clone()))
        .collect();
    let blob = build_tree(&pairs);
    let mut fbb = flatbuffers::FlatBufferBuilder::new();
    let name = fbb.create_string("id");
    let columns = fbb.create_vector(&[name]);
    let ix = Index::create(
        &mut fbb,
        &IndexArgs {
            type_: super::index_generated::IndexType::BTree,
            columns: Some(columns),
            normalization: super::index_generated::Normalization::Exact,
            unique: false,
            offset: 0,
            length: blob.bytes.len() as u64,
            root_offset: blob.root_offset,
            root_length: blob.root_length,
            height: blob.height,
            upper_length: blob.upper_length,
        },
    );
    let indexes = fbb.create_vector(&[ix]);
    let dir = Directory::create(
        &mut fbb,
        &DirectoryArgs {
            indexes: Some(indexes),
        },
    );
    finish_size_prefixed_directory_buffer(&mut fbb, dir);
    let mut out = MAGIC.to_vec();
    out.extend_from_slice(fbb.finished_data());
    out.extend_from_slice(&blob.bytes);
    out
}

#[test]
fn a_prefix_of_a_list_is_read_with_enough_bytes_for_the_widest_offsets() {
    // The first offset takes 10 bytes and each next difference up to 9, so a limit of 1 asks for
    // two offsets, which need 19 of the 20 bytes the bound allows. A bound of 9 bytes per offset,
    // or a read of one offset too few, cuts the second offset and fails here. The lists are far
    // longer than the 4 KiB that open reads, so they are read with requests of their own.
    let data = build(&rows(10), true);
    let tight: Vec<u64> = vec![1 << 63, u64::MAX - 1, u64::MAX];
    // 400 offsets: the first at 2^63, then differences of 2^49 (8 bytes each), up to 2^63 + 2^58.
    let long: Vec<u64> = (0..400u64).map(|i| (1u64 << 63) + i * (1 << 49)).collect();
    // Differences of 2^56 take 9 bytes: 128 of them fit between 2^63 and 2^64, and 100 are used.
    let wide: Vec<u64> = (0..100u64).map(|i| (1u64 << 63) + i * (1 << 56)).collect();
    let sc = sidecar_from_entries(&[(1, tight.clone()), (2, long.clone()), (3, wide.clone())]);
    let mut r = open(&sc, &data);
    for limit in [1usize, 2, 3, 5, 50, 99, 100, 101, 399, 400, 1000] {
        r.set_limit(limit);
        for (key, list) in [(1, &tight), (2, &long), (3, &wide)] {
            let got = r.lookup("id", KeyValue::Int(key)).unwrap();
            let want: Vec<u64> = list.iter().take(limit + 1).copied().collect();
            assert_eq!(got, want, "key {key} limit {limit}");
        }
    }
    // A range stops at the key that holds enough offsets, so with a limit it takes the first key
    // alone (3 offsets) or, for a larger limit, the first and the second.
    for limit in [1usize, 2] {
        r.set_limit(limit);
        let got = r
            .range(
                "id",
                Bound::Included(KeyValue::Int(1)),
                Bound::Included(KeyValue::Int(1)),
            )
            .unwrap();
        let want: Vec<u64> = tight.iter().take(limit + 1).copied().collect();
        assert_eq!(got, want, "range limit {limit}");
    }
    r.set_limit(1);
    let got = r
        .range(
            "id",
            Bound::Included(KeyValue::Int(2)),
            Bound::Included(KeyValue::Int(3)),
        )
        .unwrap();
    assert_eq!(got, long.iter().take(2).copied().collect::<Vec<_>>());

    // The prefixes that `select` reads from the start of a list, with the same bound.
    for (key, list) in [(1, &tight), (2, &long), (3, &wide)] {
        let handle = r.eq_list("id", KeyValue::Int(key)).unwrap();
        assert_eq!(handle.count, list.len() as u64);
        for n in [1u64, 2, 3, 4, 10, 99, 100, 400, 1000] {
            let got = r.take_lists(&[(&handle, n)]).unwrap().remove(0);
            let want: Vec<u64> = list.iter().take(n as usize).copied().collect();
            assert_eq!(got, want, "key {key} n {n}");
        }
    }
    // A key that is not in the index has an empty list.
    let none = r.eq_list("id", KeyValue::Int(99)).unwrap();
    assert_eq!(none.count, 0);
    assert!(r.take_lists(&[(&none, 5)]).unwrap()[0].is_empty());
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
    r.set_limit(usize::MAX);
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
        r.set_limit(usize::MAX);
        assert!(r.range("grp", Bound::Unbounded, Bound::Unbounded).is_err());
    }
}

#[test]
fn substring_edge_cases_and_candidates() {
    let rs = rows(20_000);
    let data = build(&rs, true);
    let sc = sidecar(&data, &[IndexSpec::trigram("name")]);
    let mut r = open(&sc, &data);
    r.set_limit(usize::MAX);
    // Too short for a trigram index, with or without case folding changing the length.
    assert_eq!(r.substring("name", "ab").unwrap(), None);
    assert_eq!(r.substring("name", "").unwrap(), None);
    // A trigram that is not in the index cannot match.
    assert_eq!(r.substring("name", "zzzq").unwrap(), Some(Vec::new()));
    // A selective pattern has few candidates, and they include the match.
    let all = scan(&data);
    let cand = r.substring("name", "#12345").unwrap().unwrap();
    let exp: Vec<u64> = all
        .iter()
        .filter(|x| x.2.contains("#12345"))
        .map(|x| x.0)
        .collect();
    assert_eq!(exp.len(), 1);
    assert!(exp.iter().all(|o| cand.contains(o)));
    assert!(cand.len() < 200, "{}", cand.len());
    // A pattern in half of all names is answered completely, with all of them as candidates.
    let cand = r.substring("name", " #1").unwrap().unwrap();
    let exp = all.iter().filter(|x| x.2.contains(" #1")).map(|x| x.0);
    assert!(exp.into_iter().all(|o| cand.contains(&o)));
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
    let r = SidecarReader::open(Cursor::new(sc.clone()), &data[..4096.min(data.len())]);
    assert!(r.is_ok());
    let mut r = SidecarReader::open(Cursor::new(sc), &header).unwrap();
    assert_eq!(
        r.lookup("id", KeyValue::Int(-100 + 3 * 7)).unwrap().len(),
        1
    );
    // A truncated header is an error, not a panic.
    assert!(SidecarReader::open(Cursor::new(Vec::new()), &header[..header.len() - 1]).is_err());
    assert!(SidecarReader::open(Cursor::new(Vec::new()), &[]).is_err());
    assert!(SidecarReader::open(Cursor::new(Vec::new()), b"not a flatgeobuf").is_err());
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
