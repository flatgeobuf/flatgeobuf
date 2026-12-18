use super::MAGIC;
use super::codec::{
    KeyKind, KeyValue, case_fold, cmp_keys, composite_bounds, composite_component, fail,
    key_from_query, trigrams, within_bounds,
};
use super::index_generated::{IndexType, Normalization, size_prefixed_root_as_directory};
use super::tree::{
    ChildEntry, LeafEntry, Loc, MAX_OFFSET_VARINT, MAX_READ, RangeRead, decode_list_prefix,
    last_le, parse_internal, parse_leaf,
};
use crate::error::{Error, Result};
use crate::header_generated::{ColumnType, size_prefixed_root_as_header};
use crate::properties_reader::FgbFeature;
use crate::{FEATURE_MAX_BUFFER_SIZE, HEADER_MAX_BUFFER_SIZE, check_magic_bytes};
use std::cmp::Ordering;

pub use std::ops::Bound;

const MAX_DIRECTORY: u64 = 16 * 1024 * 1024;
/// Posting lists closer together than this are fetched with one request.
const COALESCE_GAP: u64 = 4096;
/// Bytes requested first when opening, so the directory usually arrives in one request.
const OPEN_PREFIX: u64 = 4096;
/// All internal pages of an index are fetched at once, with one request, when they take at most
/// this many bytes. Larger sets are read one page per level along the paths that are looked up.
const EAGER_UPPER_MAX: u64 = 64 * 1024;
/// Internal pages that are read one by one are kept in memory up to this many bytes.
const UPPER_CACHE_MAX: u64 = 4 * 1024 * 1024;
/// The number of results after which a reader stops, unless told otherwise with
/// [`SidecarReader::set_limit`]. A query with more matches returns `limit + 1` of them, so the
/// caller can tell that it was cut short. A very common key or a very short substring would
/// otherwise select most of the file.
pub const DEFAULT_LIMIT: usize = 100;
/// Leaf pages read per round by a query with a limit, until it has enough entries.
const LIMITED_PAGES_PER_ROUND: usize = 4;
/// Posting lists fetched per round after the rarest one.
const LIST_BATCH: usize = 4;
/// A further posting list is only fetched if it is shorter than this many bytes per remaining
/// candidate, because reading a candidate feature costs about that much. Not tuned: with the
/// TypeScript reader, which makes the same choice, values from 128 to 32768 gave the same times on
/// the substring queries tried, against a local server that adds 10 to 150 ms per request.
const FEATURE_COST_BYTES: u64 = 512;

/// Requests and bytes read from the sidecar.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Ranges fetched from the source; each is one request.
    pub requests: u64,
    pub bytes: u64,
    /// Sequential batches: requests of one batch do not depend on each other.
    pub rounds: u64,
}

#[derive(Clone)]
struct Idx {
    pos: usize,
    upper_length: u64,
    type_: IndexType,
    /// One column, or several for a composite B-tree.
    columns: Vec<String>,
    kind: KeyKind,
    /// Key kind of each column of a composite index, empty for the others.
    parts: Vec<KeyKind>,
    offset: u64,
    length: u64,
    root_offset: u64,
    root_length: u64,
    height: u8,
}

/// The posting list of one key, of which a prefix can be read. Its size is known from the leaf
/// entry, so getting a handle reads no list. Offsets are ascending, so a prefix holds the features
/// that come first in the file.
pub(crate) struct ListHandle {
    idx: Idx,
    entry: Option<LeafEntry>,
    /// Number of features in the list: 0 if the key is not in the index.
    pub count: u64,
    /// Bytes of the list, 0 for a key of one feature, which is stored in the leaf.
    pub list_bytes: u64,
}

impl ListHandle {
    fn new(idx: Idx, entry: Option<LeafEntry>) -> Self {
        let count = entry.as_ref().map_or(0, |e| e.count);
        let list_bytes = entry.as_ref().map_or(0, list_len);
        Self {
            idx,
            entry,
            count,
            list_bytes,
        }
    }
}

pub struct SidecarReader<R: RangeRead> {
    src: R,
    prefix: Vec<u8>,
    upper: Vec<Option<Vec<u8>>>,
    page_cache: std::collections::HashMap<(usize, u64), Vec<u8>>,
    page_cache_bytes: u64,
    limit: usize,
    blob_start: u64,
    indexes: Vec<Idx>,
    stats: Stats,
}

/// Check the start of a data file and return the bytes through the end of the header: the
/// magic bytes, the size prefix and the header.
fn header_prefix(buf: &[u8]) -> Result<&[u8]> {
    if buf.len() < 12 || !check_magic_bytes(&buf[..8]) {
        return Err(Error::MissingMagicBytes);
    }
    let hsize = u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]) as usize;
    if !(8..=HEADER_MAX_BUFFER_SIZE).contains(&hsize) {
        return Err(Error::IllegalHeaderSize(hsize));
    }
    buf.get(..12 + hsize)
        .ok_or_else(|| Error::IndexSidecar("truncated data file header".into()))
}

fn read_header_counted<R: RangeRead>(src: &mut R) -> Result<(Vec<u8>, Stats)> {
    let mut stats = Stats::default();
    let mut buf = src.read_range(0, OPEN_PREFIX)?;
    stats.requests += 1;
    stats.rounds += 1;
    stats.bytes += buf.len() as u64;
    if buf.len() >= 12 && check_magic_bytes(&buf[..8]) {
        let hsize = u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]) as usize;
        if (8..=HEADER_MAX_BUFFER_SIZE).contains(&hsize) && buf.len() < 12 + hsize {
            let more = src.read_range(buf.len() as u64, (12 + hsize - buf.len()) as u64)?;
            stats.requests += 1;
            stats.rounds += 1;
            stats.bytes += more.len() as u64;
            buf.extend(more);
        }
    }
    let len = header_prefix(&buf)?.len();
    buf.truncate(len);
    Ok((buf, stats))
}

/// Read the start of a data file: the magic bytes, the size prefix and the header, which is
/// what [`SidecarReader::open`] needs. Takes one request if the header fits in the first
/// 4 KiB, otherwise two.
pub fn read_header<R: RangeRead>(src: &mut R) -> Result<Vec<u8>> {
    Ok(read_header_counted(src)?.0)
}

impl<R: RangeRead> SidecarReader<R> {
    /// Open a sidecar for a data file.
    ///
    /// `header` is the start of the data file through the end of its header (magic bytes, size
    /// prefix and header; later bytes are ignored), for example from [`read_header`] or
    /// [`RangeFeatureFetcher::header_bytes`]. It gives the column types.
    ///
    /// The sidecar cannot be checked against the data file: keeping the two files in step is
    /// up to the caller. Indexes of unknown kinds are skipped.
    pub fn open(mut src: R, header: &[u8]) -> Result<Self> {
        let head = header_prefix(header)?;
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
        let mut prefix = src.read_range(0, OPEN_PREFIX)?;
        stats.requests += 1;
        stats.rounds += 1;
        stats.bytes += prefix.len() as u64;
        if prefix.len() < 12 || prefix[..8] != MAGIC {
            return fail("missing or unsupported sidecar magic bytes");
        }
        let dsize = u64::from(u32::from_le_bytes([
            prefix[8], prefix[9], prefix[10], prefix[11],
        ]));
        if !(8..=MAX_DIRECTORY).contains(&dsize) {
            return fail("illegal directory size");
        }
        let need = 12 + dsize;
        if (prefix.len() as u64) < need {
            let more = src.read_range(prefix.len() as u64, need - prefix.len() as u64)?;
            stats.requests += 1;
            stats.rounds += 1;
            stats.bytes += more.len() as u64;
            prefix.extend(more);
            if (prefix.len() as u64) < need {
                return fail("truncated directory");
            }
        }
        let dir = size_prefixed_root_as_directory(&prefix[8..need as usize])?;

        let mut indexes = Vec::new();
        for i in dir.indexes().iter() {
            let (cols, t, n) = (i.columns(), i.type_(), i.normalization());
            let columns: Vec<String> = cols.iter().map(str::to_string).collect();
            if columns.is_empty() || (t == IndexType::Trigram && columns.len() != 1) {
                continue;
            }
            // The type of each column; an index on a column the data file lacks is skipped.
            let found: Vec<Option<ColumnType>> = columns
                .iter()
                .map(|c| types.iter().find(|(n, _)| n == c).map(|x| x.1))
                .collect();
            if found.iter().any(Option::is_none)
                || columns
                    .iter()
                    .enumerate()
                    .any(|(a, c)| columns[..a].contains(c))
            {
                continue;
            }
            let cts: Vec<ColumnType> = found.into_iter().flatten().collect();
            let mut parts = Vec::new();
            let kind = match (t, n) {
                (IndexType::BTree, Normalization::Exact) => {
                    let kinds: Option<Vec<KeyKind>> =
                        cts.iter().map(|c| KeyKind::for_column(*c)).collect();
                    let Some(kinds) = kinds else { continue };
                    if kinds.len() == 1 {
                        kinds[0]
                    } else {
                        parts = kinds;
                        KeyKind::Composite
                    }
                }
                (IndexType::Trigram, Normalization::SimpleCaseFold)
                    if cts[0] == ColumnType::String =>
                {
                    KeyKind::Utf8
                }
                _ => continue,
            };
            if i.root_offset()
                .checked_add(i.root_length())
                .is_none_or(|e| e > i.length())
                || i.upper_length() > i.length()
                || (i.height() == 0) != (i.length() == 0)
            {
                return fail("index root outside the index blob");
            }
            indexes.push(Idx {
                pos: indexes.len(),
                upper_length: i.upper_length(),
                type_: t,
                columns,
                kind,
                parts,
                offset: i.offset(),
                length: i.length(),
                root_offset: i.root_offset(),
                root_length: i.root_length(),
                height: i.height(),
            });
        }
        let upper = vec![None; indexes.len()];
        Ok(Self {
            src,
            prefix,
            upper,
            page_cache: std::collections::HashMap::new(),
            page_cache_bytes: 0,
            limit: DEFAULT_LIMIT,
            blob_start: 12 + dsize,
            indexes,
            stats,
        })
    }

    /// The most results of a query, [`DEFAULT_LIMIT`] by default; `usize::MAX` for no limit.
    ///
    /// A query that has more than `limit` matches returns `limit + 1` offsets, so that
    /// `result.len() > limit` tells that it was cut short. [`lookup`](Self::lookup) and
    /// [`substring`](Self::substring) then return the first offsets, and only that part of a
    /// long posting list is read. [`range`](Self::range) returns those of the keys that sort
    /// first and stops reading pages and lists beyond them.
    pub fn set_limit(&mut self, limit: usize) {
        self.limit = limit.max(1);
    }

    /// The limit set with [`set_limit`](Self::set_limit).
    pub fn limit(&self) -> usize {
        self.limit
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

    /// True if there is a composite B-tree on exactly these columns, in this order.
    pub fn has_composite_btree(&self, columns: &[&str]) -> bool {
        self.find_composite(columns).is_some()
    }

    /// The columns of each composite B-tree, in the order of the index.
    pub fn composite_btrees(&self) -> Vec<Vec<String>> {
        self.indexes
            .iter()
            .filter(|i| i.type_ == IndexType::BTree && i.columns.len() > 1)
            .map(|i| i.columns.clone())
            .collect()
    }

    /// The key kind of the B-tree index on a column.
    pub(crate) fn key_kind(&self, column: &str) -> Result<KeyKind> {
        match self.find(column, IndexType::BTree) {
            Some(idx) => Ok(idx.kind),
            None => fail(format!("no B-tree index on {column:?}")),
        }
    }

    /// The key of the leading components of a composite index, one value for each.
    fn composite_prefix(idx: &Idx, eq: &[KeyValue]) -> Result<Vec<u8>> {
        if eq.len() > idx.parts.len() {
            return fail("more values than the index has columns");
        }
        let mut key = Vec::new();
        for (v, kind) in eq.iter().zip(&idx.parts) {
            composite_component(*kind, &key_from_query(*kind, *v)?, &mut key)?;
        }
        Ok(key)
    }

    /// The posting list of the key that holds one value for each column of a composite B-tree,
    /// without reading it.
    pub(crate) fn composite_eq_list(
        &mut self,
        columns: &[&str],
        values: &[KeyValue],
    ) -> Result<ListHandle> {
        let Some(idx) = self.find_composite(columns) else {
            return fail(format!("no composite B-tree index on {columns:?}"));
        };
        if values.len() != idx.parts.len() {
            return fail("a point lookup needs a value for every column of the index");
        }
        let key = Self::composite_prefix(&idx, values)?;
        let entry = self.point_entries(&idx, &[key])?.remove(0);
        Ok(ListHandle::new(idx, entry))
    }

    /// Feature offsets of the features of a composite B-tree whose first columns equal `eq`, and,
    /// if `range` is given, whose next column is within it, ascending: at most `limit + 1` of
    /// them, those of the smallest keys, see [`set_limit`](Self::set_limit).
    ///
    /// `columns` are all the columns of the index. `eq` holds a value for each of the first
    /// `eq.len()` of them, which can be none; the range is on the column after those. A feature
    /// without a value for a column that the query uses is not in the result.
    pub fn composite_scan(
        &mut self,
        columns: &[&str],
        eq: &[KeyValue],
        range: Option<(Bound<KeyValue>, Bound<KeyValue>)>,
    ) -> Result<Vec<u64>> {
        let Some(idx) = self.find_composite(columns) else {
            return fail(format!("no composite B-tree index on {columns:?}"));
        };
        let prefix = Self::composite_prefix(&idx, eq)?;
        let bounds = match range {
            None => composite_bounds(&prefix, None),
            Some((lower, upper)) => {
                let Some(&kind) = idx.parts.get(eq.len()) else {
                    return fail("a range needs a column after the equality values");
                };
                let conv = |b: Bound<KeyValue>| -> Result<Bound<Vec<u8>>> {
                    let one = |v: KeyValue| -> Result<Vec<u8>> {
                        let mut out = Vec::new();
                        composite_component(kind, &key_from_query(kind, v)?, &mut out)?;
                        Ok(out)
                    };
                    Ok(match b {
                        Bound::Included(v) => Bound::Included(one(v)?),
                        Bound::Excluded(v) => Bound::Excluded(one(v)?),
                        Bound::Unbounded => Bound::Unbounded,
                    })
                };
                let (lo, hi) = (conv(lower)?, conv(upper)?);
                composite_bounds(&prefix, Some((&lo, &hi)))
            }
        };
        let Some((lo, hi)) = bounds else {
            return Ok(Vec::new());
        };
        self.scan_keys(&idx, lo, hi)
    }

    /// Run `f` with another limit, then restore the limit that was set.
    pub(crate) fn with_limit<T>(
        &mut self,
        limit: usize,
        f: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<T> {
        let before = std::mem::replace(&mut self.limit, limit);
        let out = f(self);
        self.limit = before;
        out
    }

    /// The posting list of a key of a B-tree index, without reading it.
    pub(crate) fn eq_list(&mut self, column: &str, value: KeyValue) -> Result<ListHandle> {
        let Some(idx) = self.find(column, IndexType::BTree) else {
            return fail(format!("no B-tree index on {column:?}"));
        };
        let key = key_from_query(idx.kind, value)?;
        let entry = self.point_entries(&idx, &[key])?.remove(0);
        Ok(ListHandle::new(idx, entry))
    }

    /// The posting list of the rarest trigram of a pattern, without reading it. Every feature
    /// that contains the pattern is in it. It is empty if a trigram is not in the index, so no
    /// feature can match. `None` if the pattern has fewer than 3 code points.
    pub(crate) fn trigram_list(
        &mut self,
        column: &str,
        pattern: &str,
    ) -> Result<Option<ListHandle>> {
        let Some(idx) = self.find(column, IndexType::Trigram) else {
            return fail(format!("no trigram index on {column:?}"));
        };
        let folded = case_fold(pattern);
        if folded.chars().count() < 3 {
            return Ok(None);
        }
        let mut rarest: Option<LeafEntry> = None;
        for found in self.point_entries(&idx, &trigrams(&folded))? {
            let Some(e) = found else {
                return Ok(Some(ListHandle::new(idx, None)));
            };
            if rarest.as_ref().is_none_or(|r| e.count < r.count) {
                rarest = Some(e);
            }
        }
        Ok(Some(ListHandle::new(idx, rarest)))
    }

    /// The first `n` offsets of each list, or all of them if there are fewer, in one batch.
    /// Only the bytes of those offsets are read.
    pub(crate) fn take_lists(&mut self, wanted: &[(&ListHandle, u64)]) -> Result<Vec<Vec<u64>>> {
        let mut out: Vec<Vec<u64>> = vec![Vec::new(); wanted.len()];
        let mut ranges = Vec::new();
        // (slot, count, offsets wanted) of each range.
        let mut slots = Vec::new();
        for (i, (h, n)) in wanted.iter().enumerate() {
            let n = (*n).min(h.count);
            let Some(e) = &h.entry else { continue };
            if n == 0 {
                continue;
            }
            match e.loc {
                Loc::Inline(o) => out[i] = vec![o],
                Loc::List { offset, length } => {
                    let bytes = length.min(n.saturating_mul(MAX_OFFSET_VARINT));
                    ranges.push((h.idx.offset.saturating_add(offset), bytes));
                    slots.push((i, e.count, n));
                }
            }
        }
        for (b, (i, count, n)) in self.read_many(&ranges)?.into_iter().zip(slots) {
            out[i] = decode_list_prefix(&b, count, n)?;
        }
        Ok(out)
    }

    /// The index of a type on exactly this one column.
    fn find(&self, column: &str, t: IndexType) -> Option<Idx> {
        self.indexes
            .iter()
            .find(|i| i.type_ == t && i.columns.len() == 1 && i.columns[0] == column)
            .cloned()
    }

    /// The composite B-tree on exactly these columns, in this order.
    fn find_composite(&self, columns: &[&str]) -> Option<Idx> {
        self.indexes
            .iter()
            .find(|i| {
                i.type_ == IndexType::BTree
                    && i.columns.len() > 1
                    && i.columns
                        .iter()
                        .map(String::as_str)
                        .eq(columns.iter().copied())
            })
            .cloned()
    }

    /// Read ranges relative to the blob start, as one batch. Ranges inside the open prefix
    /// cost nothing.
    fn read_many(&mut self, ranges: &[(u64, u64)]) -> Result<Vec<Vec<u8>>> {
        let mut out: Vec<Vec<u8>> = vec![Vec::new(); ranges.len()];
        let mut fetch = Vec::new();
        let mut slot = Vec::new();
        for (i, &(o, l)) in ranges.iter().enumerate() {
            let Some(a) = self.blob_start.checked_add(o) else {
                return fail("offset overflow");
            };
            let Some(end) = a.checked_add(l) else {
                return fail("offset overflow");
            };
            if l > MAX_READ {
                return fail("range read too large");
            }
            if end <= self.prefix.len() as u64 {
                out[i] = self.prefix[a as usize..end as usize].to_vec();
            } else {
                fetch.push((a, l));
                slot.push(i);
            }
        }
        if !fetch.is_empty() {
            let got = self.src.read_ranges(&fetch)?;
            if got.len() != fetch.len() {
                return fail("source returned the wrong number of ranges");
            }
            self.stats.rounds += 1;
            for ((g, &(_, l)), &i) in got.into_iter().zip(&fetch).zip(&slot) {
                if g.len() as u64 != l {
                    return fail("short read from the sidecar source");
                }
                self.stats.requests += 1;
                self.stats.bytes += l;
                out[i] = g;
            }
        }
        Ok(out)
    }

    fn read(&mut self, offset: u64, len: u64) -> Result<Vec<u8>> {
        Ok(self.read_many(&[(offset, len)])?.remove(0))
    }

    /// Pages of an index as `(offset, length)` within its blob, as one batch. The internal
    /// pages are fetched once, with one request, and then served from memory.
    fn pages(&mut self, idx: &Idx, pages: &[(u64, u64)]) -> Result<Vec<Vec<u8>>> {
        let inside = |o: u64, l: u64| o.checked_add(l).is_some_and(|e| e <= idx.upper_length);
        // A small set of internal pages is fetched at once, with one request.
        let eager = idx.upper_length > 0 && idx.upper_length <= EAGER_UPPER_MAX;
        if eager && self.upper[idx.pos].is_none() && pages.iter().any(|&(o, l)| inside(o, l)) {
            let u = self.read(idx.offset, idx.upper_length)?;
            self.upper[idx.pos] = Some(u);
        }
        let mut out = vec![Vec::new(); pages.len()];
        let mut fetch = Vec::new();
        let mut slot = Vec::new();
        for (i, &(o, l)) in pages.iter().enumerate() {
            if let (Some(u), true) = (&self.upper[idx.pos], inside(o, l)) {
                out[i] = u[o as usize..(o + l) as usize].to_vec();
            } else if let Some(p) = self.page_cache.get(&(idx.pos, o)) {
                out[i] = p.clone();
            } else {
                fetch.push((idx.offset.saturating_add(o), l));
                slot.push(i);
            }
        }
        for (g, i) in self.read_many(&fetch)?.into_iter().zip(slot) {
            // Internal pages of a large index are kept, up to a budget, so the top of the tree
            // is read once however many lookups follow. Leaves are not kept.
            let (o, l) = pages[i];
            if inside(o, l) && self.page_cache_bytes + l <= UPPER_CACHE_MAX {
                self.page_cache_bytes += l;
                self.page_cache.insert((idx.pos, o), g.clone());
            }
            out[i] = g;
        }
        Ok(out)
    }

    /// Leaf entries for several keys, descending all keys together: one batch per level.
    fn point_entries(&mut self, idx: &Idx, keys: &[Vec<u8>]) -> Result<Vec<Option<LeafEntry>>> {
        let mut out: Vec<Option<LeafEntry>> = vec![None; keys.len()];
        if idx.height == 0 {
            return Ok(out);
        }
        let mut cur: Vec<Option<(u64, u64)>> =
            vec![Some((idx.root_offset, idx.root_length)); keys.len()];
        for level in 1..=idx.height {
            let mut pages: Vec<(u64, u64)> = cur.iter().flatten().copied().collect();
            pages.sort_unstable();
            pages.dedup();
            if pages.is_empty() {
                break;
            }
            let bufs = self.pages(idx, &pages)?;
            if level == idx.height {
                let parsed = bufs
                    .iter()
                    .map(|b| parse_leaf(b, idx.kind, idx.length))
                    .collect::<Result<Vec<Vec<LeafEntry>>>>()?;
                for (k, c) in cur.iter().enumerate() {
                    let Some(Ok(n)) = c.map(|p| pages.binary_search(&p)) else {
                        continue;
                    };
                    let entries = &parsed[n];
                    if let Ok(i) =
                        entries.binary_search_by(|e| cmp_keys(idx.kind, &e.key, &keys[k]))
                    {
                        out[k] = Some(entries[i].clone());
                    }
                }
            } else {
                let parsed = bufs
                    .iter()
                    .map(|b| parse_internal(b, idx.kind, idx.length))
                    .collect::<Result<Vec<Vec<ChildEntry>>>>()?;
                for (k, c) in cur.iter_mut().enumerate() {
                    let Some(Ok(n)) = c.map(|p| pages.binary_search(&p)) else {
                        *c = None;
                        continue;
                    };
                    *c = last_le(&parsed[n], idx.kind, &keys[k])
                        .map(|i| (parsed[n][i].offset, parsed[n][i].length));
                }
            }
        }
        Ok(out)
    }

    /// Feature offsets of several entries, with all posting lists fetched as one batch.
    /// The posting lists of leaf entries. `wanted[i]`, if given, is the number of offsets needed
    /// from the list of entry `i`: only the bytes of that many are read.
    fn entry_lists(
        &mut self,
        idx: &Idx,
        entries: &[LeafEntry],
        wanted: Option<&[u64]>,
    ) -> Result<Vec<Vec<u64>>> {
        let want = |i: usize| wanted.map_or(entries[i].count, |w| w[i]);
        let mut out: Vec<Vec<u64>> = vec![Vec::new(); entries.len()];
        let mut ranges = Vec::new();
        let mut slot = Vec::new();
        for (i, e) in entries.iter().enumerate() {
            match e.loc {
                Loc::Inline(o) => out[i] = vec![o],
                Loc::List { offset, length } => {
                    let bytes = length.min(want(i).saturating_mul(MAX_OFFSET_VARINT));
                    ranges.push((idx.offset.saturating_add(offset), bytes));
                    slot.push(i);
                }
            }
        }
        for (b, i) in self.read_many(&ranges)?.into_iter().zip(slot) {
            out[i] = decode_list_prefix(&b, entries[i].count, want(i))?;
        }
        Ok(out)
    }

    /// Feature offsets of the features whose column equals `value`, ascending: at most
    /// `limit + 1` of them, see [`set_limit`](Self::set_limit).
    pub fn lookup(&mut self, column: &str, value: KeyValue) -> Result<Vec<u64>> {
        let Some(idx) = self.find(column, IndexType::BTree) else {
            return fail(format!("no B-tree index on {column:?}"));
        };
        let key = key_from_query(idx.kind, value)?;
        match self.point_entries(&idx, &[key])?.remove(0) {
            Some(e) => {
                let want = self.want();
                Ok(self.entry_lists(&idx, &[e], Some(&[want]))?.remove(0))
            }
            None => Ok(Vec::new()),
        }
    }

    /// The number of offsets a query reads: one more than the limit.
    fn want(&self) -> u64 {
        (self.limit as u64).saturating_add(1)
    }

    /// Feature offsets of the features whose column lies within the bounds, ascending: at most
    /// `limit + 1` of them, those of the smallest keys, see [`set_limit`](Self::set_limit).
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
        self.scan_keys(&idx, lo, hi)
    }

    /// Offsets of the entries of an index whose key is within byte bounds, as for
    /// [`range`](Self::range).
    fn scan_keys(&mut self, idx: &Idx, lo: Bound<Vec<u8>>, hi: Bound<Vec<u8>>) -> Result<Vec<u64>> {
        let idx = idx.clone();
        let want = self.want();
        let mut entries = Vec::new();
        let mut found = 0u64;
        if idx.height > 0 {
            let mut walk = Walk {
                lo: &lo,
                hi: &hi,
                want,
                found: &mut found,
                out: &mut entries,
            };
            self.visit(&idx, idx.root_offset, idx.root_length, 1, &mut walk)?;
        }
        // The entries with the smallest keys that hold `want` offsets, and how much of each list.
        let mut out = Vec::new();
        let mut lists = Vec::new();
        let mut taken = 0u64;
        for e in &entries {
            if taken >= want {
                break;
            }
            let n = e.count.min(want - taken);
            taken += n;
            match e.loc {
                Loc::Inline(o) => out.push(o),
                Loc::List { offset, length } => lists.push((offset, length, e.count, n)),
            }
        }
        self.fetch_lists(&idx, &mut lists, &mut out)?;
        out.sort_unstable();
        out.dedup();
        Ok(out)
    }

    fn visit(&mut self, idx: &Idx, off: u64, len: u64, level: u8, w: &mut Walk) -> Result<()> {
        let page = self.pages(idx, &[(off, len)])?.remove(0);
        if level == idx.height {
            return push_leaf(idx, &page, w);
        }
        let ch = parse_internal(&page, idx.kind, idx.length)?;
        let first = match w.lo {
            Bound::Unbounded => 0,
            Bound::Included(k) | Bound::Excluded(k) => last_le(&ch, idx.kind, k).unwrap_or(0),
        };
        let last = match w.hi {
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
            .all(|p| p[0].offset + p[0].length == p[1].offset);
        if level + 1 == idx.height && contiguous {
            // Consecutive leaf pages: one request each time, a few pages at a time with a limit
            // so that the pages beyond it are not read.
            let per_round = if w.want == u64::MAX {
                sel.len()
            } else {
                LIMITED_PAGES_PER_ROUND
            };
            for group in sel.chunks(per_round) {
                if *w.found >= w.want {
                    break;
                }
                let total: u64 = group.iter().map(|c| c.length).sum();
                let span = self.read(idx.offset.saturating_add(group[0].offset), total)?;
                let mut at = 0usize;
                for c in group {
                    let end = at + c.length as usize;
                    push_leaf(idx, &span[at..end], w)?;
                    at = end;
                }
            }
        } else {
            for c in sel {
                if *w.found >= w.want {
                    break;
                }
                self.visit(idx, c.offset, c.length, level + 1, w)?;
            }
        }
        Ok(())
    }

    /// Read the first `n` offsets of posting lists `(offset, length, count, n)`, with nearby
    /// lists merged into one request.
    fn fetch_lists(
        &mut self,
        idx: &Idx,
        lists: &mut [(u64, u64, u64, u64)],
        out: &mut Vec<u64>,
    ) -> Result<()> {
        for l in lists.iter_mut() {
            l.1 = l.1.min(l.3.saturating_mul(MAX_OFFSET_VARINT));
        }
        lists.sort_unstable();
        let mut spans = Vec::new();
        let mut i = 0;
        while i < lists.len() {
            let start = lists[i].0;
            let mut end = lists[i].0 + lists[i].1;
            let mut j = i + 1;
            while j < lists.len() && lists[j].0 <= end + COALESCE_GAP {
                end = end.max(lists[j].0 + lists[j].1);
                j += 1;
            }
            spans.push((i, j, start, end));
            i = j;
        }
        let ranges: Vec<(u64, u64)> = spans
            .iter()
            .map(|&(_, _, s, e)| (idx.offset.saturating_add(s), e - s))
            .collect();
        for (buf, &(i, j, start, _)) in self.read_many(&ranges)?.iter().zip(&spans) {
            for l in &lists[i..j] {
                let a = (l.0 - start) as usize;
                out.extend(decode_list_prefix(&buf[a..a + l.1 as usize], l.2, l.3)?);
            }
        }
        Ok(())
    }

    /// Candidate feature offsets for a substring query on a String column with a trigram
    /// index, ascending, or `None` if the pattern has fewer than 3 code points so that the
    /// index cannot be used. Candidates can be false positives: check the real predicate on
    /// each feature. A pattern that cannot match returns an empty list.
    ///
    /// At most `limit + 1` candidates are returned, see [`set_limit`](Self::set_limit). Because
    /// some candidates are not matches, a short result does not mean the real matches were
    /// found: to get `limit` real matches, read all candidates (limit `usize::MAX`) and check
    /// them in chunks. A pattern of 3 code points has one trigram, so only the start of its one
    /// posting list is read.
    ///
    /// All trigrams are looked up together, one batch per tree level. The rarest posting
    /// list is fetched first. Further lists are fetched only while they are cheaper than the
    /// candidates they can remove, taking a candidate to cost 512 bytes.
    pub fn substring(&mut self, column: &str, pattern: &str) -> Result<Option<Vec<u64>>> {
        let Some(idx) = self.find(column, IndexType::Trigram) else {
            return fail(format!("no trigram index on {column:?}"));
        };
        let folded = case_fold(pattern);
        if folded.chars().count() < 3 {
            return Ok(None);
        }
        let mut entries = Vec::new();
        for found in self.point_entries(&idx, &trigrams(&folded))? {
            match found {
                Some(e) => entries.push(e),
                None => return Ok(Some(Vec::new())),
            }
        }
        entries.sort_by_key(|e| e.count);
        if entries.len() == 1 {
            let want = self.want();
            return Ok(Some(
                self.entry_lists(&idx, &entries, Some(&[want]))?.remove(0),
            ));
        }
        let mut cand = self.entry_lists(&idx, &entries[..1], None)?.remove(0);
        let mut next = 1;
        while next < entries.len() && !cand.is_empty() {
            let limit = cand.len() as u64 * FEATURE_COST_BYTES;
            let mut end = next;
            while end < entries.len() && end - next < LIST_BATCH && list_len(&entries[end]) <= limit
            {
                end += 1;
            }
            if end == next {
                break;
            }
            for list in self.entry_lists(&idx, &entries[next..end], None)? {
                cand = intersect(&cand, &list);
            }
            next = end;
        }
        cand.truncate(self.want().try_into().unwrap_or(usize::MAX));
        Ok(Some(cand))
    }
}

fn list_len(e: &LeafEntry) -> u64 {
    match e.loc {
        Loc::Inline(_) => 0,
        Loc::List { length, .. } => length,
    }
}

/// What a range query is looking for, and what it has found so far.
struct Walk<'a> {
    lo: &'a Bound<Vec<u8>>,
    hi: &'a Bound<Vec<u8>>,
    /// Stop once this many offsets are known.
    want: u64,
    found: &'a mut u64,
    out: &'a mut Vec<LeafEntry>,
}

fn push_leaf(idx: &Idx, page: &[u8], w: &mut Walk) -> Result<()> {
    for e in parse_leaf(page, idx.kind, idx.length)? {
        if within_bounds(idx.kind, &e.key, w.lo, w.hi) {
            *w.found += e.count;
            w.out.push(e);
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

/// How a [`RangeFeatureFetcher`] groups and reads features.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FetchConfig {
    /// Features whose offsets are at most this far apart (after the tail) share one request.
    pub merge_gap: u64,
    /// Bytes requested past the offset of the last feature of a group.
    pub tail: u64,
    /// Upper bound for the size of one request.
    pub max_span: u64,
    /// Requests handed to the source at once, at least 1.
    pub parallel: usize,
}

impl Default for FetchConfig {
    fn default() -> Self {
        FetchConfig {
            merge_gap: 8192,
            tail: 1024,
            max_span: 4 * 1024 * 1024,
            parallel: 8,
        }
    }
}

/// Reads many features of a data file by their feature offsets through a [`RangeRead`]
/// source, for example HTTP range requests.
///
/// Offsets are sorted and grouped: features close together are read with one request, and
/// independent requests are handed to the source in batches. A feature longer than the bytes
/// requested for its group is read again with one more request.
pub struct RangeFeatureFetcher<R: RangeRead> {
    src: R,
    head: Vec<u8>,
    section_start: u64,
    fbs: FgbFeature,
    cfg: FetchConfig,
    stats: Stats,
    /// Number of features read.
    pub reads: u64,
}

impl<R: RangeRead> RangeFeatureFetcher<R> {
    /// Open a data file through `src`. The header is read with one request if it fits in the
    /// first 4 KiB, otherwise two. Any `Read + Seek` source such as a `File` also works.
    pub fn open(mut src: R, cfg: FetchConfig) -> Result<Self> {
        let (head, stats) = read_header_counted(&mut src)?;
        let header_buf = head[8..].to_vec();
        let header = size_prefixed_root_as_header(&header_buf)?;
        let (count, node) = (header.features_count() as usize, header.index_node_size());
        let index = if node > 0 && count > 0 {
            crate::packed_r_tree::PackedRTree::index_size(count, node) as u64
        } else {
            0
        };
        Ok(Self {
            src,
            section_start: head.len() as u64 + index,
            head,
            fbs: FgbFeature {
                header_buf,
                feature_buf: Vec::new(),
            },
            cfg,
            stats,
            reads: 0,
        })
    }

    pub fn stats(&self) -> Stats {
        self.stats
    }

    pub fn reset_stats(&mut self) {
        self.stats = Stats::default();
        self.reads = 0;
    }

    /// A feature made from the bytes of one, as kept from an earlier read.
    pub(crate) fn feature_from(&self, bytes: Vec<u8>) -> FgbFeature {
        FgbFeature {
            header_buf: self.fbs.header_buf.clone(),
            feature_buf: bytes,
        }
    }

    /// The start of the data file through the end of its header, as read by `open`.
    pub fn header_bytes(&self) -> &[u8] {
        &self.head
    }

    /// Read the feature at `offset` (relative to the feature section) with one request, or
    /// two if the feature is longer than the configured tail.
    pub fn get(&mut self, offset: u64) -> Result<&FgbFeature> {
        let start = self.section_start.saturating_add(offset);
        let first = self.cfg.tail.max(4);
        let buf = self.read_batch(&[(start, first)])?.remove(0);
        let Some(sb) = buf.get(..4) else {
            return fail("feature offset beyond the end of the file");
        };
        let size = u32::from_le_bytes([sb[0], sb[1], sb[2], sb[3]]) as usize;
        if size > FEATURE_MAX_BUFFER_SIZE {
            return fail("feature larger than the buffer budget");
        }
        match buf.get(..4 + size) {
            Some(b) => self.load(b)?,
            None => {
                let full = self.read_batch(&[(start, 4 + size as u64)])?.remove(0);
                if full.len() != 4 + size {
                    return fail("feature runs past the end of the file");
                }
                self.load(&full)?;
            }
        }
        Ok(&self.fbs)
    }

    fn read_batch(&mut self, ranges: &[(u64, u64)]) -> Result<Vec<Vec<u8>>> {
        let got = self.src.read_ranges(ranges)?;
        if got.len() != ranges.len() {
            return fail("source returned the wrong number of ranges");
        }
        self.stats.rounds += 1;
        for g in &got {
            self.stats.requests += 1;
            self.stats.bytes += g.len() as u64;
        }
        Ok(got)
    }

    fn load(&mut self, bytes: &[u8]) -> Result<()> {
        self.fbs.feature_buf.clear();
        self.fbs.feature_buf.extend_from_slice(bytes);
        crate::feature_generated::size_prefixed_root_as_feature(&self.fbs.feature_buf)?;
        self.reads += 1;
        Ok(())
    }

    /// Call `f(offset, feature)` for each distinct offset (relative to the feature section).
    /// Features read in the first round come in ascending offset order, followed by any that
    /// needed a second request.
    pub fn get_many(
        &mut self,
        offsets: &[u64],
        mut f: impl FnMut(u64, &FgbFeature) -> Result<()>,
    ) -> Result<()> {
        let mut offs = offsets.to_vec();
        offs.sort_unstable();
        offs.dedup();
        let cfg = self.cfg;
        let parallel = cfg.parallel.max(1);
        // (start, end, first index, end index) of each group.
        let mut groups: Vec<(u64, u64, usize, usize)> = Vec::new();
        let mut i = 0;
        while i < offs.len() {
            let start = offs[i];
            let mut end = start.saturating_add(cfg.tail);
            let mut j = i + 1;
            while j < offs.len()
                && offs[j] <= end.saturating_add(cfg.merge_gap)
                && offs[j].saturating_add(cfg.tail) - start <= cfg.max_span
            {
                end = end.max(offs[j].saturating_add(cfg.tail));
                j += 1;
            }
            groups.push((start, end, i, j));
            i = j;
        }
        let mut retry: Vec<(u64, u64)> = Vec::new();
        for chunk in groups.chunks(parallel) {
            let ranges: Vec<(u64, u64)> = chunk
                .iter()
                .map(|g| (self.section_start.saturating_add(g.0), g.1 - g.0))
                .collect();
            let bufs = self.read_batch(&ranges)?;
            for (g, buf) in chunk.iter().zip(&bufs) {
                for &off in &offs[g.2..g.3] {
                    let pos = (off - g.0) as usize;
                    let Some(sb) = buf.get(pos..pos + 4) else {
                        return fail("feature offset beyond the end of the file");
                    };
                    let size = u32::from_le_bytes([sb[0], sb[1], sb[2], sb[3]]) as usize;
                    if size > FEATURE_MAX_BUFFER_SIZE {
                        return fail("feature larger than the buffer budget");
                    }
                    match buf.get(pos..pos + 4 + size) {
                        Some(b) => {
                            self.load(b)?;
                            f(off, &self.fbs)?;
                        }
                        None => retry.push((off, 4 + size as u64)),
                    }
                }
            }
        }
        for chunk in retry.chunks(parallel) {
            let ranges: Vec<(u64, u64)> = chunk
                .iter()
                .map(|&(o, l)| (self.section_start.saturating_add(o), l))
                .collect();
            let bufs = self.read_batch(&ranges)?;
            for (&(off, len), buf) in chunk.iter().zip(&bufs) {
                if buf.len() as u64 != len {
                    return fail("feature runs past the end of the file");
                }
                self.load(buf)?;
                f(off, &self.fbs)?;
            }
        }
        Ok(())
    }
}
