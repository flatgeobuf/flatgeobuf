use super::MAGIC;
use super::codec::{KeyKind, KeyValue, case_fold, cmp_keys, fail, key_from_query, trigrams};
use super::index_generated::{IndexType, Normalization, size_prefixed_root_as_directory};
use super::tree::{LeafEntry, Loc, RangeRead, decode_list, last_le, parse_internal, parse_leaf};
use crate::error::{Error, Result};
use crate::header_generated::{ColumnType, size_prefixed_root_as_header};
use crate::properties_reader::FgbFeature;
use crate::{FEATURE_MAX_BUFFER_SIZE, HEADER_MAX_BUFFER_SIZE, check_magic_bytes};
use sha2::{Digest, Sha256};
use std::cmp::Ordering;
use std::io::{Read, Seek, SeekFrom};

pub use std::ops::Bound;

const MAX_DIRECTORY: u64 = 16 * 1024 * 1024;
/// Posting lists closer together than this are fetched with one request.
const COALESCE_GAP: u64 = 4096;
/// A substring query stops fetching posting lists once this few candidates remain, because
/// reading the candidate features is cheaper than reading more lists.
const SKIP_BELOW: usize = 32;

/// Requests and bytes read from the sidecar.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub requests: u64,
    pub bytes: u64,
}

#[derive(Clone)]
struct Idx {
    type_: IndexType,
    column: String,
    kind: KeyKind,
    offset: u64,
    length: u64,
    root_offset: u64,
    root_length: u64,
    height: u8,
}

pub struct SidecarReader<R: RangeRead> {
    src: R,
    blob_start: u64,
    data_sha256: Vec<u8>,
    indexes: Vec<Idx>,
    stats: Stats,
}

fn head_and_header<D: Read + Seek>(data: &mut D) -> Result<(Vec<u8>, u64)> {
    let size = data.seek(SeekFrom::End(0))?;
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
    let mut all = head.to_vec();
    all.resize(12 + hsize, 0);
    data.read_exact(&mut all[12..])?;
    Ok((all, size))
}

impl<R: RangeRead> SidecarReader<R> {
    /// Open a sidecar for the data file `data`. Fails if the sidecar does not belong to the
    /// data file (size or header hash differ). Indexes of unknown kinds are skipped.
    pub fn open<D: Read + Seek>(mut src: R, data: &mut D) -> Result<Self> {
        let (head, data_size) = head_and_header(data)?;
        let header = size_prefixed_root_as_header(&head[8..])?;
        let types: Vec<(String, ColumnType)> = header
            .columns()
            .map(|c| {
                c.iter()
                    .map(|c| (c.name().to_string(), c.type_()))
                    .collect()
            })
            .unwrap_or_default();

        let mut stats = Stats::default();
        let mut read = |src: &mut R, o: u64, l: u64| -> Result<Vec<u8>> {
            stats.requests += 1;
            stats.bytes += l;
            src.read_range(o, l)
        };
        let first = read(&mut src, 0, 12)?;
        if first[..8] != MAGIC {
            return fail("missing or unsupported sidecar magic bytes");
        }
        let dsize = u64::from(u32::from_le_bytes([
            first[8], first[9], first[10], first[11],
        ]));
        if !(8..=MAX_DIRECTORY).contains(&dsize) {
            return fail("illegal directory size");
        }
        let dir_buf = read(&mut src, 8, 4 + dsize)?;
        let dir = size_prefixed_root_as_directory(&dir_buf)?;

        let hash = Sha256::digest(&head);
        if dir.data_size() != data_size || dir.header_sha256().bytes() != hash.as_slice() {
            return fail("sidecar does not match the data file");
        }
        if dir.data_sha256().len() != 32 {
            return fail("invalid data_sha256");
        }

        let mut indexes = Vec::new();
        for i in dir.indexes().iter() {
            let (cols, t, n) = (i.columns(), i.type_(), i.normalization());
            if cols.len() != 1 {
                continue;
            }
            let column = cols.get(0).to_string();
            let Some(ct) = types.iter().find(|(n, _)| *n == column).map(|x| x.1) else {
                continue;
            };
            let kind = match (t, n) {
                (IndexType::BTree, Normalization::Exact) => match KeyKind::for_column(ct) {
                    Some(k) => k,
                    None => continue,
                },
                (IndexType::Trigram, Normalization::SimpleCaseFold) if ct == ColumnType::String => {
                    KeyKind::Utf8
                }
                _ => continue,
            };
            if i.root_offset()
                .checked_add(i.root_length())
                .is_none_or(|e| e > i.length())
                || (i.height() == 0) != (i.length() == 0)
            {
                return fail("index root outside the index blob");
            }
            indexes.push(Idx {
                type_: t,
                column,
                kind,
                offset: i.offset(),
                length: i.length(),
                root_offset: i.root_offset(),
                root_length: i.root_length(),
                height: i.height(),
            });
        }
        let data_sha256 = dir.data_sha256().bytes().to_vec();
        Ok(Self {
            src,
            blob_start: 12 + dsize,
            data_sha256,
            indexes,
            stats,
        })
    }

    /// Verify the SHA-256 of the whole data file. Reads the entire file.
    pub fn verify_data_hash<D: Read + Seek>(&self, data: &mut D) -> Result<()> {
        data.seek(SeekFrom::Start(0))?;
        let mut h = Sha256::new();
        let mut buf = vec![0u8; 1 << 16];
        loop {
            let n = data.read(&mut buf)?;
            if n == 0 {
                break;
            }
            h.update(&buf[..n]);
        }
        if h.finalize().as_slice() != self.data_sha256.as_slice() {
            return fail("data file hash differs from the sidecar");
        }
        Ok(())
    }

    pub fn stats(&self) -> Stats {
        self.stats
    }

    pub fn reset_stats(&mut self) {
        self.stats = Stats::default();
    }

    pub fn has_btree(&self, column: &str) -> bool {
        self.find(column, IndexType::BTree).is_some()
    }

    pub fn has_trigram(&self, column: &str) -> bool {
        self.find(column, IndexType::Trigram).is_some()
    }

    fn find(&self, column: &str, t: IndexType) -> Option<Idx> {
        self.indexes
            .iter()
            .find(|i| i.column == column && i.type_ == t)
            .cloned()
    }

    fn read(&mut self, offset: u64, len: u64) -> Result<Vec<u8>> {
        self.stats.requests += 1;
        self.stats.bytes += len;
        self.src.read_range(self.blob_start + offset, len)
    }

    fn point_entry(&mut self, idx: &Idx, key: &[u8]) -> Result<Option<LeafEntry>> {
        if idx.height == 0 {
            return Ok(None);
        }
        let mut page = self.read(idx.offset + idx.root_offset, idx.root_length)?;
        for level in 1..=idx.height {
            if level == idx.height {
                let entries = parse_leaf(&page, idx.kind, idx.length)?;
                let pos = entries.binary_search_by(|e| cmp_keys(idx.kind, &e.key, key));
                return Ok(pos.ok().and_then(|i| entries.into_iter().nth(i)));
            }
            let children = parse_internal(&page, idx.kind, idx.length)?;
            let Some(i) = last_le(&children, idx.kind, key) else {
                return Ok(None);
            };
            page = self.read(idx.offset + children[i].offset, children[i].length)?;
        }
        Ok(None)
    }

    fn entry_offsets(&mut self, idx: &Idx, e: &LeafEntry) -> Result<Vec<u64>> {
        match e.loc {
            Loc::Inline(o) => Ok(vec![o]),
            Loc::List { offset, length } => {
                let b = self.read(idx.offset + offset, length)?;
                decode_list(&b, e.count)
            }
        }
    }

    /// Feature offsets of all features whose column equals `value`, ascending.
    pub fn lookup(&mut self, column: &str, value: KeyValue) -> Result<Vec<u64>> {
        let Some(idx) = self.find(column, IndexType::BTree) else {
            return fail(format!("no B-tree index on {column:?}"));
        };
        let key = key_from_query(idx.kind, value)?;
        match self.point_entry(&idx, &key)? {
            Some(e) => self.entry_offsets(&idx, &e),
            None => Ok(Vec::new()),
        }
    }

    /// Feature offsets of all features whose column lies within the bounds, ascending.
    pub fn range(
        &mut self,
        column: &str,
        lower: Bound<KeyValue>,
        upper: Bound<KeyValue>,
    ) -> Result<Vec<u64>> {
        let Some(idx) = self.find(column, IndexType::BTree) else {
            return fail(format!("no B-tree index on {column:?}"));
        };
        let conv = |b: Bound<KeyValue>| -> Result<Bound<Vec<u8>>> {
            Ok(match b {
                Bound::Included(v) => Bound::Included(key_from_query(idx.kind, v)?),
                Bound::Excluded(v) => Bound::Excluded(key_from_query(idx.kind, v)?),
                Bound::Unbounded => Bound::Unbounded,
            })
        };
        let (lo, hi) = (conv(lower)?, conv(upper)?);
        let mut entries = Vec::new();
        if idx.height > 0 {
            self.visit(
                &idx,
                idx.root_offset,
                idx.root_length,
                1,
                &lo,
                &hi,
                &mut entries,
            )?;
        }
        let mut out = Vec::new();
        let mut lists = Vec::new();
        for e in &entries {
            match e.loc {
                Loc::Inline(o) => out.push(o),
                Loc::List { offset, length } => lists.push((offset, length, e.count)),
            }
        }
        self.fetch_lists(&idx, &mut lists, &mut out)?;
        out.sort_unstable();
        out.dedup();
        Ok(out)
    }

    #[allow(clippy::too_many_arguments)]
    fn visit(
        &mut self,
        idx: &Idx,
        off: u64,
        len: u64,
        level: u8,
        lo: &Bound<Vec<u8>>,
        hi: &Bound<Vec<u8>>,
        out: &mut Vec<LeafEntry>,
    ) -> Result<()> {
        let page = self.read(idx.offset + off, len)?;
        if level == idx.height {
            return push_leaf(idx, &page, lo, hi, out);
        }
        let ch = parse_internal(&page, idx.kind, idx.length)?;
        let first = match lo {
            Bound::Unbounded => 0,
            Bound::Included(k) | Bound::Excluded(k) => last_le(&ch, idx.kind, k).unwrap_or(0),
        };
        let last = match hi {
            Bound::Unbounded => ch.len() - 1,
            Bound::Included(k) | Bound::Excluded(k) => match last_le(&ch, idx.kind, k) {
                Some(i) => i,
                None => return Ok(()),
            },
        };
        if first > last {
            return Ok(());
        }
        let sel = &ch[first..=last];
        let contiguous = sel
            .windows(2)
            .all(|w| w[0].offset + w[0].length == w[1].offset);
        if level + 1 == idx.height && contiguous {
            // Consecutive leaf pages: one request.
            let total: u64 = sel.iter().map(|c| c.length).sum();
            let span = self.read(idx.offset + sel[0].offset, total)?;
            let mut at = 0usize;
            for c in sel {
                let end = at + c.length as usize;
                push_leaf(idx, &span[at..end], lo, hi, out)?;
                at = end;
            }
        } else {
            for c in sel {
                self.visit(idx, c.offset, c.length, level + 1, lo, hi, out)?;
            }
        }
        Ok(())
    }

    /// Read posting lists `(offset, length, count)` with nearby lists merged into one request.
    fn fetch_lists(
        &mut self,
        idx: &Idx,
        lists: &mut [(u64, u64, u64)],
        out: &mut Vec<u64>,
    ) -> Result<()> {
        lists.sort_unstable();
        let mut i = 0;
        while i < lists.len() {
            let start = lists[i].0;
            let mut end = lists[i].0 + lists[i].1;
            let mut j = i + 1;
            while j < lists.len() && lists[j].0 <= end + COALESCE_GAP {
                end = end.max(lists[j].0 + lists[j].1);
                j += 1;
            }
            let span = self.read(idx.offset + start, end - start)?;
            for l in &lists[i..j] {
                let a = (l.0 - start) as usize;
                out.extend(decode_list(&span[a..a + l.1 as usize], l.2)?);
            }
            i = j;
        }
        Ok(())
    }

    /// Candidate feature offsets for a substring query on a String column with a trigram
    /// index, ascending. Candidates must be checked against the real predicate. Returns
    /// `None` if the pattern has fewer than 3 code points, so the index cannot be used.
    pub fn substring(&mut self, column: &str, pattern: &str) -> Result<Option<Vec<u64>>> {
        let Some(idx) = self.find(column, IndexType::Trigram) else {
            return fail(format!("no trigram index on {column:?}"));
        };
        let folded = case_fold(pattern);
        if folded.chars().count() < 3 {
            return Ok(None);
        }
        let mut entries = Vec::new();
        for g in trigrams(&folded) {
            match self.point_entry(&idx, &g)? {
                Some(e) => entries.push(e),
                None => return Ok(Some(Vec::new())),
            }
        }
        entries.sort_by_key(|e| e.count);
        let mut cand: Option<Vec<u64>> = None;
        for e in &entries {
            if cand.as_ref().is_some_and(|c| c.len() <= SKIP_BELOW) {
                break;
            }
            let list = self.entry_offsets(&idx, e)?;
            let next = match cand {
                None => list,
                Some(c) => intersect(&c, &list),
            };
            let empty = next.is_empty();
            cand = Some(next);
            if empty {
                break;
            }
        }
        Ok(Some(cand.unwrap_or_default()))
    }
}

fn push_leaf(
    idx: &Idx,
    page: &[u8],
    lo: &Bound<Vec<u8>>,
    hi: &Bound<Vec<u8>>,
    out: &mut Vec<LeafEntry>,
) -> Result<()> {
    for e in parse_leaf(page, idx.kind, idx.length)? {
        let above = match lo {
            Bound::Unbounded => true,
            Bound::Included(k) => cmp_keys(idx.kind, &e.key, k) != Ordering::Less,
            Bound::Excluded(k) => cmp_keys(idx.kind, &e.key, k) == Ordering::Greater,
        };
        let below = match hi {
            Bound::Unbounded => true,
            Bound::Included(k) => cmp_keys(idx.kind, &e.key, k) != Ordering::Greater,
            Bound::Excluded(k) => cmp_keys(idx.kind, &e.key, k) == Ordering::Less,
        };
        if above && below {
            out.push(e);
        }
    }
    Ok(())
}

/// Intersection of two ascending lists.
pub fn intersect(a: &[u64], b: &[u64]) -> Vec<u64> {
    let (mut i, mut j) = (0, 0);
    let mut out = Vec::new();
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            Ordering::Less => i += 1,
            Ordering::Greater => j += 1,
            Ordering::Equal => {
                out.push(a[i]);
                i += 1;
                j += 1;
            }
        }
    }
    out
}

/// Reads single features of a data file by their feature offset.
pub struct FeatureFetcher<D: Read + Seek> {
    data: D,
    section_start: u64,
    fbs: FgbFeature,
    /// Number of features read.
    pub reads: u64,
}

impl<D: Read + Seek> FeatureFetcher<D> {
    pub fn new(mut data: D) -> Result<Self> {
        let (head, _) = head_and_header(&mut data)?;
        let header_buf = head[8..].to_vec();
        let header = size_prefixed_root_as_header(&header_buf)?;
        let (count, node) = (header.features_count() as usize, header.index_node_size());
        let index = if node > 0 && count > 0 {
            crate::packed_r_tree::PackedRTree::index_size(count, node) as u64
        } else {
            0
        };
        Ok(Self {
            data,
            section_start: head.len() as u64 + index,
            fbs: FgbFeature {
                header_buf,
                feature_buf: Vec::new(),
            },
            reads: 0,
        })
    }

    /// Read the feature at `offset` (relative to the feature section).
    pub fn get(&mut self, offset: u64) -> Result<&FgbFeature> {
        self.data
            .seek(SeekFrom::Start(self.section_start + offset))?;
        let mut sb = [0u8; 4];
        self.data.read_exact(&mut sb)?;
        let size = u32::from_le_bytes(sb) as usize;
        if size > FEATURE_MAX_BUFFER_SIZE {
            return fail("feature larger than the buffer budget");
        }
        self.fbs.feature_buf.clear();
        self.fbs.feature_buf.extend_from_slice(&sb);
        self.fbs.feature_buf.resize(size + 4, 0);
        self.data.read_exact(&mut self.fbs.feature_buf[4..])?;
        crate::feature_generated::size_prefixed_root_as_feature(&self.fbs.feature_buf)?;
        self.reads += 1;
        Ok(&self.fbs)
    }
}
