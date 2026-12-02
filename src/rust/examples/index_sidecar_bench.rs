//! Measures sidecar size and requests for the experimental index sidecar.
//!
//! cargo run --release --features index-sidecar --example index_sidecar_bench -- [features]

use flatgeobuf::index_sidecar::*;
use flatgeobuf::{ColumnType, FeatureProperties, FgbWriter, GeometryType};
use geozero::{ColumnValue, PropertyProcessor};
use std::io::Cursor;
use std::time::Instant;

type Res<T> = Result<T, Box<dyn std::error::Error>>;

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

    let mut r = SidecarReader::open(Cursor::new(sc.clone()), &mut Cursor::new(&data))?;
    println!("open: {:?}", r.stats());
    let mut f = FeatureFetcher::new(Cursor::new(&data))?;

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
        let cand = r.substring("name", pat)?;
        let el = t.elapsed();
        let st = r.stats();
        match cand {
            None => println!("substring {pat:?}: pattern too short, scan needed"),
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
    Ok(())
}
