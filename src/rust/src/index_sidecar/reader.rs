use super::MAGIC;
use super::codec::{KeyKind, KeyValue, case_fold, cmp_keys, fail, key_from_query, trigrams};
use super::index_generated::{IndexType, Normalization, size_prefixed_root_as_directory};
use super::tree::{
    ChildEntry, LeafEntry, Loc, MAX_READ, RangeRead, decode_list, last_le, parse_internal,
    parse_leaf,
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
/// Internal pages are kept in memory when they take at most this many bytes.
const UPPER_CACHE_MAX: u64 = 4 * 1024 * 1024;
/// Posting lists fetched per round after the rarest one.
const LIST_BATCH: usize = 4;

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
    column: String,
    kind: KeyKind,
    offset: u64,
    length: u64,
    root_offset: u64,
    root_length: u64,
    height: u8,
}

/// Relative costs used to decide between using an index and scanning the data file. All costs
/// are in bytes: reading a byte costs 1, and each round of requests adds `request_bytes`, the
/// amount of data that could have been transferred in the time a request takes. Up to
/// `parallel` requests of a batch are in flight at once and share one round.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CostModel {
    pub request_bytes: f64,
    /// Requests issued at the same time by the source, at least 1.
    pub parallel: usize,
}

impl CostModel {
    /// A remote file: a request costs as much as reading 64 KiB, 8 requests run at once.
    pub const REMOTE: CostModel = CostModel {
        request_bytes: 65_536.0,
        parallel: 8,
    };
    /// A local file: a request costs as much as reading 512 bytes.
    pub const LOCAL: CostModel = CostModel {
        request_bytes: 512.0,
        parallel: 1,
    };
    /// Requests cost nothing, so only bytes count.
    pub const FREE: CostModel = CostModel {
        request_bytes: 0.0,
        parallel: 1,
    };

    /// Features closer together than this many bytes are read with one request: the extra
    /// bytes cost less than a request.
    pub fn merge_gap(&self) -> u64 {
        (self.request_bytes / self.parallel.max(1) as f64) as u64
    }
}

impl Default for CostModel {
    fn default() -> Self {
        CostModel::REMOTE
    }
}

/// What is known about a substring query before any posting list is fetched.
///
/// The lists of the trigrams of one pattern are strongly correlated (the trigrams of a word
/// occur together), so their sizes bound the number of candidates but cannot predict it: the
/// rarest list can be many times longer than the final intersection. The decision between the
/// index and a scan is therefore made by [`SidecarReader::substring`] from the real candidate
/// count.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SubstringPlan {
    /// The pattern has fewer than 3 code points, so the trigram index cannot be used.
    TooShort,
    /// A trigram of the pattern is not in the index: no feature can match.
    NoMatch,
    /// The index can answer the query.
    Lookup {
        /// Upper bound of the candidates: the count of the rarest trigram.
        max_candidates: u64,
        /// Bytes of the rarest posting list, which is always fetched.
        first_list_bytes: u64,
    },
}

pub struct SidecarReader<R: RangeRead> {
    src: R,
    prefix: Vec<u8>,
    upper: Vec<Option<Vec<u8>>>,
    blob_start: u64,
    indexes: Vec<Idx>,
    stats: Stats,
    features: u64,
    avg_feature: f64,
    costs: CostModel,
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
    /// [`RangeFeatureFetcher::header_bytes`]. It gives the column types. `data_size` is the
    /// size of the whole data file in bytes, which the planner uses to estimate the size of a
    /// feature; for HTTP it is the total in the `Content-Range` header.
    ///
    /// The sidecar cannot be checked against the data file: keeping the two files in step is
    /// up to the caller. Indexes of unknown kinds are skipped.
    pub fn open(mut src: R, header: &[u8], data_size: u64) -> Result<Self> {
        let head = header_prefix(header)?;
        let header = size_prefixed_root_as_header(&head[8..])?;
        let features = header.features_count();
        let node = header.index_node_size();
        let rtree = if node > 0 && features > 0 {
            crate::packed_r_tree::PackedRTree::index_size(features as usize, node) as u64
        } else {
            0
        };
        let feature_bytes = data_size.saturating_sub(head.len() as u64 + rtree);
        let avg_feature = feature_bytes
            .checked_div(features)
            .map_or(1.0, |b| b.max(1) as f64);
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
                || i.upper_length() > i.length()
                || (i.height() == 0) != (i.length() == 0)
            {
                return fail("index root outside the index blob");
            }
            indexes.push(Idx {
                pos: indexes.len(),
                upper_length: i.upper_length(),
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
        let upper = vec![None; indexes.len()];
        Ok(Self {
            src,
            prefix,
            upper,
            blob_start: 12 + dsize,
            indexes,
            stats,
            features,
            avg_feature,
            costs: CostModel::default(),
        })
    }

    /// Set the costs used by the planner. The default is [`CostModel::REMOTE`].
    pub fn set_cost_model(&mut self, costs: CostModel) {
        self.costs = costs;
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
        let cacheable = idx.upper_length > 0 && idx.upper_length <= UPPER_CACHE_MAX;
        let inside = |o: u64, l: u64| o.checked_add(l).is_some_and(|e| e <= idx.upper_length);
        if cacheable && self.upper[idx.pos].is_none() && pages.iter().any(|&(o, l)| inside(o, l)) {
            let u = self.read(idx.offset, idx.upper_length)?;
            self.upper[idx.pos] = Some(u);
        }
        let mut out = vec![Vec::new(); pages.len()];
        let mut fetch = Vec::new();
        let mut slot = Vec::new();
        for (i, &(o, l)) in pages.iter().enumerate() {
            match &self.upper[idx.pos] {
                Some(u) if inside(o, l) => out[i] = u[o as usize..(o + l) as usize].to_vec(),
                _ => {
                    fetch.push((idx.offset.saturating_add(o), l));
                    slot.push(i);
                }
            }
        }
        for (g, i) in self.read_many(&fetch)?.into_iter().zip(slot) {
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
    fn entry_lists(&mut self, idx: &Idx, entries: &[LeafEntry]) -> Result<Vec<Vec<u64>>> {
        let mut out: Vec<Vec<u64>> = vec![Vec::new(); entries.len()];
        let mut ranges = Vec::new();
        let mut slot = Vec::new();
        for (i, e) in entries.iter().enumerate() {
            match e.loc {
                Loc::Inline(o) => out[i] = vec![o],
                Loc::List { offset, length } => {
                    ranges.push((idx.offset.saturating_add(offset), length));
                    slot.push(i);
                }
            }
        }
        for (b, i) in self.read_many(&ranges)?.into_iter().zip(slot) {
            out[i] = decode_list(&b, entries[i].count)?;
        }
        Ok(out)
    }

    /// Feature offsets of all features whose column equals `value`, ascending.
    pub fn lookup(&mut self, column: &str, value: KeyValue) -> Result<Vec<u64>> {
        let Some(idx) = self.find(column, IndexType::BTree) else {
            return fail(format!("no B-tree index on {column:?}"));
        };
        let key = key_from_query(idx.kind, value)?;
        match self.point_entries(&idx, &[key])?.remove(0) {
            Some(e) => Ok(self.entry_lists(&idx, &[e])?.remove(0)),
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
        let page = self.pages(idx, &[(off, len)])?.remove(0);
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
            let span = self.read(idx.offset.saturating_add(sel[0].offset), total)?;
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
                out.extend(decode_list(&buf[a..a + l.1 as usize], l.2)?);
            }
        }
        Ok(())
    }

    /// Bytes requested past the start of a feature, beyond the 4 byte size prefix, so that one
    /// request usually covers the whole feature. A feature that is longer needs a second
    /// request, so the tail is generous when requests are expensive and small when they are
    /// cheap.
    fn tail(&self) -> u64 {
        let cap = self.costs.request_bytes.max(self.avg_feature);
        (2.0 * self.avg_feature).min(cap).clamp(64.0, 65_536.0) as u64
    }

    /// How candidate features should be read, matching the planner's cost estimate.
    pub fn fetch_config(&self) -> FetchConfig {
        FetchConfig {
            merge_gap: self.costs.merge_gap(),
            tail: self.tail(),
            max_span: 4 * 1024 * 1024,
            parallel: self.costs.parallel.max(1),
        }
    }

    /// Estimated cost of reading `c` features spread evenly over the data file with a
    /// [`RangeFeatureFetcher`]. Features closer together than the merge gap share a request,
    /// so the cost approaches that of reading the whole file as `c` grows.
    pub fn estimate_fetch_cost(&self, c: f64) -> f64 {
        if c <= 0.0 {
            return 0.0;
        }
        let n = self.features.max(1) as f64;
        let a = self.avg_feature;
        let tail = self.tail() as f64;
        let gap = self.costs.merge_gap() as f64;
        // Candidates are modelled as random positions in the file, so the distance between the
        // starts of neighbours is exponential with mean `spacing`. Two neighbours share a request
        // when that distance is at most `reach`.
        let spacing = (n * a / c).max(a);
        let reach = gap + tail;
        let split = (-reach / spacing).exp(); // chance that a gap is too large to merge
        let groups = (c * split).max(1.0).min(c);
        let merged = c - groups;
        // Mean of the merged gaps, which are shorter than `reach`.
        let merged_gap = if split < 1.0 {
            (spacing - reach * split / (1.0 - split)).max(a)
        } else {
            a
        };
        let bytes = (merged * merged_gap + groups * tail + c * 4.0).min(n * a + groups * tail);
        let rounds = (groups / self.costs.parallel.max(1) as f64).ceil();
        rounds * self.costs.request_bytes + bytes
    }

    /// Look up the trigrams of a substring pattern, without fetching any posting list, and
    /// report what the index knows: whether the pattern is usable and how many candidates
    /// there can be at most.
    pub fn plan_substring(&mut self, column: &str, pattern: &str) -> Result<SubstringPlan> {
        let Some(idx) = self.find(column, IndexType::Trigram) else {
            return fail(format!("no trigram index on {column:?}"));
        };
        Ok(self.plan_substring_inner(&idx, pattern)?.0)
    }

    fn plan_substring_inner(
        &mut self,
        idx: &Idx,
        pattern: &str,
    ) -> Result<(SubstringPlan, Vec<LeafEntry>)> {
        let folded = case_fold(pattern);
        if folded.chars().count() < 3 {
            return Ok((SubstringPlan::TooShort, Vec::new()));
        }
        let mut entries = Vec::new();
        for found in self.point_entries(idx, &trigrams(&folded))? {
            match found {
                Some(e) => entries.push(e),
                None => return Ok((SubstringPlan::NoMatch, Vec::new())),
            }
        }
        entries.sort_by_key(|e| e.count);
        let plan = SubstringPlan::Lookup {
            max_candidates: entries.first().map_or(0, |e| e.count),
            first_list_bytes: entries.first().map_or(0, list_len),
        };
        Ok((plan, entries))
    }

    /// Candidate feature offsets for a substring query on a String column with a trigram
    /// index, ascending. Candidates must be checked against the real predicate.
    ///
    /// Returns `None` if the index should not be used: the pattern has fewer than 3 code
    /// points, or reading the candidates costs more than scanning the data file (see
    /// [`CostModel`]). A pattern that cannot match returns an empty list.
    ///
    /// All trigrams are looked up together, one batch per tree level. The rarest posting
    /// list is fetched first. Each further list is fetched only if the candidates it is
    /// expected to remove are worth more than the cost of reading it. The decision to scan is
    /// made from the real number of candidates after that.
    pub fn substring(&mut self, column: &str, pattern: &str) -> Result<Option<Vec<u64>>> {
        let Some(idx) = self.find(column, IndexType::Trigram) else {
            return fail(format!("no trigram index on {column:?}"));
        };
        let (plan, entries) = self.plan_substring_inner(&idx, pattern)?;
        match plan {
            SubstringPlan::TooShort => return Ok(None),
            SubstringPlan::NoMatch => return Ok(Some(Vec::new())),
            SubstringPlan::Lookup { .. } => {}
        }
        let n = self.features.max(1) as f64;
        let req = self.costs.request_bytes;
        let scan_cost = n * self.avg_feature + req;
        let mut cand = self.entry_lists(&idx, &entries[..1])?.remove(0);
        let mut next = 1;
        while next < entries.len() && !cand.is_empty() {
            let c = cand.len() as f64;
            let mut end = next;
            while end < entries.len() && end - next < LIST_BATCH {
                let e = &entries[end];
                let after = c * (e.count as f64 / n).min(1.0);
                let saved = self.estimate_fetch_cost(c) - self.estimate_fetch_cost(after);
                let cost = list_len(e) as f64 + if end == next { req } else { 0.0 };
                if saved <= cost {
                    break;
                }
                end += 1;
            }
            if end == next {
                break;
            }
            for list in self.entry_lists(&idx, &entries[next..end])? {
                cand = intersect(&cand, &list);
            }
            next = end;
        }
        if self.estimate_fetch_cost(cand.len() as f64) >= scan_cost {
            return Ok(None);
        }
        Ok(Some(cand))
    }
}

fn list_len(e: &LeafEntry) -> u64 {
    match e.loc {
        Loc::Inline(_) => 0,
        Loc::List { length, .. } => length,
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
