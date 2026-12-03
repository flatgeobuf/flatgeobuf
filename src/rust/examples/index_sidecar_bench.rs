//! Measures sidecar size and requests for the experimental index sidecar.
//!
//! cargo run --release --features index-sidecar --example index_sidecar_bench -- [features]

use flatgeobuf::index_sidecar::*;
use flatgeobuf::{ColumnType, FeatureProperties, FgbWriter, GeometryType};
use geozero::{ColumnValue, PropertyProcessor};
use std::io::{BufRead, BufReader, Cursor, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

type Res<T> = Result<T, Box<dyn std::error::Error>>;

/// Minimal HTTP/1.1 server answering `Range: bytes=a-b` requests for one in-memory file.
fn serve(body: Vec<u8>) -> (String, Arc<AtomicU64>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let hits = Arc::new(AtomicU64::new(0));
    let h = hits.clone();
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut c) = conn else { continue };
            let mut rd = BufReader::new(c.try_clone().unwrap());
            let mut range = None;
            let mut line = String::new();
            while rd.read_line(&mut line).is_ok() && line.trim() != "" {
                if let Some(r) = line.to_ascii_lowercase().strip_prefix("range: bytes=") {
                    let (a, b) = r.trim().split_once('-').unwrap();
                    range = Some((a.parse::<usize>().unwrap(), b.parse::<usize>().unwrap()));
                }
                line.clear();
            }
            h.fetch_add(1, Ordering::SeqCst);
            let Some((a, b)) = range else { continue };
            let b = b.min(body.len() - 1);
            let part = &body[a..=b];
            let _ = write!(
                c,
                "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                part.len()
            );
            let _ = c.write_all(part);
        }
    });
    (addr, hits)
}

/// Sidecar source reading over HTTP range requests. With `parallel`, the ranges of a batch
/// are requested concurrently on separate connections.
struct HttpRange {
    addr: String,
    parallel: bool,
}

fn http_get(addr: &str, offset: u64, len: u64) -> flatgeobuf::Result<Vec<u8>> {
    let mut c = TcpStream::connect(addr)?;
    write!(
        c,
        "GET /x.fgx HTTP/1.1\r\nHost: x\r\nRange: bytes={}-{}\r\nConnection: close\r\n\r\n",
        offset,
        offset + len - 1
    )?;
    let mut rd = BufReader::new(c);
    let mut line = String::new();
    rd.read_line(&mut line)?;
    assert!(line.contains("206"), "{line}");
    let mut n = 0usize;
    loop {
        line.clear();
        rd.read_line(&mut line)?;
        if line.trim().is_empty() {
            break;
        }
        if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            n = v.trim().parse().unwrap();
        }
    }
    let mut out = vec![0u8; n];
    rd.read_exact(&mut out)?;
    Ok(out)
}

impl RangeRead for HttpRange {
    fn read_range(&mut self, offset: u64, len: u64) -> flatgeobuf::Result<Vec<u8>> {
        http_get(&self.addr, offset, len)
    }

    fn read_ranges(&mut self, ranges: &[(u64, u64)]) -> flatgeobuf::Result<Vec<Vec<u8>>> {
        if !self.parallel {
            return ranges
                .iter()
                .map(|&(o, l)| http_get(&self.addr, o, l))
                .collect();
        }
        std::thread::scope(|sc| {
            let hs: Vec<_> = ranges
                .iter()
                .map(|&(o, l)| {
                    let a = &self.addr;
                    sc.spawn(move || http_get(a, o, l))
                })
                .collect();
            hs.into_iter().map(|h| h.join().unwrap()).collect()
        })
    }
}

fn main() -> Res<()> {
    let n: usize = std::env::args()
        .nth(1)
        .map_or(1_000_000, |a| a.parse().unwrap());
    let syl = [
        "ka", "to", "mi", "ren", "sol", "dar", "vin", "ox", "lu", "ber", "han", "ste",
    ];
    let streets = ["Street", "Road", "Avenue", "Lane", "Drive"];
    let name = |i: usize| {
        let h = i.wrapping_mul(2_654_435_761) >> 3;
        format!(
            "{}{}{} {} {}",
            syl[h % 12],
            syl[(h / 12) % 12],
            syl[(h / 144) % 12],
            streets[(h / 1728) % 5],
            i % 400
        )
    };
    let mut w = FgbWriter::create("bench", GeometryType::Point)?;
    w.add_column("id", ColumnType::Long, |_, _| {});
    w.add_column("name", ColumnType::String, |_, _| {});
    let mut s = 1u64;
    for i in 0..n {
        s = s
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let x = ((s >> 33) % 360_000) as f64 / 1000.0 - 180.0;
        s = s
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let y = ((s >> 33) % 180_000) as f64 / 1000.0 - 90.0;
        let g: geo_types::Geometry<f64> = geo_types::Point::new(x, y).into();
        let nm = name(i);
        w.add_feature_geom(g, |f| {
            f.property(0, "id", &ColumnValue::Long(i as i64 * 7))
                .unwrap();
            f.property(1, "name", &ColumnValue::String(&nm)).unwrap();
        })?;
    }
    let mut data = Vec::new();
    w.write(&mut data)?;
    println!("features: {n}, data file: {} bytes", data.len());

    let t = Instant::now();
    let mut sc = Vec::new();
    write_sidecar(
        Cursor::new(&data),
        &[IndexSpec::unique_btree("id"), IndexSpec::trigram("name")],
        &mut sc,
    )?;
    println!(
        "sidecar: {} bytes ({:.1}% of data), built in {:?}",
        sc.len(),
        sc.len() as f64 * 100.0 / data.len() as f64,
        t.elapsed()
    );

    // A client needs the data file header and size to open a sidecar. A remote client reads
    // the header with `read_header` (one request) and takes the size from the response.
    let header = read_header(&mut Cursor::new(&data))?;
    let data_size = data.len() as u64;
    let mut r = SidecarReader::open(Cursor::new(sc.clone()), &header, data_size)?;
    println!("open: {:?}", r.stats());
    let mut f = RangeFeatureFetcher::open(Cursor::new(&data), FetchConfig::default())?;

    r.reset_stats();
    let t = Instant::now();
    let hit = r.lookup("id", KeyValue::Int((n as i64 / 2) * 7))?;
    println!(
        "id lookup: {} hit, {:?}, {:?}",
        hit.len(),
        r.stats(),
        t.elapsed()
    );
    assert_eq!(f.get(hit[0])?.property::<i64>("id")?, (n as i64 / 2) * 7);

    for (lo, hi) in [(100, 120), (1000, 1000 + n as i64 / 100)] {
        r.reset_stats();
        let t = Instant::now();
        let got = r.range(
            "id",
            Bound::Included(KeyValue::Int(lo * 7)),
            Bound::Excluded(KeyValue::Int(hi * 7)),
        )?;
        println!(
            "id range of {} keys: {} hits, {:?}, {:?}",
            hi - lo,
            got.len(),
            r.stats(),
            t.elapsed()
        );
    }

    for pat in [
        "kamiren",
        "ox street 17",
        "Berhan",
        "vin",
        "street 3",
        "zzz",
    ] {
        r.reset_stats();
        let t = Instant::now();
        let plan = r.plan_substring("name", pat)?;
        println!("  plan for {pat:?}: {plan:?}");
        r.reset_stats();
        let mut cand = r.substring("name", pat)?;
        let decided = if cand.is_some() { "index" } else { "scan" };
        println!("  default (remote) costs choose: {decided}");
        if cand.is_none() {
            r.set_cost_model(CostModel::FREE);
            cand = r.substring("name", pat)?;
            r.set_cost_model(CostModel::default());
        }
        let el = t.elapsed();
        let st = r.stats();
        match cand {
            None => println!("substring {pat:?}: planner chose a scan (or pattern too short)"),
            Some(c) => {
                let lp = pat.to_lowercase();
                let hits = c
                    .iter()
                    .filter(|&&o| {
                        f.get(o)
                            .unwrap()
                            .property::<String>("name")
                            .unwrap()
                            .to_lowercase()
                            .contains(&lp)
                    })
                    .count();
                println!(
                    "substring {pat:?}: {} candidates, {hits} hits, sidecar {st:?}, {el:?}, then {} feature reads",
                    c.len(),
                    c.len()
                );
            }
        }
    }

    // The same queries with the sidecar behind real HTTP range requests.
    println!("\nover HTTP, sidecar only (each hit also costs one data file range request):");
    let (addr, hits) = serve(sc.clone());
    let mut h = SidecarReader::open(
        HttpRange {
            addr: addr.clone(),
            parallel: true,
        },
        &header,
        data_size,
    )?;
    println!("open: {} HTTP requests", hits.load(Ordering::SeqCst));
    type Query<'a> = &'a mut dyn FnMut(&mut SidecarReader<HttpRange>) -> flatgeobuf::Result<usize>;
    let count = |h: &mut SidecarReader<HttpRange>, what: &str, f: Query| -> Res<()> {
        let b = hits.load(Ordering::SeqCst);
        h.reset_stats();
        let t = Instant::now();
        let n = f(h)?;
        let st = h.stats();
        println!(
            "{what}: {n} results, {} HTTP requests in {} sequential rounds, {} bytes, {:?}",
            hits.load(Ordering::SeqCst) - b,
            st.rounds,
            st.bytes,
            t.elapsed()
        );
        Ok(())
    };
    let key = (n as i64 / 3) * 7;
    count(
        &mut h,
        "id lookup (first, loads internal pages)",
        &mut |h| Ok(h.lookup("id", KeyValue::Int(key))?.len()),
    )?;
    count(
        &mut h,
        "id lookup (repeat, internal pages cached)",
        &mut |h| Ok(h.lookup("id", KeyValue::Int(key + 7))?.len()),
    )?;
    for pat in ["kamiren", "ox street 17"] {
        count(&mut h, &format!("substring {pat:?}"), &mut |h| {
            Ok(h.substring("name", pat)?.map_or(0, |c| c.len()))
        })?;
    }
    // Same queries without concurrent requests: every request is its own round trip.
    let mut seq = SidecarReader::open(
        HttpRange {
            addr,
            parallel: false,
        },
        &header,
        data_size,
    )?;
    seq.reset_stats();
    seq.substring("name", "ox street 17")?;
    println!(
        "substring \"ox street 17\" without concurrent requests: {} sequential round trips",
        seq.stats().requests
    );

    // Candidate features over HTTP: one request per feature, or grouped and batched.
    println!(
        "\nend to end over HTTP, sidecar plus data file (requests / sequential rounds / bytes):"
    );
    let (daddr, dhits) = serve(data.clone());
    let (saddr, shits) = serve(sc.clone());
    for pat in ["kamiren", "ox street 17", "Berhan", "street 3"] {
        let mut sr = SidecarReader::open(
            HttpRange {
                addr: saddr.clone(),
                parallel: true,
            },
            &header,
            data_size,
        )?;
        sr.set_cost_model(CostModel::FREE);
        let Some(cand) = sr.substring("name", pat)? else {
            continue;
        };
        let sidecar_requests = sr.stats().requests;
        let lp = pat.to_lowercase();
        let matches = |f: &flatgeobuf::FgbFeature| {
            f.property::<String>("name")
                .map(|n| n.to_lowercase().contains(&lp))
                .unwrap_or(false)
        };

        // One request per candidate, as before.
        let before = dhits.load(Ordering::SeqCst);
        let mut one = RangeFeatureFetcher::open(
            HttpRange {
                addr: daddr.clone(),
                parallel: false,
            },
            FetchConfig {
                merge_gap: 0,
                tail: 4096,
                max_span: 1 << 20,
                parallel: 1,
            },
        )?;
        let mut hits_one = 0;
        for &o in &cand {
            one.get_many(&[o], |_, f| {
                hits_one += usize::from(matches(f));
                Ok(())
            })?;
        }
        let one_requests = dhits.load(Ordering::SeqCst) - before;

        // Grouped and batched, with the settings that the cost models imply.
        for (name, cost) in [("remote", CostModel::REMOTE), ("local", CostModel::LOCAL)] {
            sr.set_cost_model(cost);
            let cfg = sr.fetch_config();
            let before = dhits.load(Ordering::SeqCst);
            let mut f = RangeFeatureFetcher::open(
                HttpRange {
                    addr: daddr.clone(),
                    parallel: true,
                },
                cfg,
            )?;
            f.reset_stats();
            let mut hits_b = 0;
            let t = Instant::now();
            f.get_many(&cand, |_, ft| {
                hits_b += usize::from(matches(ft));
                Ok(())
            })?;
            let st = f.stats();
            assert_eq!(hits_b, hits_one);
            // Groups the fetcher formed: how many, versus the model's expectation.
            let cfgf = sr.fetch_config();
            let mut offs = cand.clone();
            offs.sort_unstable();
            let mut groups = 0usize;
            let mut end = 0u64;
            for (i, &o) in offs.iter().enumerate() {
                if i == 0 || o > end + cfgf.merge_gap {
                    groups += 1;
                }
                end = o + cfgf.tail;
            }
            println!(
                "  {pat:?} {name}: {groups} groups of {} candidates, merge gap {}, tail {}",
                offs.len(),
                cfgf.merge_gap,
                cfgf.tail
            );
            let actual = st.rounds as f64 * cost.request_bytes + st.bytes as f64;
            let est = sr.estimate_fetch_cost(cand.len() as f64);
            println!(
                "{pat:?} {} cand: {name} fetch: {} requests / {} rounds / {} bytes; cost estimate {:.0} vs actual {:.0} ({:+.0}%) in {:?}",
                cand.len(),
                dhits.load(Ordering::SeqCst) - before,
                st.rounds,
                st.bytes,
                est,
                actual,
                (est / actual - 1.0) * 100.0,
                t.elapsed()
            );
        }
        println!(
            "{pat:?}: one request per candidate: {one_requests} requests / {one_requests} rounds (sidecar: {sidecar_requests} requests)"
        );
    }
    let _ = shits;
    Ok(())
}
