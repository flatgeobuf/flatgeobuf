use flatgeobuf::packed_r_tree::*;
use flatgeobuf::*;
use geozero::wkt::WktWriter;
use geozero::{
    ColumnValue, CoordDimensions, FeatureProcessor, GeomProcessor, PropertyProcessor, ToWkt,
};
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[test]
fn reader_headers_checked() {
    assert!(
        FgbReader::open(&mut File::open("../../test/data/surface/triangle.fgb").unwrap()).is_ok()
    );
    assert!(FgbReader::open(&mut File::open("../../test/data/topp_states.fgb").unwrap()).is_ok());
    assert!(FgbReader::open(&mut File::open("../../test/data/UScounties.fgb").unwrap()).is_ok());
    assert!(FgbReader::open(&mut File::open("../../test/data/countries.fgb").unwrap()).is_ok());
}

#[test]
fn read_file_low_level() -> Result<()> {
    let f = File::open("../../test/data/countries.fgb")?;
    let mut reader = BufReader::new(f);

    let mut magic_buf: [u8; 8] = [0; 8];
    reader.read_exact(&mut magic_buf)?;
    assert_eq!(magic_buf, [b'f', b'g', b'b', VERSION, b'f', b'g', b'b', 0]);

    let mut size_buf: [u8; 4] = [0; 4];
    reader.read_exact(&mut size_buf)?;
    let header_size = u32::from_le_bytes(size_buf) as usize;
    assert_eq!(header_size, 604);
    let mut header_buf = Vec::with_capacity(header_size + 4);
    header_buf.extend_from_slice(&size_buf);
    header_buf.resize(header_buf.capacity(), 0);
    reader.read_exact(&mut header_buf[4..])?;

    let header = size_prefixed_root_as_header(&header_buf).unwrap();
    assert_eq!(header.name(), Some("countries"));
    assert!(header.envelope().is_some());
    let safe_vec: Vec<f64> = header.envelope().unwrap().into_iter().collect();
    assert_eq!(safe_vec, &[-180.0, -85.609038, 180.0, 83.64513]);
    assert_eq!(header.geometry_type(), GeometryType::MultiPolygon);
    assert!(!header.has_t());
    assert!(!header.has_m());
    assert!(!header.has_t());
    assert!(!header.has_tm());
    assert!(header.columns().is_some());
    let columns = header.columns().unwrap();
    assert_eq!(columns.len(), 2);
    let column0 = columns.get(0);
    assert_eq!(column0.name(), "id");
    assert_eq!(column0.type_(), ColumnType::String);
    assert_eq!(header.features_count(), 179);
    assert_eq!(header.index_node_size(), 16);
    assert!(header.crs().is_some());
    let crs = header.crs().unwrap();
    assert_eq!(crs.code(), 4326);

    // Skip index
    let index_size =
        PackedRTree::index_size(header.features_count() as usize, header.index_node_size());
    reader.seek(SeekFrom::Current(index_size as i64))?;

    // Read first feature
    reader.read_exact(&mut size_buf)?;
    let feature_size = u32::from_le_bytes(size_buf) as usize;
    assert_eq!(feature_size, 10804);
    let mut feature_buf = Vec::with_capacity(feature_size + 4);
    feature_buf.extend_from_slice(&size_buf);
    feature_buf.resize(feature_buf.capacity(), 0);
    reader.read_exact(&mut feature_buf[4..])?;

    let feature = size_prefixed_root_as_feature(&feature_buf).unwrap();
    assert!(feature.geometry().is_some());
    let geometry = feature.geometry().unwrap();
    assert_eq!(geometry.type_(), GeometryType::MultiPolygon);

    let parts = geometry.parts().unwrap();
    let mut num_vertices = 0;
    for i in 0..parts.len() {
        let part = parts.get(i);
        for _j in (0..part.xy().unwrap().len()).step_by(2) {
            num_vertices += 1;
        }
    }
    assert_eq!(num_vertices, 658);

    assert!(feature.properties().is_some());
    assert!(feature.columns().is_none());
    Ok(())
}

#[test]
fn read_all() -> Result<()> {
    let mut filein = BufReader::new(File::open("../../test/data/countries.fgb")?);
    let mut fgb = FgbReader::open(&mut filein)?.select_all()?;
    let mut cnt = 0;
    while let Some(feature) = fgb.next()? {
        let _props = feature.properties()?;
        let _geometry = feature.geometry().unwrap();
        cnt += 1
    }
    assert_eq!(cnt, 179);

    Ok(())
}

#[test]
fn read_unchecked() -> Result<()> {
    let mut filein = BufReader::new(File::open("../../test/data/countries.fgb")?);
    let mut fgb = unsafe { FgbReader::open_unchecked(&mut filein)?.select_all()? };
    fgb.process_features(&mut geozero::ProcessorSink)?;
    Ok(())
}

#[test]
fn read_bbox() -> Result<()> {
    let mut filein = BufReader::new(File::open("../../test/data/countries.fgb")?);
    let mut fgb = FgbReader::open(&mut filein)?.select_bbox(8.8, 47.2, 9.5, 55.3)?;
    assert_eq!(fgb.features_count(), Some(6));
    let mut cnt = 0;
    while let Some(feature) = fgb.next()? {
        let _props = feature.properties()?;
        let _geometry = feature.geometry().unwrap();
        cnt += 1
    }
    assert_eq!(cnt, 6);

    let mut filein = BufReader::new(File::open("../../test/data/countries.fgb")?);
    let mut fgb = FgbReader::open(&mut filein)?.select_bbox(8.8, 47.2, 9.5, 55.3)?;
    let feature = fgb.next()?.unwrap();
    assert_eq!(feature.property("name").ok(), Some("Denmark".to_string()));

    Ok(())
}

#[test]
fn read_bbox_including_first_feature() -> Result<()> {
    let mut filein = BufReader::new(File::open("../../test/data/countries.fgb")?);
    let mut fgb = FgbReader::open(&mut filein)?
        .select_bbox(-80.0, -70.0, -70.0, -50.0)
        .unwrap();
    assert_eq!(fgb.features_count(), Some(3));
    let mut cnt = 0;
    while let Some(feature) = fgb.next()? {
        let _props = feature.properties()?;
        let _geometry = feature.geometry().unwrap();
        cnt += 1
    }
    assert_eq!(cnt, 3);
    Ok(())
}

#[test]
fn read_empty_dataset() -> Result<()> {
    let mut filein = BufReader::new(File::open("../../test/data/empty.fgb")?);
    let mut fgb = FgbReader::open(&mut filein)?.select_all()?;
    assert_eq!(fgb.features_count(), Some(0));
    fgb.process_features(&mut geozero::ProcessorSink)?;

    let mut filein = BufReader::new(File::open("../../test/data/empty.fgb")?);
    let fgb = FgbReader::open(&mut filein)?.select_bbox(8.8, 47.2, 9.5, 55.3);
    assert_eq!(fgb.err().unwrap().to_string(), "Index missing");

    let mut filein = BufReader::new(File::open("../../test/data/empty.fgb")?);
    let mut fgb = FgbReader::open(&mut filein)?.select_all_seq()?;
    assert_eq!(fgb.features_count(), Some(0));
    fgb.process_features(&mut geozero::ProcessorSink)?;

    let mut filein = BufReader::new(File::open("../../test/data/empty.fgb")?);
    let fgb = FgbReader::open(&mut filein)?.select_bbox_seq(8.8, 47.2, 9.5, 55.3);
    assert_eq!(fgb.err().unwrap().to_string(), "Index missing");

    Ok(())
}

#[test]
fn read_unknown_feature_count() -> Result<()> {
    let mut filein = BufReader::new(File::open("../../test/data/unknown_feature_count.fgb")?);
    let mut fgb = FgbReader::open(&mut filein)?.select_all()?;
    assert_eq!(fgb.header().features_count(), 0);
    assert_eq!(fgb.features_count(), None);
    let mut cnt = 0;
    while let Some(feature) = fgb.next()? {
        let _props = feature.properties()?;
        let _geometry = feature.geometry().unwrap();
        cnt += 1
    }
    assert_eq!(cnt, 1);

    let mut filein = BufReader::new(File::open("../../test/data/unknown_feature_count.fgb")?);
    let fgb = FgbReader::open(&mut filein)?.select_bbox(8.8, 47.2, 9.5, 55.3);
    assert_eq!(fgb.err().unwrap().to_string(), "Index missing");
    Ok(())
}

#[test]
fn read_all_seq() -> Result<()> {
    let mut filein = BufReader::new(File::open("../../test/data/countries.fgb")?);
    let mut fgb = FgbReader::open(&mut filein)?.select_all_seq()?;
    assert_eq!(fgb.features_count(), Some(179));
    let mut cnt = 0;
    while let Some(feature) = fgb.next()? {
        let _props = feature.properties()?;
        let _geometry = feature.geometry().unwrap();
        cnt += 1
    }
    assert_eq!(cnt, 179);

    Ok(())
}

#[test]
fn read_bbox_seq() -> Result<()> {
    let mut filein = BufReader::new(File::open("../../test/data/countries.fgb")?);
    let mut fgb = FgbReader::open(&mut filein)?.select_bbox_seq(8.8, 47.2, 9.5, 55.3)?;
    assert_eq!(fgb.features_count(), Some(6));

    let feature = fgb.next()?.unwrap();
    assert_eq!(feature.property("name").ok(), Some("Denmark".to_string()));

    Ok(())
}

#[test]
fn read_unknown_feature_count_seq() -> Result<()> {
    let mut filein = BufReader::new(File::open("../../test/data/unknown_feature_count.fgb")?);
    let mut fgb = FgbReader::open(&mut filein)?.select_all_seq()?;
    assert_eq!(fgb.header().features_count(), 0);
    assert_eq!(fgb.features_count(), None);
    let mut cnt = 0;
    while let Some(feature) = fgb.next()? {
        let _props = feature.properties()?;
        let _geometry = feature.geometry().unwrap();
        cnt += 1
    }
    assert_eq!(cnt, 1);

    let mut filein = BufReader::new(File::open("../../test/data/unknown_feature_count.fgb")?);
    let fgb = FgbReader::open(&mut filein)?.select_bbox_seq(8.8, 47.2, 9.5, 55.3);
    assert_eq!(fgb.err().unwrap().to_string(), "Index missing");
    Ok(())
}

struct VertexCounter(u64);

impl GeomProcessor for VertexCounter {
    fn xy(&mut self, _x: f64, _y: f64, _idx: usize) -> geozero::error::Result<()> {
        self.0 += 1;
        Ok(())
    }
}

#[test]
fn filter() -> Result<()> {
    let mut filein = BufReader::new(File::open("../../test/data/countries.fgb")?);
    let mut fgb = FgbReader::open(&mut filein)?.select_all()?;
    let mut cnt = 0;
    while let Some(feature) = fgb
        .by_ref()
        .filter(|feat| feat.property("id").ok() == Some("DNK".to_string()))
        .next()?
    {
        let _geometry = feature.geometry().unwrap();
        cnt += 1
    }
    assert_eq!(cnt, 1);
    Ok(())
}

#[test]
fn file_reader() -> Result<()> {
    let mut filein = BufReader::new(File::open("../../test/data/countries.fgb")?);
    let fgb = FgbReader::open(&mut filein)?;
    assert_eq!(fgb.header().geometry_type(), GeometryType::MultiPolygon);
    assert_eq!(fgb.header().features_count(), 179);

    let mut fgb = fgb.select_all()?;
    assert_eq!(fgb.features_count(), Some(179));

    if let Some(feature) = fgb.find(|feat| feat.property_n(0).ok() == Some("DNK".to_string()))? {
        // OGRFeature(countries):46
        //   id (String) = DNK
        //   name (String) = Denmark
        //   MULTIPOLYGON (((12.690006 55.609991,12.089991 54.800015,11.043543 55.364864,10.903914 55.779955,12.370904 56.111407,12.690006 55.609991)),((10.912182 56.458621,1
        // 0.667804 56.081383,10.369993 56.190007,9.649985 55.469999,9.921906 54.983104,9.282049 54.830865,8.526229 54.962744,8.120311 55.517723,8.089977 56.540012,8.256582 5
        // 6.809969,8.543438 57.110003,9.424469 57.172066,9.775559 57.447941,10.580006 57.730017,10.546106 57.215733,10.25 56.890016,10.369993 56.609982,10.912182 56.458621))
        // )

        let mut vertex_counter = VertexCounter(0);
        feature.process_geom(&mut vertex_counter)?;
        assert_eq!(vertex_counter.0, 24);

        let props = feature.properties()?;
        assert_eq!(&props["id"], "DNK");
        assert_eq!(&props["name"], "Denmark");
    } else {
        panic!("find failed");
    }

    Ok(())
}

#[test]
#[ignore]
fn read_etrs89() -> Result<()> {
    let mut filein = BufReader::new(File::open("../../test/data/Radweg_ETRS89.fgb")?);
    let mut fgb = FgbReader::open(&mut filein)?.select_all()?;
    assert_eq!(fgb.features_count(), Some(2));

    let feature = fgb.next()?.unwrap();
    assert_eq!(feature.property("FTY").ok(), Some("Radweg".to_string()));

    assert_eq!(fgb.header().crs().unwrap().code(), 25832);
    assert_eq!(
        fgb.header().crs().unwrap().wkt(),
        Some(
            r#"PROJCRS["ETRS89 / UTM zone 32N",BASEGEOGCRS["ETRS89",DATUM["European Terrestrial Reference System 1989",ELLIPSOID["GRS 1980",6378137,298.257222101,LENGTHUNIT["metre",1]]],PRIMEM["Greenwich",0,ANGLEUNIT["degree",0.0174532925199433]],ID["EPSG",4258]],CONVERSION["UTM zone 32N",METHOD["Transverse Mercator",ID["EPSG",9807]],PARAMETER["Latitude of natural origin",0,ANGLEUNIT["degree",0.0174532925199433],ID["EPSG",8801]],PARAMETER["Longitude of natural origin",9,ANGLEUNIT["degree",0.0174532925199433],ID["EPSG",8802]],PARAMETER["Scale factor at natural origin",0.9996,SCALEUNIT["unity",1],ID["EPSG",8805]],PARAMETER["False easting",500000,LENGTHUNIT["metre",1],ID["EPSG",8806]],PARAMETER["False northing",0,LENGTHUNIT["metre",1],ID["EPSG",8807]]],CS[Cartesian,2],AXIS["(E)",east,ORDER[1],LENGTHUNIT["metre",1]],AXIS["(N)",north,ORDER[2],LENGTHUNIT["metre",1]],USAGE[SCOPE["unknown"],AREA["Europe - 6°E to 12°E and ETRS89 by country"],BBOX[38.76,6,83.92,12]],ID["EPSG",25832]]"#
        )
    );

    Ok(())
}

#[test]
fn reader_type() -> Result<()> {
    let mut filein = BufReader::new(File::open("../../test/data/countries.fgb")?);
    let fgb = FgbReader::open(&mut filein)?;
    assert_eq!(fgb.header().features_count(), 179);

    let filein = BufReader::new(File::open("../../test/data/countries.fgb")?);
    let fgb = FgbReader::open(filein)?.select_all()?;
    assert_eq!(fgb.features_count(), Some(179));

    Ok(())
}

#[test]
fn magic_byte() -> Result<()> {
    let mut filein = BufReader::new(File::open("../../test/data/states.geojson")?);
    assert_eq!(
        FgbReader::open(&mut filein).err().unwrap().to_string(),
        "Missing magic bytes. Is this an fgb file?"
    );

    Ok(())
}

#[test]
#[ignore]
fn point_layer() -> Result<()> {
    let mut filein = BufReader::new(File::open(
        "../../test/data/ne_10m_admin_0_country_points.fgb",
    )?);
    let fgb = FgbReader::open(&mut filein)?;
    assert_eq!(fgb.header().geometry_type(), GeometryType::Point);
    assert_eq!(fgb.header().features_count(), 250);

    let mut fgb = fgb.select_all()?;
    let feature = fgb.next()?.unwrap();
    assert!(feature.geometry().is_some());
    let geometry = feature.geometry().unwrap();
    assert_eq!(geometry.type_(), GeometryType::Unknown);
    let xy = geometry.xy().unwrap();
    assert_eq!(
        (xy.get(0), xy.get(1)),
        (2223639.4731508396, -15878634.348995442)
    );
    let _props = feature.properties()?;

    Ok(())
}

#[test]
/// Test single ring polygons encoded with `ends` == null
fn single_ring() -> Result<()> {
    let mut filein = BufReader::new(File::open("../../test/data/poly00.fgb")?);
    let mut fgb = FgbReader::open(&mut filein)?.select_all()?;

    let Some(feature) = fgb.find(|feat| feat.property_n(1).ok() == Some("170".to_string()))? else {
        panic!("find failed");
    };
    assert_eq!(
        feature.to_wkt().unwrap(),
        "POLYGON((479750.6875 4764702,479658.59375 4764670,479640.09375 4764721,479735.90625 4764752,479750.6875 4764702))"
    );

    let mut filein = BufReader::new(File::open("../../test/data/countries.fgb")?);
    let mut fgb = FgbReader::open(&mut filein)?.select_all()?;

    let Some(feature) = fgb.find(|feat| feat.property_n(0).ok() == Some("VUT".to_string()))? else {
        panic!("find failed");
    };
    assert_eq!(
        feature.to_wkt().unwrap(),
        "MULTIPOLYGON(((167.844877 -16.466333,167.515181 -16.59785,167.180008 -16.159995,167.216801 -15.891846,167.844877 -16.466333)),((167.107712 -14.93392,167.270028 -15.740021,167.001207 -15.614602,166.793158 -15.668811,166.649859 -15.392704,166.629137 -14.626497,167.107712 -14.93392)))"
    );
    Ok(())
}

#[test]
#[ignore]
fn linestring_layer() -> Result<()> {
    let mut filein = BufReader::new(File::open("../../test/data/lines.fgb")?);
    let fgb = FgbReader::open(&mut filein)?;
    assert_eq!(fgb.header().geometry_type(), GeometryType::LineString);
    assert_eq!(fgb.header().features_count(), 8375);

    let mut fgb = fgb.select_all()?;
    let feature = fgb.next()?.unwrap();
    assert!(feature.geometry().is_some());
    let geometry = feature.geometry().unwrap();
    assert_eq!(geometry.type_(), GeometryType::Unknown);
    let xy = geometry.xy().unwrap();
    let mut line = Vec::with_capacity(xy.len() / 2);
    for i in (0..xy.len()).step_by(2) {
        line.push((xy.get(i), xy.get(i + 1)));
    }
    assert_eq!(line.len(), 7);
    assert_eq!(line[0], (1875038.4476102313, -3269648.6879248763));

    assert_eq!(
        feature.to_wkt().unwrap(),
        "LINESTRING(1875038.4476102313 -3269648.6879248763,1874359.6415041967 -3270196.8129848638,1874141.0428635243 -3270953.7840121365,1874440.1778162003 -3271619.4315206874,1876396.0598222911 -3274138.747656357,1876442.0805243007 -3275052.60551469,1874739.312657555 -3275457.333765534)"
    );

    let _props = feature.properties()?;

    Ok(())
}

#[test]
#[ignore]
fn geomcollection_layer() -> Result<()> {
    let mut filein = BufReader::new(File::open(
        "../../test/data/gdal_sample_v1.2_nonlinear/geomcollection2d.fgb",
    )?);
    let fgb = FgbReader::open(&mut filein)?;
    assert_eq!(
        fgb.header().geometry_type(),
        GeometryType::GeometryCollection
    );
    assert_eq!(fgb.header().features_count(), 1);

    let mut fgb = fgb.select_all()?;
    let feature = fgb.next()?.unwrap();
    assert!(feature.geometry().is_some());
    let wkt = feature.to_wkt()?;
    assert_eq!(
        &wkt,
        "GEOMETRYCOLLECTION(POINT(0 1),LINESTRING(2 3,4 5),POLYGON((0 0,0 10,10 10,10 0,0 0),(1 1,1 9,9 9,9 1,1 1)),MULTIPOINT(0 1,2 3),MULTILINESTRING((0 1,2 3),(4 5,6 7)),MULTIPOLYGON(((0 0,0 10,10 10,10 0,0 0),(1 1,1 9,9 9,9 1,1 1)),((-9 0,-9 10,-1 10,-1 0,-9 0))))"
    );

    let _props = feature.properties()?;

    Ok(())
}

fn read_layer_geometry(fname: &str, dims: CoordDimensions) -> Result<String> {
    let mut filein = BufReader::new(File::open(format!("../../test/data/{fname}"))?);
    let mut fgb = FgbReader::open(&mut filein)?.select_all()?;
    let feature = fgb.next()?.unwrap();
    assert!(feature.geometry().is_some());

    let mut wkt_data: Vec<u8> = Vec::new();
    let mut processor = WktWriter::with_dims(&mut wkt_data, dims);
    feature.process_geom(&mut processor)?;
    Ok(std::str::from_utf8(&wkt_data).unwrap().to_string())
}

#[test]
#[ignore]
fn curve_layers() -> Result<()> {
    let dims = CoordDimensions::xy();

    assert_eq!(
        &read_layer_geometry("gdal_sample_v1.2_nonlinear/circularstring.fgb", dims)?,
        "CIRCULARSTRING(0 0,1 1,2 0)"
    );

    assert_eq!(
        &read_layer_geometry("gdal_sample_v1.2_nonlinear/compoundcurve.fgb", dims)?,
        "COMPOUNDCURVE(CIRCULARSTRING(0 0,1 1,2 0),(2 0,3 0))"
    );

    assert_eq!(
        &read_layer_geometry("gdal_sample_v1.2_nonlinear/multicurve.fgb", dims)?,
        "MULTICURVE(CIRCULARSTRING(0 0,1 1,2 0))"
    );

    assert_eq!(
        &read_layer_geometry("gdal_sample_v1.2_nonlinear/curvepolygon.fgb", dims)?,
        "CURVEPOLYGON(COMPOUNDCURVE(CIRCULARSTRING(0 0,1 1,2 0),(2 0,3 0,3 -1,0 -1,0 0)))"
    );

    assert_eq!(
        &read_layer_geometry("gdal_sample_v1.2_nonlinear/multisurface.fgb", dims)?,
        "MULTISURFACE(CURVEPOLYGON(COMPOUNDCURVE(CIRCULARSTRING(0 0,1 1,2 0),(2 0,3 0,3 -1,0 -1,0 0))))"
    );

    Ok(())
}

#[test]
#[ignore]
fn surface_layers() -> Result<()> {
    let dims = CoordDimensions::xyz();

    assert_eq!(
        &read_layer_geometry("surface/polyhedralsurface.fgb", dims)?,
        "POLYHEDRALSURFACE(((0 0 0,0 0 1,0 1 1,0 1 0,0 0 0)),((0 0 0,0 1 0,1 1 0,1 0 0,0 0 0)),((0 0 0,1 0 0,1 0 1,0 0 1,0 0 0)),((1 1 0,1 1 1,1 0 1,1 0 0,1 1 0)),((0 1 0,0 1 1,1 1 1,1 1 0,0 1 0)),((0 0 1,1 0 1,1 1 1,0 1 1,0 0 1)))"
    );
    assert_eq!(
        &read_layer_geometry("surface/tin.fgb", dims)?,
        "TIN(((0 0 0,0 0 1,0 1 0,0 0 0)),((0 0 0,0 1 0,1 1 0,0 0 0)))"
    );
    assert_eq!(
        &read_layer_geometry("surface/triangle.fgb", dims)?,
        "TRIANGLE((0 0,0 9,9 0,0 0))"
    );

    Ok(())
}

#[test]
#[ignore]
fn multilinestring_layer() -> Result<()> {
    let mut filein = BufReader::new(File::open("../../test/data/ne_10m_geographic_lines.fgb")?);
    let fgb = FgbReader::open(&mut filein)?;
    assert_eq!(fgb.header().geometry_type(), GeometryType::MultiLineString);
    assert_eq!(fgb.header().features_count(), 6);
    let _geometry_type = fgb.header().geometry_type();

    let mut fgb = fgb.select_all()?;
    let feature = fgb.next()?.unwrap();
    assert!(feature.geometry().is_some());
    let geometry = feature.geometry().unwrap();
    assert_eq!(geometry.type_(), GeometryType::Unknown);
    let mut num_vertices = 0;
    for _i in (0..geometry.xy().unwrap().len()).step_by(2) {
        num_vertices += 1;
    }
    assert_eq!(num_vertices, 361);
    let wkt = feature.to_wkt()?;
    assert_eq!(
        &wkt[0..80],
        "MULTILINESTRING((-20037505.025679983 2692596.21474788,-19924286.672913034 269259"
    );

    Ok(())
}

struct MaxFinder(f64);

impl GeomProcessor for MaxFinder {
    fn dimensions(&self) -> CoordDimensions {
        CoordDimensions::xyz()
    }
    fn coordinate(
        &mut self,
        _x: f64,
        _y: f64,
        z: Option<f64>,
        _m: Option<f64>,
        _t: Option<f64>,
        _tm: Option<u64>,
        _idx: usize,
    ) -> geozero::error::Result<()> {
        if let Some(z) = z
            && z > self.0
        {
            self.0 = z
        }
        Ok(())
    }
}

#[test]
#[ignore]
fn multi_dim() -> Result<()> {
    let mut filein = BufReader::new(File::open(
        "../../test/data/geoz_lod1_gebaeude_max_3d_extract.fgb",
    )?);
    let fgb = FgbReader::open(&mut filein)?;
    let geometry_type = fgb.header().geometry_type();
    assert_eq!(geometry_type, GeometryType::MultiPolygon);
    assert!(fgb.header().has_z());
    assert!(!fgb.header().has_m());
    assert!(!fgb.header().has_t());
    assert!(!fgb.header().has_tm());
    assert_eq!(fgb.header().features_count(), 87);

    let mut fgb = fgb.select_all()?;
    let feature = fgb.next()?.unwrap();
    assert!(feature.geometry().is_some());
    let geometry = feature.geometry().unwrap();
    assert_eq!(geometry.type_(), geometry_type);
    // MULTIPOLYGON Z (((2683312.339 1247968.33 401.7,2683311.496 1247964.044 401.7,2683307.761 1247964.745 401.7,2683309.16 1247973.337 401.7,2683313.003 1247972.616 401.7,2683312.339 1247968.33 401.7),(2683312.339 1247968.33
    // 401.7,2683313.003 1247972.616 401.7,2683313.003 1247972.616 410.5,2683312.339 1247968.33 410.5,2683312.339 1247968.33 401.7),(2683307.761 1247964.745 401.7,2683311.496 1247964.044 401.7,2683311.496 1247964.044 410.5,268330
    // 7.761 1247964.745 410.5,2683307.761 1247964.745 401.7),(2683311.496 1247964.044 401.7,2683312.339 1247968.33 401.7,2683312.339 1247968.33 410.5,2683311.496 1247964.044 410.5,2683311.496 1247964.044 401.7)),((2683309.16 124
    // 7973.337 401.7,2683307.761 1247964.745 401.7,2683307.761 1247964.745 410.5,2683309.16 1247973.337 410.5,2683309.16 1247973.337 401.7)),((2683312.339 1247968.33 410.5,2683311.496 1247964.044 410.5,2683307.761 1247964.745 41
    // 0.5,2683309.16 1247973.337 410.5,2683313.003 1247972.616 410.5,2683312.339 1247968.33 410.5),(2683313.003 1247972.616 401.7,2683309.16 1247973.337 401.7,2683309.16 1247973.337 410.5,2683313.003 1247972.616 410.5,2683313.00
    // 3 1247972.616 401.7)))

    let mut max_finder = MaxFinder(0.0);
    geometry.process(&mut max_finder, geometry_type)?;
    assert_eq!(max_finder.0, 410.5);

    let _props = feature.properties()?;

    Ok(())
}

struct PropChecker<'a> {
    expected: Vec<ColumnValue<'a>>,
}

impl PropertyProcessor for PropChecker<'_> {
    fn property(&mut self, i: usize, _name: &str, v: &ColumnValue) -> geozero::error::Result<bool> {
        assert_eq!(v, &self.expected[i]);
        Ok(false)
    }
}

#[test]
fn property_types() -> Result<()> {
    let mut filein = BufReader::new(File::open("../../test/data/alldatatypes.fgb")?);
    let mut fgb = FgbReader::open(&mut filein)?.select_all()?;
    let feature = fgb.next()?.unwrap();
    let mut prop_checker = PropChecker {
        expected: vec![
            ColumnValue::Byte(-1),
            ColumnValue::UByte(255),
            ColumnValue::Bool(true),
            ColumnValue::Short(-1),
            ColumnValue::UShort(65535),
            ColumnValue::Int(-1),
            ColumnValue::UInt(4294967295),
            ColumnValue::Long(-1),
            ColumnValue::ULong(18446744073709551615),
            ColumnValue::Float(0.0),
            ColumnValue::Double(0.0),
            ColumnValue::String("X"),
            ColumnValue::Json("X"),
            ColumnValue::DateTime("2020-02-29T12:34:56Z"),
            ColumnValue::Binary(&[88]),
        ],
    };
    assert!(feature.process_properties(&mut prop_checker).is_ok());

    Ok(())
}

#[test]
fn json_to_fgb_geometry_only() -> Result<()> {
    let mut filein = BufReader::new(File::open("../../test/data/no_properties.fgb")?);

    let mut fgb = FgbReader::open(&mut filein)?.select_all()?;
    assert_eq!(fgb.features_count(), Some(1));
    let feature = fgb.next()?.unwrap();
    assert!(feature.geometry().is_some());
    assert!(feature.properties().is_ok());

    Ok(())
}

struct SizeCounter {
    expected_xy: u64,
    actual_xy: u64,
}

impl SizeCounter {
    pub fn new() -> Self {
        Self {
            expected_xy: 0,
            actual_xy: 0,
        }
    }
}

impl GeomProcessor for SizeCounter {
    fn linestring_begin(
        &mut self,
        _tagged: bool,
        size: usize,
        _idx: usize,
    ) -> geozero::error::Result<()> {
        self.expected_xy = size as u64;
        self.actual_xy = 0;
        Ok(())
    }

    fn xy(&mut self, _x: f64, _y: f64, _idx: usize) -> geozero::error::Result<()> {
        self.actual_xy += 1;
        Ok(())
    }

    fn linestring_end(&mut self, _tagged: bool, _idx: usize) -> geozero::error::Result<()> {
        assert_eq!(
            self.expected_xy, self.actual_xy,
            "Expected xy() to be called {} times, but was called {} times",
            self.expected_xy, self.actual_xy
        );
        Ok(())
    }
}

impl PropertyProcessor for SizeCounter {}
impl FeatureProcessor for SizeCounter {}

#[test]
fn test_geozero_size_arg() -> Result<()> {
    let mut filein = BufReader::new(File::open("../../test/data/countries.fgb")?);
    let fgb = FgbReader::open(&mut filein)?;

    let mut size_counter = SizeCounter::new();
    fgb.select_all()
        .unwrap()
        .process_features(&mut size_counter)
        .unwrap();

    Ok(())
}

// Regression for the untrusted-features_count prealloc DoS: a tiny malformed file
// (valid magic + valid header flatbuffer claiming a huge feature count with
// index_node_size > 0) must make every select_* entry point return Err instead of
// panicking in the R-tree level-bound assert or reserving gigabytes at
// Vec::with_capacity. See packed_r_tree::tests for the lower-level from_buf/
// stream_search cases; this exercises the public FgbReader surface.
fn header_with_features_count(count: u64) -> Vec<u8> {
    use flatgeobuf::{HeaderArgs, VERSION};
    let magic: [u8; 8] = [b'f', b'g', b'b', VERSION, b'f', b'g', b'b', 0];
    let mut fbb = flatbuffers::FlatBufferBuilder::new();
    let header = flatgeobuf::Header::create(
        &mut fbb,
        &HeaderArgs {
            features_count: count,
            index_node_size: 16,
            ..Default::default()
        },
    );
    fbb.finish_size_prefixed(header, None);
    let finished = fbb.finished_data();
    let mut buf = Vec::with_capacity(magic.len() + finished.len());
    buf.extend_from_slice(&magic);
    buf.extend_from_slice(finished);
    buf
}

#[test]
fn select_all_rejects_implausible_features_count() {
    let bytes = header_with_features_count(u64::MAX);
    let mut reader = std::io::Cursor::new(&bytes);
    let fgb = FgbReader::open(&mut reader).expect("header parses");
    let r = fgb.select_all_seq();
    assert!(r.is_err(), "select_all_seq must Err, got {:?}", r.err());
}

#[test]
fn select_bbox_rejects_implausible_features_count() {
    let bytes = header_with_features_count(u64::MAX);
    let mut reader = std::io::Cursor::new(&bytes);
    let fgb = FgbReader::open(&mut reader).expect("header parses");
    let r = fgb.select_bbox_seq(0.0, 0.0, 1.0, 1.0);
    assert!(r.is_err(), "select_bbox_seq must Err, got {:?}", r.err());
}

#[test]
fn select_bbox_seekable_rejects_implausible_features_count() {
    let bytes = header_with_features_count(u64::MAX);
    let mut reader = std::io::Cursor::new(&bytes);
    let fgb = FgbReader::open(&mut reader).expect("header parses");
    let r = fgb.select_bbox(0.0, 0.0, 1.0, 1.0);
    assert!(r.is_err(), "select_bbox must Err, got {:?}", r.err());
}

// Regression for a file-controlled index node offset. A branch node of the spatial index
// stores the index of its first child, and the searches used it as a node index unchecked.
// Depending on the value, `select_bbox` and `select_bbox_seq` then panicked (an arithmetic
// overflow in a debug build, "capacity overflow" or an index out of bounds in a release
// build) or selected no features. Any value but the right one must be reported as an error.
fn countries_with_index_root_offset(offset: u64) -> Vec<u8> {
    let mut bytes = std::fs::read("../../test/data/countries.fgb").expect("test data");
    let header_size = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
    // The root is the first node of the index, and the offset is the last field of a node.
    let root_offset = 12 + header_size + 32;
    let stored = u64::from_le_bytes(bytes[root_offset..root_offset + 8].try_into().unwrap());
    assert_eq!(stored, 1, "the root's children start at node 1");
    bytes[root_offset..root_offset + 8].copy_from_slice(&offset.to_le_bytes());
    bytes
}

#[test]
fn select_bbox_rejects_wrong_index_node_offset() {
    for offset in [0, 2, 192, u64::MAX / 2, u64::MAX] {
        let bytes = countries_with_index_root_offset(offset);
        let mut reader = std::io::Cursor::new(&bytes);
        let fgb = FgbReader::open(&mut reader).expect("header parses");
        let r = fgb.select_bbox(8.8, 47.2, 9.5, 55.3);
        assert!(
            r.is_err(),
            "select_bbox must Err for offset {offset}, got {:?}",
            r.err()
        );
    }
}

#[test]
fn select_bbox_seq_rejects_wrong_index_node_offset() {
    for offset in [0, 2, 192, u64::MAX / 2, u64::MAX] {
        let bytes = countries_with_index_root_offset(offset);
        let mut reader = std::io::Cursor::new(&bytes);
        let fgb = FgbReader::open(&mut reader).expect("header parses");
        let r = fgb.select_bbox_seq(8.8, 47.2, 9.5, 55.3);
        assert!(
            r.is_err(),
            "select_bbox_seq must Err for offset {offset}, got {:?}",
            r.err()
        );
    }
}

// Regression for file-controlled geometry `ends`. The FlatBuffers verifier bounds each
// vector on its own, but nothing ties `ends` to the length of `xy`, and the GeomProcessor
// path indexed both without checking. A part end past the coordinate count, or an end
// below the previous one, must be reported as an error instead of indexing past `xy`.
fn read_crafted_geometry(
    geometry_type: GeometryType,
    xy: &[f64],
    ends: &[u32],
) -> geozero::error::Result<()> {
    let mut fbb = flatbuffers::FlatBufferBuilder::new();
    let xy = fbb.create_vector(xy);
    let ends = fbb.create_vector(ends);
    let g = Geometry::create(
        &mut fbb,
        &GeometryArgs {
            xy: Some(xy),
            ends: Some(ends),
            ..Default::default()
        },
    );
    fbb.finish(g, None);
    let geometry = flatbuffers::root::<Geometry>(fbb.finished_data()).expect("geometry parses");
    let mut out = Vec::new();
    let mut writer = geozero::wkt::WktWriter::new(&mut out);
    read_geometry(&mut writer, &geometry, geometry_type)
}

#[test]
fn read_geometry_rejects_ring_end_past_coordinate_count() {
    let r = read_crafted_geometry(GeometryType::Polygon, &[0.0, 0.0, 1.0, 1.0], &[1, 3]);
    assert!(
        r.is_err(),
        "a ring end of 3 exceeds the 2 available coordinate pairs"
    );
}

#[test]
fn read_geometry_rejects_non_monotonic_ring_ends() {
    let r = read_crafted_geometry(GeometryType::Polygon, &[0.0, 0.0, 1.0, 1.0], &[2, 1]);
    assert!(
        r.is_err(),
        "ring ends [2, 1] run backwards and must not underflow"
    );
}

#[test]
fn read_geometry_rejects_line_end_past_coordinate_count() {
    let r = read_crafted_geometry(
        GeometryType::MultiLineString,
        &[0.0, 0.0, 1.0, 1.0],
        &[1, 3],
    );
    assert!(
        r.is_err(),
        "a line end of 3 exceeds the 2 available coordinate pairs"
    );
}

#[test]
fn read_geometry_rejects_odd_xy_length() {
    let r = read_crafted_geometry(GeometryType::LineString, &[0.0, 0.0, 1.0], &[]);
    assert!(r.is_err(), "the trailing x ordinate has no y companion");
}

#[test]
fn read_geometry_rejects_short_dimension_array() {
    struct ZProcessor;
    impl GeomProcessor for ZProcessor {
        fn dimensions(&self) -> CoordDimensions {
            CoordDimensions::xyz()
        }
    }
    // One z value for two coordinate pairs.
    let mut fbb = flatbuffers::FlatBufferBuilder::new();
    let xy = fbb.create_vector(&[0.0, 0.0, 1.0, 1.0]);
    let ends = fbb.create_vector(&[2u32]);
    let z = fbb.create_vector(&[0.0]);
    let g = Geometry::create(
        &mut fbb,
        &GeometryArgs {
            xy: Some(xy),
            ends: Some(ends),
            z: Some(z),
            ..Default::default()
        },
    );
    fbb.finish(g, None);
    let geometry = flatbuffers::root::<Geometry>(fbb.finished_data()).expect("geometry parses");
    let r = read_geometry(&mut ZProcessor, &geometry, GeometryType::Polygon);
    assert!(
        r.is_err(),
        "the z array is shorter than the coordinate count"
    );
}

// Regression for file-controlled property values. Column indexes, fixed-width values and the
// length prefixes of String, Json, DateTime and Binary values are not covered by the
// FlatBuffers verifier, and process_properties sliced the property bytes without checking. A
// value that runs past the end of a feature's properties must be reported as an error.
fn read_patched_properties(patch: impl Fn(&mut Vec<u8>)) -> Result<()> {
    let mut fgb = FgbWriter::create("patched", GeometryType::Point)?;
    fgb.add_column("name", ColumnType::String, |_, _| {});
    fgb.add_column("count", ColumnType::Int, |_, _| {});
    fgb.add_column("ratio", ColumnType::Double, |_, _| {});
    let point = geozero::geojson::GeoJson(r#"{"type": "Point", "coordinates": [1, 2]}"#);
    fgb.add_feature_geom(point, |feat| {
        feat.property(0, "name", &ColumnValue::String("abc"))
            .unwrap();
        feat.property(1, "count", &ColumnValue::Int(7)).unwrap();
    })?;
    let mut bytes = Vec::new();
    fgb.write(&mut bytes)?;
    patch(&mut bytes);
    let mut cursor = std::io::Cursor::new(bytes);
    let mut iter = FgbReader::open(&mut cursor)?.select_all()?;
    let feature = iter.next()?.expect("one feature");
    feature.properties()?;
    Ok(())
}

/// The position of `pattern` in `bytes`.
fn find(bytes: &[u8], pattern: &[u8]) -> usize {
    bytes
        .windows(pattern.len())
        .position(|w| w == pattern)
        .expect("pattern in the written file")
}

#[test]
fn process_properties_reads_unpatched_values() {
    assert!(read_patched_properties(|_| {}).is_ok());
}

#[test]
fn process_properties_rejects_string_length_past_properties() {
    let r = read_patched_properties(|bytes| {
        let at = find(bytes, b"\x03\x00\x00\x00abc");
        bytes[at..at + 4].copy_from_slice(&0x4000_0000u32.to_le_bytes());
    });
    assert!(
        r.is_err(),
        "the string claims 1 GiB in a few bytes of properties"
    );
}

#[test]
fn process_properties_rejects_value_cut_short() {
    let r = read_patched_properties(|bytes| {
        // Point the Int value's column index at the Double column: 8 bytes to read, 4 left.
        let at = find(bytes, b"abc\x01\x00\x07\x00\x00\x00");
        bytes[at + 3] = 2;
    });
    assert!(r.is_err(), "a Double needs 8 bytes and only 4 remain");
}
