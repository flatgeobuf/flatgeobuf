use super::MAGIC;
use super::codec::{
    KeyKind, case_fold, cmp_keys, composite_component, fail, key_from_raw, scan_properties,
    trigrams,
};
use super::index_generated::{
    Directory, DirectoryArgs, Index, IndexArgs, IndexType, Normalization,
    finish_size_prefixed_directory_buffer,
};
use super::tree::{TreeBlob, build_tree};
use crate::error::{Error, Result};
use crate::header_generated::{ColumnType, size_prefixed_root_as_header};
use crate::{FEATURE_MAX_BUFFER_SIZE, HEADER_MAX_BUFFER_SIZE, check_magic_bytes};
use flatbuffers::FlatBufferBuilder;
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::io::{Read, Seek, SeekFrom, Write};

/// Kind of index to build.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndexKind {
    /// B-tree on a column. With `unique`, building fails if a key occurs twice.
    BTree { unique: bool },
    /// Trigram index on a String column.
    Trigram,
}

/// An index to build: its columns and a kind. A trigram index has one column; a B-tree has one or
/// more, and a B-tree on several columns is a composite index (spec section 8.1).
#[derive(Clone, Debug)]
pub struct IndexSpec {
    pub columns: Vec<String>,
    pub kind: IndexKind,
}

impl IndexSpec {
    pub fn btree(column: &str) -> Self {
        Self {
            columns: vec![column.into()],
            kind: IndexKind::BTree { unique: false },
        }
    }
    pub fn unique_btree(column: &str) -> Self {
        Self {
            columns: vec![column.into()],
            kind: IndexKind::BTree { unique: true },
        }
    }
    pub fn trigram(column: &str) -> Self {
        Self {
            columns: vec![column.into()],
            kind: IndexKind::Trigram,
        }
    }
    /// A B-tree on several columns, in this order. It answers equality conditions on the first
    /// `k` columns for any `k`, and a range on the column after them. One column is the same as
    /// [`btree`](Self::btree).
    pub fn composite_btree(columns: &[&str]) -> Self {
        Self {
            columns: columns.iter().map(|c| (*c).into()).collect(),
            kind: IndexKind::BTree { unique: false },
        }
    }
    /// Like [`composite_btree`](Self::composite_btree), and building fails if a combination of
    /// values occurs twice. A feature that lacks a value for a later column has a shorter key
    /// (see the spec), and counts as a combination of its own.
    pub fn unique_composite_btree(columns: &[&str]) -> Self {
        Self {
            columns: columns.iter().map(|c| (*c).into()).collect(),
            kind: IndexKind::BTree { unique: true },
        }
    }
    fn name(&self) -> String {
        self.columns.join(", ")
    }
}

struct Plan {
    spec: IndexSpec,
    /// Header index of the column; of the first column for a composite index.
    column: usize,
    /// Header indexes and key kinds of all columns, for a composite index.
    parts: Vec<(usize, KeyKind)>,
    kind: Option<KeyKind>,
    // B-tree: (key, feature offset). Trigram: collected in `grams`.
    pairs: Vec<(Vec<u8>, u64)>,
    grams: BTreeMap<Vec<u8>, Vec<u64>>,
}

/// Build a sidecar for the FlatGeobuf file `data` and write it to `out`.
pub fn write_sidecar<R: Read + Seek, W: Write>(
    mut data: R,
    specs: &[IndexSpec],
    mut out: W,
) -> Result<()> {
    let data_size = data.seek(SeekFrom::End(0))?; // end of the features, not stored

    // Header.
    data.seek(SeekFrom::Start(0))?;
    let mut head = [0u8; 12];
    data.read_exact(&mut head)?;
    if !check_magic_bytes(&head[..8]) {
        return Err(Error::MissingMagicBytes);
    }
    let hsize = u32::from_le_bytes([head[8], head[9], head[10], head[11]]) as usize;
    if !(8..=HEADER_MAX_BUFFER_SIZE).contains(&hsize) {
        return Err(Error::IllegalHeaderSize(hsize));
    }
    let mut header_buf = vec![0u8; hsize + 4];
    header_buf[..4].copy_from_slice(&head[8..]);
    data.read_exact(&mut header_buf[4..])?;
    let header = size_prefixed_root_as_header(&header_buf)?;

    let cols = header
        .columns()
        .ok_or_else(|| Error::IndexSidecar("file has no columns".into()))?;
    let types: Vec<ColumnType> = cols.iter().map(|c| c.type_()).collect();
    let mut plans = Vec::new();
    for spec in specs {
        if spec.columns.is_empty() {
            return fail("an index needs at least one column");
        }
        let mut resolved = Vec::new();
        for name in &spec.columns {
            let matching: Vec<usize> = (0..cols.len())
                .filter(|&i| cols.get(i).name() == name)
                .collect();
            let [column] = matching[..] else {
                return fail(format!(
                    "column {name:?} must match exactly one header column"
                ));
            };
            if resolved.contains(&column) {
                return fail(format!("column {name:?} is used twice in an index"));
            }
            resolved.push(column);
        }
        let column = resolved[0];
        let mut parts = Vec::new();
        let kind = match spec.kind {
            IndexKind::BTree { .. } => {
                for (&c, name) in resolved.iter().zip(&spec.columns) {
                    parts.push((
                        c,
                        KeyKind::for_column(types[c]).ok_or_else(|| {
                            Error::IndexSidecar(format!("column {name:?} has an unsupported type"))
                        })?,
                    ));
                }
                if resolved.len() > 1 {
                    Some(KeyKind::Composite)
                } else {
                    Some(parts[0].1)
                }
            }
            IndexKind::Trigram => {
                if resolved.len() != 1 {
                    return fail("a trigram index has exactly one column");
                }
                if types[column] != ColumnType::String {
                    return fail(format!(
                        "trigram index needs a String column: {:?}",
                        spec.columns[0]
                    ));
                }
                None
            }
        };
        plans.push(Plan {
            spec: spec.clone(),
            column,
            parts: if resolved.len() > 1 {
                parts
            } else {
                Vec::new()
            },
            kind,
            pairs: Vec::new(),
            grams: BTreeMap::new(),
        });
    }

    // Features, starting after the optional spatial index.
    let count = header.features_count();
    let node_size = header.index_node_size();
    let index_size = if node_size > 0 && count > 0 {
        crate::packed_r_tree::PackedRTree::index_size(count as usize, node_size) as u64
    } else {
        0
    };
    data.seek(SeekFrom::Start(12 + hsize as u64 + index_size))?;
    let mut pos = 0u64; // relative to the feature section
    let mut fbuf = Vec::new();
    let mut in_composite = vec![false; types.len()];
    for p in plans.iter().filter(|p| !p.parts.is_empty()) {
        for &(c, _) in &p.parts {
            in_composite[c] = true;
        }
    }
    let mut raw_values: Vec<Option<Vec<u8>>> = vec![None; types.len()];
    loop {
        if 12 + hsize as u64 + index_size + pos >= data_size {
            break;
        }
        let mut sb = [0u8; 4];
        data.read_exact(&mut sb)?;
        let fsize = u32::from_le_bytes(sb) as usize;
        if fsize > FEATURE_MAX_BUFFER_SIZE {
            return fail("feature larger than the buffer budget");
        }
        fbuf.clear();
        fbuf.extend_from_slice(&sb);
        fbuf.resize(fsize + 4, 0);
        data.read_exact(&mut fbuf[4..])?;
        let feat = crate::feature_generated::size_prefixed_root_as_feature(&fbuf)?;
        if feat.columns().is_some() {
            return fail("features with their own column schema cannot be indexed");
        }
        if let Some(props) = feat.properties() {
            let mut seen = vec![false; types.len()];
            for v in raw_values.iter_mut() {
                *v = None;
            }
            scan_properties(&types, props.bytes(), |idx, raw| {
                if std::mem::replace(&mut seen[idx], true) {
                    return fail("feature repeats a column");
                }
                if in_composite[idx] {
                    raw_values[idx] = Some(raw.to_vec());
                }
                for p in plans
                    .iter_mut()
                    .filter(|p| p.column == idx && p.parts.is_empty())
                {
                    match p.spec.kind {
                        IndexKind::BTree { .. } => {
                            let k = key_from_raw(p.kind.unwrap_or(KeyKind::Utf8), raw)?;
                            p.pairs.push((k, pos));
                        }
                        IndexKind::Trigram => {
                            let s = std::str::from_utf8(raw).map_err(|_| {
                                Error::IndexSidecar("String value is not UTF-8".into())
                            })?;
                            for g in trigrams(&case_fold(s)) {
                                p.grams.entry(g).or_default().push(pos);
                            }
                        }
                    }
                }
                Ok(())
            })?;
            // Composite keys: the values of the leading columns the feature has.
            for p in plans.iter_mut().filter(|p| !p.parts.is_empty()) {
                let mut key = Vec::new();
                for &(c, kind) in &p.parts {
                    let Some(raw) = &raw_values[c] else { break };
                    composite_component(kind, &key_from_raw(kind, raw)?, &mut key)?;
                }
                if !key.is_empty() {
                    p.pairs.push((key, pos));
                }
            }
        }
        pos += 4 + fsize as u64;
    }

    // Build the trees and the directory.
    let mut blobs: Vec<(TreeBlob, bool)> = Vec::new();
    for p in &mut plans {
        let entries: Vec<(Vec<u8>, Vec<u64>)> = match p.spec.kind {
            IndexKind::BTree { unique } => {
                let kind = p.kind.unwrap_or(KeyKind::Utf8);
                p.pairs
                    .sort_by(|a, b| cmp_keys(kind, &a.0, &b.0).then(a.1.cmp(&b.1)));
                let mut e: Vec<(Vec<u8>, Vec<u64>)> = Vec::new();
                for (k, o) in std::mem::take(&mut p.pairs) {
                    match e.last_mut() {
                        Some(last) if cmp_keys(kind, &last.0, &k) == Ordering::Equal => {
                            last.1.push(o)
                        }
                        _ => e.push((k, vec![o])),
                    }
                }
                if unique && e.iter().any(|x| x.1.len() > 1) {
                    return fail(format!("column {:?} has duplicate keys", p.spec.name()));
                }
                e
            }
            IndexKind::Trigram => std::mem::take(&mut p.grams).into_iter().collect(),
        };
        blobs.push((
            build_tree(&entries),
            matches!(p.spec.kind, IndexKind::BTree { unique: true }),
        ));
    }

    let mut fbb = FlatBufferBuilder::new();
    let mut idx_offsets = Vec::new();
    let mut blob_pos = 0u64;
    for (p, (blob, unique)) in plans.iter().zip(&blobs) {
        let names: Vec<_> = p
            .spec
            .columns
            .iter()
            .map(|c| fbb.create_string(c))
            .collect();
        let columns = fbb.create_vector(&names);
        let (type_, normalization) = match p.spec.kind {
            IndexKind::BTree { .. } => (IndexType::BTree, Normalization::Exact),
            IndexKind::Trigram => (IndexType::Trigram, Normalization::SimpleCaseFold),
        };
        let length = blob.bytes.len() as u64;
        idx_offsets.push(Index::create(
            &mut fbb,
            &IndexArgs {
                type_,
                columns: Some(columns),
                normalization,
                unique: *unique,
                offset: blob_pos,
                length,
                root_offset: blob.root_offset,
                root_length: blob.root_length,
                height: blob.height,
                upper_length: blob.upper_length,
            },
        ));
        blob_pos += length;
    }
    let indexes = fbb.create_vector(&idx_offsets);
    let dir = Directory::create(
        &mut fbb,
        &DirectoryArgs {
            indexes: Some(indexes),
        },
    );
    finish_size_prefixed_directory_buffer(&mut fbb, dir);
    out.write_all(&MAGIC)?;
    out.write_all(fbb.finished_data())?;
    for (b, _) in &blobs {
        out.write_all(&b.bytes)?;
    }
    Ok(())
}
