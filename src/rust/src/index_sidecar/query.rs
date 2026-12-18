//! Select the features that satisfy several conditions, using the indexes of a sidecar.
//!
//! See [`select`]. This is the Rust counterpart of the `where` option of the TypeScript reader.

use super::codec::{
    KeyKind, KeyValue, case_fold, cmp_keys, fail, key_from_query, key_from_raw, scan_properties,
    within_bounds,
};
use super::reader::{Bound, ListHandle, RangeFeatureFetcher, SidecarReader, intersect};
use super::tree::RangeRead;
use crate::error::Result;
use crate::header_generated::{ColumnType, size_prefixed_root_as_header};
use crate::properties_reader::FgbFeature;
use std::cmp::Ordering;

/// Lists with at most this many offsets (or the limit, if that is more) are read in full: they
/// take a few KB, and the features they can lead to cost more to read than the list.
const SMALL_SET: u64 = 1000;
// Measured with the TypeScript reader against a local server: from 1000 to 100,000 single queries
// moved from 46% faster to 73% slower (a larger value helped the case where conditions never meet,
// and hurt queries with a small first list), and from 100 to 1000 nothing changed, so 1000 stays.
/// Posting lists read together when intersecting.
const LIST_BATCH: usize = 4;
/// What reading one candidate feature costs, in bytes of index that could be read instead. It
/// decides when to stop checking features of the shortest list and read the lists in full: after
/// as many candidates as the lists cost.
///
/// Measured with the TypeScript reader, which makes the same choices, against a local server that
/// adds 10 to 150 ms and limits the rate per request, with 8 requests at once, on 5.4M buildings
/// and 0.86M names: only the case where the conditions never meet is sensitive to it, and 32 KiB
/// makes that case 40% faster than 8 KiB, the same from 64 KiB, with no cost to the other queries.
/// At 128 KiB a query with a selective second condition became 2.7 times slower, since it reads
/// the lists too late.
const CANDIDATE_COST_BYTES: u64 = 32768;

/// What a condition asks of a column.
#[derive(Clone, Debug)]
pub enum Op<'a> {
    /// The column equals the value. Needs a B-tree index on the column.
    Eq(KeyValue<'a>),
    /// The column is within the bounds. Needs a B-tree index on the column.
    Range {
        lower: Bound<KeyValue<'a>>,
        upper: Bound<KeyValue<'a>>,
    },
    /// A String column contains the text. Needs a trigram index on the column. Without
    /// `case_sensitive` the comparison ignores case by Unicode simple case folding.
    Contains {
        pattern: &'a str,
        case_sensitive: bool,
    },
}

/// A condition on one column. All conditions given to [`select`] must hold.
#[derive(Clone, Debug)]
pub struct Condition<'a> {
    pub column: &'a str,
    pub op: Op<'a>,
}

impl<'a> Condition<'a> {
    pub fn eq(column: &'a str, value: KeyValue<'a>) -> Self {
        Self {
            column,
            op: Op::Eq(value),
        }
    }

    pub fn range(column: &'a str, lower: Bound<KeyValue<'a>>, upper: Bound<KeyValue<'a>>) -> Self {
        Self {
            column,
            op: Op::Range { lower, upper },
        }
    }

    /// Substring search that ignores case.
    pub fn contains(column: &'a str, pattern: &'a str) -> Self {
        Self {
            column,
            op: Op::Contains {
                pattern,
                case_sensitive: false,
            },
        }
    }

    /// Substring search that compares exactly. The trigram index still narrows the features.
    pub fn contains_case_sensitive(column: &'a str, pattern: &'a str) -> Self {
        Self {
            column,
            op: Op::Contains {
                pattern,
                case_sensitive: true,
            },
        }
    }

    /// A pattern of exactly 3 code points has one trigram, and a feature has that trigram if and
    /// only if its case folded value contains the case folded pattern. The index then lists the
    /// matches themselves, not candidates, unless the comparison is case sensitive, so a limit can
    /// be applied to the list.
    fn is_exact_trigram(&self) -> bool {
        match &self.op {
            Op::Contains {
                pattern,
                case_sensitive: false,
            } => case_fold(pattern).chars().count() == 3,
            _ => false,
        }
    }
}

/// One condition as a test of the raw bytes of the value of a column in a feature.
enum TestKind {
    Eq {
        kind: KeyKind,
        want: Vec<u8>,
    },
    Range {
        kind: KeyKind,
        lo: Bound<Vec<u8>>,
        hi: Bound<Vec<u8>>,
    },
    Contains {
        pattern: String,
        case_sensitive: bool,
    },
}

struct Test {
    column: usize,
    kind: TestKind,
}

impl Test {
    fn run(&self, raw: &[u8]) -> Result<bool> {
        Ok(match &self.kind {
            TestKind::Eq { kind, want } => {
                cmp_keys(*kind, &key_from_raw(*kind, raw)?, want) == Ordering::Equal
            }
            TestKind::Range { kind, lo, hi } => {
                within_bounds(*kind, &key_from_raw(*kind, raw)?, lo, hi)
            }
            TestKind::Contains {
                pattern,
                case_sensitive,
            } => {
                let Ok(text) = std::str::from_utf8(raw) else {
                    return fail("String value is not UTF-8");
                };
                if *case_sensitive {
                    text.contains(pattern.as_str())
                } else {
                    case_fold(text).contains(pattern.as_str())
                }
            }
        })
    }
}

/// A check of conditions on a feature. It builds the key of the value found in the feature the way
/// the writer built the key of the index and compares it with the index's own comparison code,
/// so `-0`, NaN, DateTime instants and 64 bit integers agree with the index. A feature without a
/// value for a column fails the condition on it, as it is in no index.
struct Check {
    types: Vec<ColumnType>,
    tests: Vec<Test>,
}

impl Check {
    fn new<S: RangeRead, D: RangeRead>(
        sidecar: &SidecarReader<S>,
        data: &RangeFeatureFetcher<D>,
        conds: &[Condition],
        query: &Query,
    ) -> Result<Self> {
        let head = data.header_bytes();
        let header = size_prefixed_root_as_header(&head[8..])?;
        let columns = header.columns();
        let types: Vec<ColumnType> = columns
            .map(|c| c.iter().map(|c| c.type_()).collect())
            .unwrap_or_default();
        let mut tests = Vec::new();
        for c in conds {
            let Some(column) =
                columns.and_then(|cols| (0..cols.len()).find(|&i| cols.get(i).name() == c.column))
            else {
                return fail(format!("the data file has no column {:?}", c.column));
            };
            // A column that only a composite index covers has no index of its own: its key kind
            // comes from the type in the header, which is what the index was built from.
            let kind_of = || match sidecar.key_kind(c.column) {
                Err(e) if !query.covers(c) => Err(e),
                Err(_) => KeyKind::for_column(types[column]).map_or_else(
                    || fail(format!("column {:?} has an unsupported type", c.column)),
                    Ok,
                ),
                ok => ok,
            };
            let kind = match &c.op {
                Op::Eq(v) => {
                    let kind = kind_of()?;
                    TestKind::Eq {
                        kind,
                        want: key_from_query(kind, *v)?,
                    }
                }
                Op::Range { lower, upper } => {
                    let kind = kind_of()?;
                    TestKind::Range {
                        kind,
                        lo: bound_key(kind, lower)?,
                        hi: bound_key(kind, upper)?,
                    }
                }
                Op::Contains {
                    pattern,
                    case_sensitive,
                } => TestKind::Contains {
                    pattern: if *case_sensitive {
                        (*pattern).to_string()
                    } else {
                        case_fold(pattern)
                    },
                    case_sensitive: *case_sensitive,
                },
            };
            tests.push(Test { column, kind });
        }
        Ok(Self { types, tests })
    }

    fn matches(&self, feature: &FgbFeature) -> Result<bool> {
        if self.tests.is_empty() {
            return Ok(true);
        }
        let fbs = feature.fbs_feature();
        let Some(props) = fbs.properties() else {
            return Ok(false);
        };
        // The first value of a column counts, and each test runs once.
        let mut results: Vec<Option<bool>> = vec![None; self.tests.len()];
        scan_properties(&self.types, props.bytes(), |idx, raw| {
            for (t, r) in self.tests.iter().zip(results.iter_mut()) {
                if t.column == idx && r.is_none() {
                    *r = Some(t.run(raw)?);
                }
            }
            Ok(())
        })?;
        Ok(results.iter().all(|r| *r == Some(true)))
    }
}

fn bound_key(kind: KeyKind, b: &Bound<KeyValue>) -> Result<Bound<Vec<u8>>> {
    Ok(match b {
        Bound::Included(v) => Bound::Included(key_from_query(kind, *v)?),
        Bound::Excluded(v) => Bound::Excluded(key_from_query(kind, *v)?),
        Bound::Unbounded => Bound::Unbounded,
    })
}

/// Ask the sidecar about all conditions in full, or with `limit` handed to the index if one
/// condition decides the result. `None` if no condition could use an index.
///
/// The limit can be handed to the index only when one condition is the whole query: cutting the
/// sets of several conditions before intersecting them would lose matches. A substring that needs
/// checking cannot be cut either, since some of its candidates are not matches.
fn evaluate<S: RangeRead>(
    sidecar: &mut SidecarReader<S>,
    query: &Query,
    limit: usize,
) -> Result<Option<Vec<u64>>> {
    let alone = query.terms() == 1;
    let mut sets: Vec<Vec<u64>> = Vec::new();
    for c in &query.composites {
        sets.push(sidecar.with_limit(if alone { limit } else { usize::MAX }, |s| c.scan(s))?);
    }
    for c in &query.rest {
        let set = match &c.op {
            Op::Eq(v) => Some(
                sidecar.with_limit(if alone { limit } else { usize::MAX }, |s| {
                    s.lookup(c.column, *v)
                })?,
            ),
            Op::Range { lower, upper } => Some(
                sidecar.with_limit(if alone { limit } else { usize::MAX }, |s| {
                    s.range(c.column, *lower, *upper)
                })?,
            ),
            Op::Contains { pattern, .. } => sidecar.with_limit(
                if alone && c.is_exact_trigram() {
                    limit
                } else {
                    usize::MAX
                },
                |s| s.substring(c.column, pattern),
            )?,
        };
        sets.extend(set);
    }
    if sets.is_empty() {
        return Ok(None);
    }
    sets.sort_by_key(Vec::len);
    let mut it = sets.into_iter();
    let first = it.next().unwrap_or_default();
    Ok(Some(it.fold(first, |acc, s| intersect(&acc, &s))))
}

/// The offsets to read, as successive ascending parts: the first of about `first` offsets, then
/// parts that double the total, until there are no more. The caller stops asking once it has
/// enough matches, and what is never asked for is never read.
///
/// With a driver only a prefix of its list is read, as far as is asked for. If that is more than
/// about what reading all the lists would cost, which happens when the conditions together match
/// much less than each does, it switches to reading all the lists in full and continues with the
/// offsets after those already seen: the features before them were all checked, so nothing is
/// lost.
struct Chunks {
    size: usize,
    state: ChunkState,
}

enum ChunkState {
    /// Offsets known in full, handed out in growing parts.
    Offsets {
        list: Vec<u64>,
        at: usize,
    },
    /// The shortest list, read as a prefix that grows.
    Driver {
        list: ListHandle,
        /// Candidates to check before the lists are read in full instead.
        budget: u64,
        done: u64,
        last: Option<u64>,
    },
    Finished,
}

impl Chunks {
    fn offsets(list: Vec<u64>, first: usize) -> Self {
        Self {
            size: first,
            state: ChunkState::Offsets { list, at: 0 },
        }
    }

    fn next<S: RangeRead>(
        &mut self,
        sidecar: &mut SidecarReader<S>,
        query: &Query,
    ) -> Result<Option<Vec<u64>>> {
        loop {
            match &mut self.state {
                ChunkState::Finished => return Ok(None),
                ChunkState::Offsets { list, at } => {
                    if *at >= list.len() {
                        self.state = ChunkState::Finished;
                        continue;
                    }
                    let end = at.saturating_add(self.size).min(list.len());
                    let part = list[*at..end].to_vec();
                    *at = end;
                    self.size = self.size.saturating_mul(2);
                    return Ok(Some(part));
                }
                ChunkState::Driver {
                    list,
                    budget,
                    done,
                    last,
                } => {
                    if *done >= list.count {
                        self.state = ChunkState::Finished;
                        continue;
                    }
                    if *done >= *budget {
                        let after = *last;
                        let rest: Vec<u64> = evaluate(sidecar, query, usize::MAX)?
                            .unwrap_or_default()
                            .into_iter()
                            .filter(|o| after.is_none_or(|l| *o > l))
                            .collect();
                        self.state = ChunkState::Offsets { list: rest, at: 0 };
                        continue;
                    }
                    let wanted = (self.size as u64).min(list.count);
                    let prefix = sidecar.take_lists(&[(&*list, wanted)])?.remove(0);
                    let part: Vec<u64> = prefix.iter().skip(*done as usize).copied().collect();
                    let short = (prefix.len() as u64) < wanted;
                    *done = prefix.len() as u64;
                    self.size = self.size.saturating_mul(2);
                    if let Some(l) = part.last() {
                        *last = Some(*l);
                    }
                    if short {
                        self.state = ChunkState::Finished;
                    }
                    if !part.is_empty() {
                        return Ok(Some(part));
                    }
                }
            }
        }
    }
}

/// Conditions that a composite B-tree answers together: equality on its first `eq.len()` columns
/// and, if `range` is given, a range on the column after them.
struct CompositeUse<'a> {
    /// All the columns of the index.
    index: Vec<String>,
    eq: Vec<KeyValue<'a>>,
    range: Option<(Bound<KeyValue<'a>>, Bound<KeyValue<'a>>)>,
    /// Indexes into the conditions that it answers.
    covered: Vec<usize>,
}

impl CompositeUse<'_> {
    fn columns(&self) -> Vec<&str> {
        self.index.iter().map(String::as_str).collect()
    }

    /// One value for every column: a single key, which has a posting list to start from.
    fn is_point(&self) -> bool {
        self.range.is_none() && self.eq.len() == self.index.len()
    }

    fn scan<S: RangeRead>(&self, sidecar: &mut SidecarReader<S>) -> Result<Vec<u64>> {
        sidecar.composite_scan(&self.columns(), &self.eq, self.range)
    }
}

/// The conditions of a query, split into what one composite index answers and the rest, which
/// use the indexes of single columns.
struct Query<'a> {
    composites: Vec<CompositeUse<'a>>,
    rest: Vec<Condition<'a>>,
    /// Columns of the conditions the composite index answers.
    covered_columns: Vec<&'a str>,
}

impl<'a> Query<'a> {
    /// Choose composite indexes greedily: the one that answers the most of the conditions that are
    /// left, as long as it answers at least two, or one that has no single column index to use
    /// instead. What no composite index answers uses the indexes of single columns.
    fn new<S: RangeRead>(sidecar: &SidecarReader<S>, conds: &[Condition<'a>]) -> Self {
        let mut left: Vec<usize> = (0..conds.len()).collect();
        let mut composites: Vec<CompositeUse<'a>> = Vec::new();
        while let Some(best) = Self::best(sidecar, conds, &left) {
            left.retain(|i| !best.covered.contains(i));
            composites.push(best);
        }
        let rest = left.iter().map(|&i| conds[i].clone()).collect();
        let covered_columns = composites
            .iter()
            .flat_map(|c| c.covered.iter().map(|&i| conds[i].column))
            .collect();
        Self {
            composites,
            rest,
            covered_columns,
        }
    }

    /// The composite index that answers the most of the conditions `left`, if any is worth using.
    fn best<S: RangeRead>(
        sidecar: &SidecarReader<S>,
        conds: &[Condition<'a>],
        left: &[usize],
    ) -> Option<CompositeUse<'a>> {
        let mut best: Option<CompositeUse<'a>> = None;
        for index in sidecar.composite_btrees() {
            // Equality conditions on the first columns, as many as there are.
            let mut eq = Vec::new();
            let mut covered = Vec::new();
            for column in &index {
                let found = left.iter().find_map(|&i| match &conds[i].op {
                    Op::Eq(v) if conds[i].column == column => Some((i, *v)),
                    _ => None,
                });
                let Some((i, v)) = found else { break };
                eq.push(v);
                covered.push(i);
            }
            // A range on the next column, which can be the first.
            let mut range = None;
            if let Some(column) = index.get(eq.len()) {
                let found = left.iter().find_map(|&i| match &conds[i].op {
                    Op::Range { lower, upper } if conds[i].column == column => {
                        Some((i, (*lower, *upper)))
                    }
                    _ => None,
                });
                if let Some((i, r)) = found {
                    range = Some(r);
                    covered.push(i);
                }
            }
            if covered.is_empty() {
                continue;
            }
            // One condition is only worth a composite scan if no single column index serves it.
            if covered.len() == 1 && sidecar.has_btree(conds[covered[0]].column) {
                continue;
            }
            if best
                .as_ref()
                .is_none_or(|b| covered.len() > b.covered.len())
            {
                best = Some(CompositeUse {
                    index,
                    eq,
                    range,
                    covered,
                });
            }
        }
        best
    }

    /// Number of lookups: each composite index counts as one.
    fn terms(&self) -> usize {
        self.rest.len() + self.composites.len()
    }

    /// True if a composite index answers this condition, so it needs no index of its own.
    fn covers(&self, c: &Condition) -> bool {
        self.covered_columns.contains(&c.column)
    }
}

/// How the candidates are found.
enum Plan {
    /// These offsets, ascending: the answer, or a superset of it that is checked on the features.
    Offsets(Vec<u64>),
    /// Read from the start of this list as far as is needed.
    Driver { list: ListHandle, list_bytes: u64 },
}

/// A plan for several conditions with a limit, or `None` if no condition has a list to start from.
fn plan<S: RangeRead>(
    sidecar: &mut SidecarReader<S>,
    query: &Query,
    limit: usize,
) -> Result<Option<Plan>> {
    let small = SMALL_SET.max(limit as u64);
    // A list or a set for each condition that has one. A range has no list to read from the
    // start, since its offsets are ordered by key; it counts if all of it is small. A pattern that
    // is too short and a long range are only checked.
    let mut handles: Vec<ListHandle> = Vec::new();
    let mut sets: Vec<Vec<u64>> = Vec::new();
    for c in &query.composites {
        if c.is_point() {
            handles.push(sidecar.composite_eq_list(&c.columns(), &c.eq)?);
        } else {
            // Like a range: its offsets are ordered by key, so it counts if all of it is small.
            let cap = usize::try_from(small).unwrap_or(usize::MAX);
            let set = sidecar.with_limit(cap, |s| c.scan(s))?;
            if set.len() as u64 <= small {
                sets.push(set);
            }
        }
    }
    for c in &query.rest {
        match &c.op {
            Op::Eq(v) => handles.push(sidecar.eq_list(c.column, *v)?),
            Op::Contains { pattern, .. } => {
                if let Some(h) = sidecar.trigram_list(c.column, pattern)? {
                    handles.push(h);
                }
            }
            Op::Range { lower, upper } => {
                let cap = usize::try_from(small).unwrap_or(usize::MAX);
                let set = sidecar.with_limit(cap, |s| s.range(c.column, *lower, *upper))?;
                if set.len() as u64 <= small {
                    sets.push(set);
                }
            }
        }
    }
    if handles.is_empty() && sets.is_empty() {
        return Ok(None);
    }
    handles.sort_by_key(|h| h.count);
    let list_bytes: u64 = handles.iter().map(|h| h.list_bytes).sum();

    let mut base: Option<Vec<u64>> = None;
    if !sets.is_empty() {
        sets.sort_by_key(Vec::len);
        let mut it = sets.into_iter();
        let first = it.next().unwrap_or_default();
        base = Some(it.fold(first, |acc, s| intersect(&acc, &s)));
    }
    let mut next = 0;
    if base.is_none() && handles.first().is_some_and(|h| h.count <= small) {
        base = Some(
            sidecar
                .take_lists(&[(&handles[0], handles[0].count)])?
                .remove(0),
        );
        next = 1;
    }
    let Some(mut base) = base else {
        let list = handles.swap_remove(0);
        return Ok(Some(Plan::Driver { list, list_bytes }));
    };
    // Read a further list only if that costs less than the features it can remove.
    while next < handles.len() && !base.is_empty() {
        let afford = (base.len() as u64).saturating_mul(CANDIDATE_COST_BYTES);
        let mut end = next;
        while end < handles.len() && end - next < LIST_BATCH && handles[end].list_bytes <= afford {
            end += 1;
        }
        if end == next {
            break;
        }
        let wanted: Vec<(&ListHandle, u64)> =
            handles[next..end].iter().map(|h| (h, h.count)).collect();
        for list in sidecar.take_lists(&wanted)? {
            base = intersect(&base, &list);
        }
        next = end;
    }
    Ok(Some(Plan::Offsets(base)))
}

/// A feature read from the data file, kept to be returned in order.
struct Kept {
    offset: u64,
    bytes: Vec<u8>,
}

/// Call `f(offset, feature)` for the features that satisfy all `conditions`, using the indexes of
/// `sidecar` so that only the index pages and the features that are needed are read. Returns
/// `true` if more than `limit` features matched, so that the result is incomplete.
///
/// At most `limit` features are returned, [`DEFAULT_LIMIT`](super::DEFAULT_LIMIT) (100) being the default of the
/// readers of this crate and `usize::MAX` meaning no limit. A very common value or a very short
/// substring would otherwise select most of the file, and reading it costs about as much as
/// reading the whole file. The offset is relative to the feature section, as in
/// [`RangeFeatureFetcher::get`].
///
/// With a limit the features come in ascending offset order, and a cut result holds the first
/// matches in that order, with one exception: if the only condition is a range, or the conditions
/// are all answered by one composite index, the index is read only as far as the smallest keys, and
/// the result holds `limit` of the `limit + 1` matches with the smallest keys, still in ascending
/// offset order. Without a limit the
/// features come as they are read, which is ascending except for features that needed a second
/// request.
///
/// With several conditions and a limit the posting lists are not all read in full, which for a few
/// common values would mean megabytes. Lists of up to 1000 offsets (or `limit`) are read and
/// intersected. Otherwise the shortest list of an equality or substring condition is read from
/// its start in growing parts and the other conditions are checked on the features that are
/// fetched. If that needs more features than reading the lists would cost, the lists are read in
/// full. The result is the same either way. A range is only used if all of it is small, because
/// its list is ordered by key, not by position in the file.
///
/// A substring pattern of fewer than 3 characters cannot use a trigram index. It is checked on the
/// features, which needs another condition to narrow them.
///
/// # Errors
/// If there are no conditions, `limit` is 0, a column has no index of the kind the condition
/// needs, a value does not fit the type of its column, or no condition can use an index.
pub fn select<S: RangeRead, D: RangeRead>(
    sidecar: &mut SidecarReader<S>,
    data: &mut RangeFeatureFetcher<D>,
    conditions: &[Condition],
    limit: usize,
    mut f: impl FnMut(u64, &FgbFeature) -> Result<()>,
) -> Result<bool> {
    if conditions.is_empty() {
        return fail("no conditions given");
    }
    if limit == 0 {
        return fail("the limit must be at least 1");
    }
    let query = Query::new(sidecar, conditions);
    let check = Check::new(sidecar, data, conditions, &query)?;
    let no_index = || {
        fail(
            "the conditions cannot use the index: a substring pattern needs at least 3 characters, \
             or another condition to narrow the features first",
        )
    };

    if limit == usize::MAX {
        let Some(offsets) = evaluate(sidecar, &query, usize::MAX)? else {
            return no_index();
        };
        data.get_many(&offsets, |offset, feature| {
            if check.matches(feature)? {
                f(offset, feature)?;
            }
            Ok(())
        })?;
        return Ok(false);
    }

    let planned = if query.terms() > 1 {
        plan(sidecar, &query, limit)?
    } else {
        None
    };
    let first = limit.saturating_add(1);
    let mut chunks = match planned {
        Some(Plan::Offsets(list)) => Chunks::offsets(list, first),
        Some(Plan::Driver { list, list_bytes }) => Chunks {
            size: first,
            state: ChunkState::Driver {
                budget: (4 * first as u64).max(list_bytes / CANDIDATE_COST_BYTES),
                list,
                done: 0,
                last: None,
            },
        },
        None => match evaluate(sidecar, &query, limit)? {
            Some(list) => Chunks::offsets(list, first),
            None => return no_index(),
        },
    };

    // Read the candidates in file order in growing parts until there are more matches than the
    // limit, so that the first `limit` matches are the same however the requests interleave.
    let mut matches: Vec<Kept> = Vec::new();
    while let Some(part) = chunks.next(sidecar, &query)? {
        let mut found: Vec<Kept> = Vec::new();
        data.get_many(&part, |offset, feature| {
            if check.matches(feature)? {
                found.push(Kept {
                    offset,
                    bytes: feature.feature_buf.clone(),
                });
            }
            Ok(())
        })?;
        found.sort_by_key(|k| k.offset);
        matches.extend(found);
        if matches.len() > limit {
            break;
        }
    }
    let truncated = matches.len() > limit;
    for k in matches.into_iter().take(limit) {
        let feature = data.feature_from(k.bytes);
        f(k.offset, &feature)?;
    }
    Ok(truncated)
}

/// Parse conditions written as `OP:COLUMN=VALUE`, for command line tools. The value is read as the
/// type of the column in the data file header `header` (as returned by [`read_header`]).
///
/// `OP` is `eq`, `gt`, `gte`, `lt`, `lte`, `contains` (ignores case) or `contains-cs` (compares
/// exactly). One `gt` or `gte` and one `lt` or `lte` on the same column make one range. Integers
/// are decimal, floats accept `nan` and `inf`, booleans are `true` or `false`, and a DateTime is an
/// RFC 3339 string. Text values are taken as they are, so they can contain `=`.
///
/// [`read_header`]: super::read_header
pub fn parse_conditions<'a>(header: &[u8], specs: &'a [String]) -> Result<Vec<Condition<'a>>> {
    let head = header
        .get(8..)
        .ok_or_else(|| crate::Error::IndexSidecar("truncated header".into()))?;
    let header = size_prefixed_root_as_header(head)?;
    let columns = header.columns();
    let type_of = |name: &str| -> Result<ColumnType> {
        match columns.and_then(|cols| {
            (0..cols.len())
                .find(|&i| cols.get(i).name() == name)
                .map(|i| cols.get(i).type_())
        }) {
            Some(t) => Ok(t),
            None => fail(format!("the data file has no column {name:?}")),
        }
    };
    let mut out: Vec<Condition<'a>> = Vec::new();
    // Index in `out` of the range of a column, so that its bounds are combined.
    let mut ranges: Vec<(&'a str, usize)> = Vec::new();
    for spec in specs {
        let Some((op, rest)) = spec.split_once(':') else {
            return fail(format!(
                "condition {spec:?} must be OP:COLUMN=VALUE, with OP one of eq, gt, gte, lt, lte, contains, contains-cs"
            ));
        };
        let Some((column, text)) = rest.split_once('=') else {
            return fail(format!("condition {spec:?} must be OP:COLUMN=VALUE"));
        };
        match op {
            "contains" => out.push(Condition::contains(column, text)),
            "contains-cs" => out.push(Condition::contains_case_sensitive(column, text)),
            "eq" => out.push(Condition::eq(column, parse_value(type_of(column)?, text)?)),
            "gt" | "gte" | "lt" | "lte" => {
                let v = parse_value(type_of(column)?, text)?;
                let bound = if op.ends_with('e') {
                    Bound::Included(v)
                } else {
                    Bound::Excluded(v)
                };
                let lower_side = op.starts_with('g');
                let slot = match ranges.iter().find(|(c, _)| *c == column) {
                    Some(r) => r.1,
                    None => {
                        out.push(Condition::range(column, Bound::Unbounded, Bound::Unbounded));
                        ranges.push((column, out.len() - 1));
                        out.len() - 1
                    }
                };
                let Op::Range { lower, upper } = &mut out[slot].op else {
                    return fail("internal error: not a range");
                };
                let side = if lower_side { lower } else { upper };
                if !matches!(side, Bound::Unbounded) {
                    let which = if lower_side { "lower" } else { "upper" };
                    return fail(format!("{column:?} has two {which} bounds"));
                }
                *side = bound;
            }
            _ => {
                return fail(format!(
                    "unknown operator {op:?} in {spec:?}, use eq, gt, gte, lt, lte, contains or contains-cs"
                ));
            }
        }
    }
    Ok(out)
}

/// Read `text` as a value of a column of type `t`.
fn parse_value(t: ColumnType, text: &str) -> Result<KeyValue<'_>> {
    let bad = |what: &str| fail(format!("cannot read {text:?} as {what}"));
    Ok(match t {
        ColumnType::Byte | ColumnType::Short | ColumnType::Int | ColumnType::Long => {
            match text.parse::<i64>() {
                Ok(v) => KeyValue::Int(v),
                Err(_) => return bad("an integer"),
            }
        }
        ColumnType::UByte | ColumnType::UShort | ColumnType::UInt | ColumnType::ULong => {
            match text.parse::<u64>() {
                Ok(v) => KeyValue::UInt(v),
                Err(_) => return bad("an unsigned integer"),
            }
        }
        ColumnType::Float | ColumnType::Double => match text.parse::<f64>() {
            Ok(v) => KeyValue::Float(v),
            Err(_) => return bad("a number"),
        },
        ColumnType::Bool => match text {
            "true" => KeyValue::Bool(true),
            "false" => KeyValue::Bool(false),
            _ => return bad("true or false"),
        },
        ColumnType::String => KeyValue::Str(text),
        ColumnType::DateTime => KeyValue::DateTime(text),
        _ => {
            return fail(
                "this column type cannot be compared: only numbers, booleans, strings and DateTime have an index",
            );
        }
    })
}
