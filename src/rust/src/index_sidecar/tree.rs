//! The static page tree shared by B-tree and trigram indexes (spec section 7).

use super::codec::{KeyKind, cmp_keys, fail, get_varint, put_varint, varint_len};
use crate::error::Result;
use std::cmp::Ordering;

/// Target page size in bytes.
pub(crate) const PAGE_TARGET: usize = 8 * 1024;
/// Upper bound for a single range read, since lengths come from the file.
pub(crate) const MAX_READ: u64 = 64 * 1024 * 1024;

/// Source of byte ranges, for example a local file or HTTP range requests.
pub trait RangeRead {
    fn read_range(&mut self, offset: u64, len: u64) -> Result<Vec<u8>>;
}

impl<T: std::io::Read + std::io::Seek> RangeRead for T {
    fn read_range(&mut self, offset: u64, len: u64) -> Result<Vec<u8>> {
        if len > MAX_READ {
            return fail("range read too large");
        }
        self.seek(std::io::SeekFrom::Start(offset))?;
        let mut buf = vec![0u8; len as usize];
        self.read_exact(&mut buf)?;
        Ok(buf)
    }
}

pub(crate) struct TreeBlob {
    pub bytes: Vec<u8>,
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

struct PageRef {
    first_key: Vec<u8>,
    offset: u64,
    length: u64,
}

/// Group encoded entries into pages: close a page once it reaches the target size and holds
/// at least `min_entries` entries.
fn pack(entries: &[(Vec<u8>, Vec<u8>)], min_entries: usize, out: &mut Vec<u8>) -> Vec<PageRef> {
    let mut refs = Vec::new();
    let mut i = 0;
    while i < entries.len() {
        let start = i;
        let mut size = 4;
        while i < entries.len() {
            size += entries[i].1.len();
            i += 1;
            if size >= PAGE_TARGET && i - start >= min_entries {
                break;
            }
        }
        let offset = out.len() as u64;
        out.extend_from_slice(&((i - start) as u32).to_le_bytes());
        for e in &entries[start..i] {
            out.extend_from_slice(&e.1);
        }
        refs.push(PageRef {
            first_key: entries[start].0.clone(),
            offset,
            length: out.len() as u64 - offset,
        });
    }
    refs
}

fn entry_head(key: &[u8]) -> Vec<u8> {
    let mut e = Vec::new();
    put_varint(&mut e, key.len() as u64);
    e.extend_from_slice(key);
    e
}

/// Build the tree for entries sorted by key, each with ascending feature offsets.
pub(crate) fn build_tree(entries: &[(Vec<u8>, Vec<u64>)]) -> TreeBlob {
    if entries.is_empty() {
        return TreeBlob {
            bytes: Vec::new(),
            root_offset: 0,
            root_length: 0,
            height: 0,
        };
    }
    // Posting lists, in key order, relative to the start of the list section.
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
    // The leaf entries hold absolute list offsets, which depend on the size of the page
    // section: iterate until it is stable (varint widths only grow, so this converges).
    let mut list_start = 0u64;
    loop {
        let mut pages = Vec::new();
        let leaf_entries: Vec<(Vec<u8>, Vec<u8>)> = entries
            .iter()
            .zip(&list_loc)
            .map(|((k, offs), &(rel, len))| {
                let mut e = entry_head(k);
                put_varint(&mut e, offs.len() as u64);
                if offs.len() == 1 {
                    put_varint(&mut e, offs[0]);
                } else {
                    put_varint(&mut e, list_start + rel);
                    put_varint(&mut e, len);
                }
                (k.clone(), e)
            })
            .collect();
        let mut level = pack(&leaf_entries, 1, &mut pages);
        let mut height = 1u8;
        let mut root = (0u64, pages.len() as u64);
        while level.len() > 1 {
            let parents: Vec<(Vec<u8>, Vec<u8>)> = level
                .iter()
                .map(|p| {
                    let mut e = entry_head(&p.first_key);
                    put_varint(&mut e, p.offset);
                    put_varint(&mut e, p.length);
                    (p.first_key.clone(), e)
                })
                .collect();
            level = pack(&parents, 2, &mut pages);
            height += 1;
        }
        if let Some(r) = level.first() {
            root = (r.offset, r.length);
        }
        if pages.len() as u64 == list_start {
            pages.extend_from_slice(&lists);
            return TreeBlob {
                bytes: pages,
                root_offset: root.0,
                root_length: root.1,
                height,
            };
        }
        list_start = pages.len() as u64;
    }
}

pub(crate) enum Loc {
    Inline(u64),
    List { offset: u64, length: u64 },
}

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

#[allow(dead_code)]
pub(crate) fn encoded_entry_len(key_len: usize, rest: usize) -> usize {
    varint_len(key_len as u64) + key_len + rest
}
