//! The static page tree shared by B-tree and trigram indexes (spec section 7).

use super::codec::{KeyKind, cmp_keys, fail, get_varint, put_varint, varint_len};
use crate::error::Result;
use std::cmp::Ordering;
use std::ops::Range;

/// Target page size in bytes.
pub(crate) const PAGE_TARGET: usize = 8 * 1024;
/// Upper bound for a single range read, since lengths come from the file.
pub(crate) const MAX_READ: u64 = 64 * 1024 * 1024;

/// Source of byte ranges, for example a local file or HTTP range requests.
pub trait RangeRead {
    /// Up to `len` bytes starting at `offset`; fewer only if the source ends first.
    fn read_range(&mut self, offset: u64, len: u64) -> Result<Vec<u8>>;

    /// Several ranges that do not depend on each other. Implementations backed by a
    /// network SHOULD issue them concurrently; the default reads them one by one.
    fn read_ranges(&mut self, ranges: &[(u64, u64)]) -> Result<Vec<Vec<u8>>> {
        ranges.iter().map(|&(o, l)| self.read_range(o, l)).collect()
    }
}

impl<T: std::io::Read + std::io::Seek> RangeRead for T {
    fn read_range(&mut self, offset: u64, len: u64) -> Result<Vec<u8>> {
        if len > MAX_READ {
            return fail("range read too large");
        }
        self.seek(std::io::SeekFrom::Start(offset))?;
        let mut buf = Vec::new();
        let mut limited = std::io::Read::take(self, len);
        std::io::Read::read_to_end(&mut limited, &mut buf)?;
        Ok(buf)
    }
}

pub(crate) struct TreeBlob {
    pub bytes: Vec<u8>,
    pub upper_length: u64,
    pub root_offset: u64,
    pub root_length: u64,
    pub height: u8,
}

pub(crate) fn encode_list(offsets: &[u64]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut prev = 0u64;
    for (i, &o) in offsets.iter().enumerate() {
        put_varint(&mut out, if i == 0 { o } else { o - prev });
        prev = o;
    }
    out
}

pub(crate) fn decode_list(buf: &[u8], count: u64) -> Result<Vec<u64>> {
    if count > buf.len() as u64 {
        return fail("posting list count exceeds its length");
    }
    let mut out = Vec::with_capacity(count as usize);
    let mut pos = 0;
    let mut prev = 0u64;
    for i in 0..count {
        let v = get_varint(buf, &mut pos)?;
        if i > 0 && v == 0 {
            return fail("posting list is not strictly ascending");
        }
        prev = if i == 0 {
            v
        } else {
            prev.checked_add(v)
                .ok_or_else(|| crate::Error::IndexSidecar("posting list overflow".into()))?
        };
        out.push(prev);
    }
    if pos != buf.len() {
        return fail("posting list has trailing bytes");
    }
    Ok(out)
}

/// The most bytes a varint of a feature offset takes: offsets are below 2^56 in practice, and
/// this bound is only used to size a read of the start of a long posting list.
pub(crate) const MAX_OFFSET_VARINT: u64 = 10;

/// The first `n` feature offsets of a posting list of `count` offsets, from a buffer that holds
/// at least their bytes. The rest of the list is not checked; if `n` covers the whole list this
/// is [`decode_list`] and checks all of it.
pub(crate) fn decode_list_prefix(buf: &[u8], count: u64, n: u64) -> Result<Vec<u64>> {
    if n >= count {
        return decode_list(buf, count);
    }
    let mut out = Vec::with_capacity(n as usize);
    let mut pos = 0;
    let mut prev = 0u64;
    for i in 0..n {
        let v = get_varint(buf, &mut pos)?;
        if i > 0 && v == 0 {
            return fail("posting list is not strictly ascending");
        }
        prev = if i == 0 {
            v
        } else {
            prev.checked_add(v)
                .ok_or_else(|| crate::Error::IndexSidecar("posting list overflow".into()))?
        };
        out.push(prev);
    }
    Ok(out)
}

fn entry_head(key: &[u8]) -> Vec<u8> {
    let mut e = Vec::new();
    put_varint(&mut e, key.len() as u64);
    e.extend_from_slice(key);
    e
}

fn leaf_entry(key: &[u8], offs: &[u64], list_start: u64, rel: u64, len: u64) -> Vec<u8> {
    let mut e = entry_head(key);
    put_varint(&mut e, offs.len() as u64);
    if offs.len() == 1 {
        put_varint(&mut e, offs[0]);
    } else {
        put_varint(&mut e, list_start + rel);
        put_varint(&mut e, len);
    }
    e
}

/// Group entries of the given encoded sizes into pages: close a page once it reaches the
/// target size and holds at least `min_entries` entries.
fn group(sizes: &[usize], min_entries: usize) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < sizes.len() {
        let start = i;
        let mut size = 4;
        while i < sizes.len() {
            size += sizes[i];
            i += 1;
            if size >= PAGE_TARGET && i - start >= min_entries {
                break;
            }
        }
        out.push(start..i);
    }
    out
}

/// Build the tree for entries sorted by key, each with ascending feature offsets.
///
/// Layout: internal pages from the root down, then leaf pages, then posting lists. Page
/// boundaries are fixed first, then the offsets stored in pages are computed by iterating
/// to a fixed point (sizes only grow with the offsets, so this converges).
pub(crate) fn build_tree(entries: &[(Vec<u8>, Vec<u64>)]) -> TreeBlob {
    if entries.is_empty() {
        return TreeBlob {
            bytes: Vec::new(),
            upper_length: 0,
            root_offset: 0,
            root_length: 0,
            height: 0,
        };
    }
    let mut lists = Vec::new();
    let mut list_loc = Vec::new();
    for (_, offs) in entries {
        if offs.len() > 1 {
            let l = encode_list(offs);
            list_loc.push((lists.len() as u64, l.len() as u64));
            lists.extend_from_slice(&l);
        } else {
            list_loc.push((0, 0));
        }
    }
    // Page boundaries, decided with typical offset widths.
    let proxy = (lists.len() + entries.len() * 16) as u64;
    let leaf_sizes: Vec<usize> = entries
        .iter()
        .zip(&list_loc)
        .map(|((k, o), &(rel, len))| leaf_entry(k, o, proxy, rel, len).len())
        .collect();
    let mut groups = vec![group(&leaf_sizes, 1)];
    let mut firsts: Vec<Vec<&[u8]>> = vec![
        groups[0]
            .iter()
            .map(|g| entries[g.start].0.as_slice())
            .collect(),
    ];
    while groups.last().map_or(0, Vec::len) > 1 {
        let below = firsts.last().cloned().unwrap_or_default();
        let sizes: Vec<usize> = below
            .iter()
            .map(|k| {
                varint_len(k.len() as u64)
                    + k.len()
                    + varint_len(proxy)
                    + varint_len(PAGE_TARGET as u64)
            })
            .collect();
        let g = group(&sizes, 2);
        let f = g.iter().map(|r| below[r.start]).collect();
        groups.push(g);
        firsts.push(f);
    }
    let height = groups.len();
    let mut guess_upper = vec![0usize; height - 1]; // internal level sizes, top down
    let mut guess_leaves = 0usize;
    loop {
        let upper_len: usize = guess_upper.iter().sum();
        let list_start = (upper_len + guess_leaves) as u64;
        let mut leaves = Vec::new();
        let mut child_pos: Vec<(u64, u64)> = Vec::new();
        for g in &groups[0] {
            let off = (upper_len + leaves.len()) as u64;
            leaves.extend_from_slice(&((g.end - g.start) as u32).to_le_bytes());
            for i in g.clone() {
                let (k, o) = &entries[i];
                let (rel, len) = list_loc[i];
                leaves.extend(leaf_entry(k, o, list_start, rel, len));
            }
            child_pos.push((off, (upper_len + leaves.len()) as u64 - off));
        }
        let mut levels: Vec<Vec<u8>> = Vec::new(); // bottom up
        for k in 1..height {
            let start: usize = guess_upper[..height - 1 - k].iter().sum();
            let mut bytes = Vec::new();
            let mut pos = Vec::new();
            for g in &groups[k] {
                let off = (start + bytes.len()) as u64;
                bytes.extend_from_slice(&((g.end - g.start) as u32).to_le_bytes());
                for c in g.clone() {
                    bytes.extend(entry_head(firsts[k - 1][c]));
                    put_varint(&mut bytes, child_pos[c].0);
                    put_varint(&mut bytes, child_pos[c].1);
                }
                pos.push((off, (start + bytes.len()) as u64 - off));
            }
            child_pos = pos;
            levels.push(bytes);
        }
        let actual_upper: Vec<usize> = levels.iter().rev().map(Vec::len).collect();
        if actual_upper == guess_upper && leaves.len() == guess_leaves {
            let mut bytes = Vec::new();
            for l in levels.iter().rev() {
                bytes.extend_from_slice(l);
            }
            bytes.extend_from_slice(&leaves);
            bytes.extend_from_slice(&lists);
            let root = child_pos[0];
            return TreeBlob {
                bytes,
                upper_length: upper_len as u64,
                root_offset: root.0,
                root_length: root.1,
                height: height as u8,
            };
        }
        guess_upper = actual_upper;
        guess_leaves = leaves.len();
    }
}

#[derive(Clone)]
pub(crate) enum Loc {
    Inline(u64),
    List { offset: u64, length: u64 },
}

#[derive(Clone)]
pub(crate) struct LeafEntry {
    pub key: Vec<u8>,
    pub count: u64,
    pub loc: Loc,
}

pub(crate) struct ChildEntry {
    pub key: Vec<u8>,
    pub offset: u64,
    pub length: u64,
}

fn page_header(buf: &[u8]) -> Result<(usize, usize)> {
    let n = buf
        .get(..4)
        .ok_or_else(|| crate::Error::IndexSidecar("truncated page".into()))?;
    let n = u32::from_le_bytes([n[0], n[1], n[2], n[3]]) as usize;
    if n == 0 || n > buf.len() {
        return fail("invalid page entry count");
    }
    Ok((n, 4))
}

fn read_key(buf: &[u8], pos: &mut usize, kind: KeyKind) -> Result<Vec<u8>> {
    let len = get_varint(buf, pos)?;
    let end = (*pos as u64)
        .checked_add(len)
        .filter(|&e| e <= buf.len() as u64);
    let Some(end) = end else {
        return fail("key runs past the page");
    };
    let key = buf[*pos..end as usize].to_vec();
    if !kind.valid_len(key.len()) {
        return fail("key has an invalid length for the column type");
    }
    if kind == KeyKind::Utf8 && std::str::from_utf8(&key).is_err() {
        return fail("key is not UTF-8");
    }
    *pos = end as usize;
    Ok(key)
}

pub(crate) fn parse_internal(buf: &[u8], kind: KeyKind, blob_len: u64) -> Result<Vec<ChildEntry>> {
    let (n, mut pos) = page_header(buf)?;
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let key = read_key(buf, &mut pos, kind)?;
        let offset = get_varint(buf, &mut pos)?;
        let length = get_varint(buf, &mut pos)?;
        if length == 0 || offset.checked_add(length).is_none_or(|e| e > blob_len) {
            return fail("child page outside the index blob");
        }
        out.push(ChildEntry {
            key,
            offset,
            length,
        });
    }
    if pos != buf.len() {
        return fail("trailing bytes in page");
    }
    Ok(out)
}

pub(crate) fn parse_leaf(buf: &[u8], kind: KeyKind, blob_len: u64) -> Result<Vec<LeafEntry>> {
    let (n, mut pos) = page_header(buf)?;
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let key = read_key(buf, &mut pos, kind)?;
        let count = get_varint(buf, &mut pos)?;
        let loc = match count {
            0 => return fail("entry without features"),
            1 => Loc::Inline(get_varint(buf, &mut pos)?),
            _ => {
                let offset = get_varint(buf, &mut pos)?;
                let length = get_varint(buf, &mut pos)?;
                if offset.checked_add(length).is_none_or(|e| e > blob_len) {
                    return fail("posting list outside the index blob");
                }
                Loc::List { offset, length }
            }
        };
        out.push(LeafEntry { key, count, loc });
    }
    if pos != buf.len() {
        return fail("trailing bytes in page");
    }
    Ok(out)
}

/// Index of the last child whose key is not above `key`, if any.
pub(crate) fn last_le(children: &[ChildEntry], kind: KeyKind, key: &[u8]) -> Option<usize> {
    children
        .partition_point(|c| cmp_keys(kind, &c.key, key) != Ordering::Greater)
        .checked_sub(1)
}
