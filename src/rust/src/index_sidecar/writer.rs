use super::MAGIC;
use super::codec::{KeyKind, case_fold, cmp_keys, fail, key_from_raw, trigrams};
use super::index_generated::{
    Directory, DirectoryArgs, Index, IndexArgs, IndexType, Normalization,
    finish_size_prefixed_directory_buffer,
};
use super::tree::{TreeBlob, build_tree};
use crate::error::{Error, Result};
use crate::header_generated::{ColumnType, size_prefixed_root_as_header};
use crate::{FEATURE_MAX_BUFFER_SIZE, HEADER_MAX_BUFFER_SIZE, check_magic_bytes};
use flatbuffers::FlatBufferBuilder;
use sha2::{Digest, Sha256};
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

/// An index to build: one column and a kind.
#[derive(Clone, Debug)]
pub struct IndexSpec {
    pub column: String,
    pub kind: IndexKind,
}

impl IndexSpec {
    pub fn btree(column: &str) -> Self {
        Self {
            column: column.into(),
            kind: IndexKind::BTree { unique: false },
        }
    }
    pub fn unique_btree(column: &str) -> Self {
        Self {
            column: column.into(),
            kind: IndexKind::BTree { unique: true },
        }
    }
    pub fn trigram(column: &str) -> Self {
        Self {
            column: column.into(),
            kind: IndexKind::Trigram,
        }
    }
}

/// Fixed width size of a property value, or `None` for length prefixed values.
fn fixed_size(t: ColumnType) -> Option<usize> {
    Some(match t {
        ColumnType::Byte | ColumnType::UByte | ColumnType::Bool => 1,
        ColumnType::Short | ColumnType::UShort => 2,
        ColumnType::Int | ColumnType::UInt | ColumnType::Float => 4,
        ColumnType::Long | ColumnType::ULong | ColumnType::Double => 8,
        _ => return None,
    })
}

/// Call `f(column_index, raw_value_bytes)` for each property of a feature.
fn scan_properties(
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

struct Plan {
    spec: IndexSpec,
    column: usize,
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
    // Pass 1: hash the whole file.
    data.seek(SeekFrom::Start(0))?;
    let mut full = Sha256::new();
    let mut data_size = 0u64;
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = data.read(&mut buf)?;
        if n == 0 {
            break;
        }
        full.update(&buf[..n]);
        data_size += n as u64;
    }
    let data_sha = full.finalize();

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
    let mut hasher = Sha256::new();
    hasher.update(&head[..8]);
    hasher.update(&header_buf);
    let header_sha = hasher.finalize();

    let cols = header
        .columns()
        .ok_or_else(|| Error::IndexSidecar("file has no columns".into()))?;
    let types: Vec<ColumnType> = cols.iter().map(|c| c.type_()).collect();
    let mut plans = Vec::new();
    for spec in specs {
        let matching: Vec<usize> = (0..cols.len())
            .filter(|&i| cols.get(i).name() == spec.column)
            .collect();
        let [column] = matching[..] else {
            return fail(format!(
                "column {:?} must match exactly one header column",
                spec.column
            ));
        };
        let kind = match spec.kind {
            IndexKind::BTree { .. } => {
                Some(KeyKind::for_column(types[column]).ok_or_else(|| {
                    Error::IndexSidecar(format!("column {:?} has an unsupported type", spec.column))
                })?)
            }
            IndexKind::Trigram => {
                if types[column] != ColumnType::String {
                    return fail(format!(
                        "trigram index needs a String column: {:?}",
                        spec.column
                    ));
                }
                None
            }
        };
        plans.push(Plan {
            spec: spec.clone(),
            column,
            kind,
            pairs: Vec::new(),
            grams: BTreeMap::new(),
        });
    }

    // Pass 2: features, starting after the optional spatial index.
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
            scan_properties(&types, props.bytes(), |idx, raw| {
                if std::mem::replace(&mut seen[idx], true) {
                    return fail("feature repeats a column");
                }
                for p in plans.iter_mut().filter(|p| p.column == idx) {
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
                    return fail(format!("column {:?} has duplicate keys", p.spec.column));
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
        let col = fbb.create_string(&p.spec.column);
        let columns = fbb.create_vector(&[col]);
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
    let hs = fbb.create_vector(header_sha.as_slice());
    let ds = fbb.create_vector(data_sha.as_slice());
    let dir = Directory::create(
        &mut fbb,
        &DirectoryArgs {
            data_size,
            header_sha256: Some(hs),
            data_sha256: Some(ds),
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
