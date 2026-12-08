//! Create and read a [packed Hilbert R-Tree](https://en.wikipedia.org/wiki/Hilbert_R-tree#Packed_Hilbert_R-trees)
//! to enable fast bounding box spatial filtering.

use crate::{Error, Result};

#[cfg(feature = "http")]
use crate::http_range_client::{
    AsyncBufferedHttpRangeClient, AsyncHttpRangeClient, BufferedHttpRangeClient,
};
use byteorder::{LittleEndian, ReadBytesExt, WriteBytesExt};
use std::cmp::min;
use std::collections::VecDeque;
use std::io::{Cursor, Read, Seek, SeekFrom, Write};
use std::ops::Range;

#[derive(Clone, PartialEq, Debug)]
#[repr(C)]
/// R-Tree node
pub struct NodeItem {
    pub min_x: f64,
    pub min_y: f64,
    pub max_x: f64,
    pub max_y: f64,
    /// Byte offset in feature data section
    pub offset: u64,
}

impl NodeItem {
    #[deprecated(
        note = "Use NodeItem::bounds instead if you're only using the node item for bounds checking"
    )]
    pub fn new(min_x: f64, min_y: f64, max_x: f64, max_y: f64) -> NodeItem {
        Self::bounds(min_x, min_y, max_x, max_y)
    }

    pub fn bounds(min_x: f64, min_y: f64, max_x: f64, max_y: f64) -> NodeItem {
        NodeItem {
            min_x,
            min_y,
            max_x,
            max_y,
            offset: 0,
        }
    }

    pub fn create(offset: u64) -> NodeItem {
        NodeItem {
            min_x: f64::INFINITY,
            min_y: f64::INFINITY,
            max_x: f64::NEG_INFINITY,
            max_y: f64::NEG_INFINITY,
            offset,
        }
    }

    pub fn from_reader(mut rdr: impl Read) -> Result<Self> {
        Ok(NodeItem {
            min_x: rdr.read_f64::<LittleEndian>()?,
            min_y: rdr.read_f64::<LittleEndian>()?,
            max_x: rdr.read_f64::<LittleEndian>()?,
            max_y: rdr.read_f64::<LittleEndian>()?,
            offset: rdr.read_u64::<LittleEndian>()?,
        })
    }

    fn from_bytes(raw: &[u8]) -> Result<Self> {
        Self::from_reader(&mut Cursor::new(raw))
    }

    pub fn write<W: Write>(&self, wtr: &mut W) -> std::io::Result<()> {
        wtr.write_f64::<LittleEndian>(self.min_x)?;
        wtr.write_f64::<LittleEndian>(self.min_y)?;
        wtr.write_f64::<LittleEndian>(self.max_x)?;
        wtr.write_f64::<LittleEndian>(self.max_y)?;
        wtr.write_u64::<LittleEndian>(self.offset)?;
        Ok(())
    }

    pub fn width(&self) -> f64 {
        self.max_x - self.min_x
    }

    pub fn height(&self) -> f64 {
        self.max_y - self.min_y
    }

    pub fn sum(mut a: NodeItem, b: &NodeItem) -> NodeItem {
        a.expand(b);
        a
    }

    pub fn expand(&mut self, r: &NodeItem) {
        if r.min_x < self.min_x {
            self.min_x = r.min_x;
        }
        if r.min_y < self.min_y {
            self.min_y = r.min_y;
        }
        if r.max_x > self.max_x {
            self.max_x = r.max_x;
        }
        if r.max_y > self.max_y {
            self.max_y = r.max_y;
        }
    }

    pub fn expand_xy(&mut self, x: f64, y: f64) {
        if x < self.min_x {
            self.min_x = x;
        }
        if y < self.min_y {
            self.min_y = y;
        }
        if x > self.max_x {
            self.max_x = x;
        }
        if y > self.max_y {
            self.max_y = y;
        }
    }

    pub fn intersects(&self, r: &NodeItem) -> bool {
        if self.max_x < r.min_x {
            return false;
        }
        if self.max_y < r.min_y {
            return false;
        }
        if self.min_x > r.max_x {
            return false;
        }
        if self.min_y > r.max_y {
            return false;
        }
        true
    }
}

/// Read `count` node items from `data` and append them to `node_items`.
///
/// `node_items` is reserved speculatively (and possibly below `count`, see
/// [`PackedRTree::MAX_INDEX_PREALLOC_BYTES`]); this loop pushes exactly `count` items regardless of
/// the reserved capacity, so an honest index larger than the speculative reservation still parses
/// while a short/malicious stream still fails with the underlying `io::Error` (UnexpectedEof). The
/// per-call reservation is capped to the same budget so an untrusted `count` cannot itself trigger a
/// `capacity overflow` in the allocator; the vector grows off the real bytes as they arrive.
fn read_node_vec(node_items: &mut Vec<NodeItem>, count: usize, mut data: impl Read) -> Result<()> {
    node_items.clear();
    let cap = node_items.capacity();
    let want = count.min(PackedRTree::MAX_INDEX_PREALLOC_BYTES / size_of::<NodeItem>());
    if want > cap {
        node_items.reserve(want - cap);
    }
    for _ in 0..count {
        node_items.push(NodeItem::from_reader(&mut data)?);
    }
    Ok(())
}

/// Read partial item vec from data stream
fn read_node_items<R: Read + Seek>(
    data: &mut R,
    base: u64,
    node_index: usize,
    length: usize,
) -> Result<Vec<NodeItem>> {
    let mut node_items = Vec::with_capacity(length);
    data.seek(SeekFrom::Start(
        base + (node_index * size_of::<NodeItem>()) as u64,
    ))?;
    read_node_vec(&mut node_items, length, data)?;
    Ok(node_items)
}

/// Read partial item vec from http
#[cfg(feature = "http")]
async fn read_http_node_items<T: AsyncHttpRangeClient>(
    client: &mut AsyncBufferedHttpRangeClient<T>,
    base: usize,
    node_ids: &Range<usize>,
) -> Result<Vec<NodeItem>> {
    let begin = base + node_ids.start * size_of::<NodeItem>();
    let length = node_ids.len() * size_of::<NodeItem>();
    let bytes = client
        // we've  already determined precisely which nodes to fetch - no need for extra.
        .min_req_size(0)
        .get_range(begin, length)
        .await?;

    let mut node_items = Vec::with_capacity(node_ids.len());
    debug_assert_eq!(bytes.len(), length);
    for node_item_bytes in bytes.chunks(size_of::<NodeItem>()) {
        node_items.push(NodeItem::from_bytes(node_item_bytes)?);
    }
    Ok(node_items)
}

/// Index of the first child of the branch node at `pos` on `level`, which is what the node's
/// `offset` must be.
///
/// The children of the node at place `i` of its level are the nodes from place `i * node_size`
/// of the level below (see `PackedRTree::generate_nodes`), so the offset can have one value only.
/// A search uses the offset as a node index, and the offset comes from the file: any other value
/// is refused here, before it is used.
fn first_child_index(
    level_bounds: &[Range<usize>],
    level: usize,
    pos: usize,
    node_size: u16,
    offset: u64,
) -> Result<usize> {
    let first_child =
        level_bounds[level - 1].start + (pos - level_bounds[level].start) * node_size as usize;
    if offset != first_child as u64 {
        return Err(Error::IO(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "index node {pos} has offset {offset}, but its children start at node {first_child}"
            ),
        )));
    }
    Ok(first_child)
}

#[derive(Debug)]
/// Bbox filter search result
pub struct SearchResultItem {
    /// Byte offset in feature data section
    pub offset: usize,
    /// Feature number
    pub index: usize,
}

const HILBERT_MAX: u32 = (1 << 16) - 1;

// Based on public domain code at https://github.com/rawrunprotected/hilbert_curves
fn hilbert(x: u32, y: u32) -> u32 {
    let mut a = x ^ y;
    let mut b = 0xFFFF ^ a;
    let mut c = 0xFFFF ^ (x | y);
    let mut d = x & (y ^ 0xFFFF);

    let mut aa = a | (b >> 1);
    let mut bb = (a >> 1) ^ a;
    let mut cc = ((c >> 1) ^ (b & (d >> 1))) ^ c;
    let mut dd = ((a & (c >> 1)) ^ (d >> 1)) ^ d;

    a = aa;
    b = bb;
    c = cc;
    d = dd;
    aa = (a & (a >> 2)) ^ (b & (b >> 2));
    bb = (a & (b >> 2)) ^ (b & ((a ^ b) >> 2));
    cc ^= (a & (c >> 2)) ^ (b & (d >> 2));
    dd ^= (b & (c >> 2)) ^ ((a ^ b) & (d >> 2));

    a = aa;
    b = bb;
    c = cc;
    d = dd;
    aa = (a & (a >> 4)) ^ (b & (b >> 4));
    bb = (a & (b >> 4)) ^ (b & ((a ^ b) >> 4));
    cc ^= (a & (c >> 4)) ^ (b & (d >> 4));
    dd ^= (b & (c >> 4)) ^ ((a ^ b) & (d >> 4));

    a = aa;
    b = bb;
    c = cc;
    d = dd;
    cc ^= (a & (c >> 8)) ^ (b & (d >> 8));
    dd ^= (b & (c >> 8)) ^ ((a ^ b) & (d >> 8));

    a = cc ^ (cc >> 1);
    b = dd ^ (dd >> 1);

    let mut i0 = x ^ y;
    let mut i1 = b | (0xFFFF ^ (i0 | a));

    i0 = (i0 | (i0 << 8)) & 0x00FF00FF;
    i0 = (i0 | (i0 << 4)) & 0x0F0F0F0F;
    i0 = (i0 | (i0 << 2)) & 0x33333333;
    i0 = (i0 | (i0 << 1)) & 0x55555555;

    i1 = (i1 | (i1 << 8)) & 0x00FF00FF;
    i1 = (i1 | (i1 << 4)) & 0x0F0F0F0F;
    i1 = (i1 | (i1 << 2)) & 0x33333333;
    i1 = (i1 | (i1 << 1)) & 0x55555555;

    (i1 << 1) | i0
}

fn hilbert_bbox(r: &NodeItem, hilbert_max: u32, extent: &NodeItem) -> u32 {
    // calculate bbox center and scale to hilbert_max
    let x = (hilbert_max as f64 * ((r.min_x + r.max_x) / 2.0 - extent.min_x) / extent.width())
        .floor() as u32;
    let y = (hilbert_max as f64 * ((r.min_y + r.max_y) / 2.0 - extent.min_y) / extent.height())
        .floor() as u32;
    hilbert(x, y)
}

/// Sort leaf node items in descending Hilbert curve order.
///
/// Writers typically sort feature leaf nodes before building the packed tree to improve spatial
/// locality (and therefore query performance).
pub fn hilbert_sort(items: &mut [NodeItem], extent: &NodeItem) {
    // Compute each value once rather than twice per comparison. Stable, like `sort_by`.
    items.sort_by_cached_key(|item| std::cmp::Reverse(hilbert_bbox(item, HILBERT_MAX, extent)));
}

/// Compute the overall bounding box (extent) from a slice of node items.
pub fn calc_extent(nodes: &[NodeItem]) -> NodeItem {
    nodes.iter().fold(NodeItem::create(0), |mut a, b| {
        a.expand(b);
        a
    })
}

/// Packed Hilbert R-Tree
pub struct PackedRTree {
    extent: NodeItem,
    node_items: Vec<NodeItem>,
    num_leaf_nodes: usize,
    branching_factor: u16,
    level_bounds: Vec<Range<usize>>,
}

impl PackedRTree {
    /// Default branching factor (node size) used by this crate when a caller does not specify one.
    pub const DEFAULT_NODE_SIZE: u16 = 16;

    /// Upper bound on the *speculative* reservation made when reading an index from an untrusted
    /// stream, before any index bytes have been parsed. A malicious or truncated file can declare an
    /// arbitrarily large feature count in the header; without a cap, `from_buf` would ask the
    /// allocator for `features_count * size_of::<NodeItem>()` bytes up front. The cap mirrors the
    /// treatment of untrusted counts in the geozero SHP/WKB readers (geozero #297/#299) and the
    /// header-size cap in this crate's `file_reader`. Honest indices larger than the budget still
    /// load: only the initial reservation is bounded, and the reader grows the vector from the real
    /// bytes as they arrive.
    pub(crate) const MAX_INDEX_PREALLOC_BYTES: usize = 64 * 1024 * 1024;

    /// Reject a feature count that the index path could not safely honour.
    ///
    /// `num_items` arrives untrusted from the FlatGeobuf header. Zero has no index to read, so it
    /// maps to [`Error::NoIndex`] (matching the `select_*` callers). Counts above `usize::MAX / 2`
    /// make the level-bound arithmetic in `generate_level_bounds` (and the node total it returns)
    /// overflow `usize` for any `node_size >= 2`; the resulting `num_nodes` would also exceed
    /// `isize::MAX`, so `Vec::with_capacity` would panic with "capacity overflow". Those counts are
    /// rejected with [`Error::IllegalHeaderSize`] — the header field is implausible — keeping the
    /// rejection within the existing public error set (no semver-breaking variant added).
    pub(crate) fn validate_num_items(num_items: usize) -> Result<()> {
        if num_items == 0 {
            return Err(Error::NoIndex);
        }
        if num_items > usize::MAX / 2 {
            return Err(Error::IllegalHeaderSize(num_items));
        }
        Ok(())
    }

    fn init(&mut self, node_size: u16) -> Result<()> {
        assert!(node_size >= 2, "Node size must be at least 2");
        assert!(self.num_leaf_nodes > 0, "Cannot create empty tree");
        self.branching_factor = node_size.clamp(2, 65535);
        self.level_bounds =
            PackedRTree::generate_level_bounds(self.num_leaf_nodes, self.branching_factor);
        let num_nodes = self
            .level_bounds
            .first()
            .expect("RTree has at least one level when node_size >= 2 and num_items > 0")
            .end;
        self.node_items = vec![NodeItem::create(0); num_nodes]; // Quite slow!
        Ok(())
    }

    /// Precondition: `num_items > 0` and `num_items <= usize::MAX / 2` (enforced for untrusted
    /// callers by [`Self::validate_num_items`]). For trusted writer callers ([`Self::build`]) the
    /// count is the length of a `&[NodeItem]` the caller just built, so the contract holds.
    fn generate_level_bounds(num_items: usize, node_size: u16) -> Vec<Range<usize>> {
        debug_assert!(node_size >= 2, "Node size must be at least 2");
        debug_assert!(num_items > 0, "Cannot create empty tree");
        debug_assert!(
            num_items <= usize::MAX - ((num_items / node_size as usize) * 2),
            "Number of items too large"
        );

        // number of nodes per level in bottom-up order
        let mut level_num_nodes: Vec<usize> = Vec::new();
        let mut n = num_items;
        let mut num_nodes = n;
        level_num_nodes.push(n);
        loop {
            n = n.div_ceil(node_size as usize);
            num_nodes += n;
            level_num_nodes.push(n);
            if n == 1 {
                break;
            }
        }
        // bounds per level in reversed storage order (top-down)
        let mut level_offsets: Vec<usize> = Vec::with_capacity(level_num_nodes.len());
        n = num_nodes;
        for size in &level_num_nodes {
            level_offsets.push(n - size);
            n -= size;
        }
        let mut level_bounds = Vec::with_capacity(level_num_nodes.len());
        for i in 0..level_num_nodes.len() {
            level_bounds.push(level_offsets[i]..level_offsets[i] + level_num_nodes[i]);
        }
        level_bounds
    }

    fn generate_nodes(&mut self) {
        for level in 0..self.level_bounds.len() - 1 {
            let children_level = &self.level_bounds[level];
            let parent_level = &self.level_bounds[level + 1];

            let mut parent_idx = parent_level.start;
            let mut child_idx = children_level.start;
            while child_idx < children_level.end {
                let mut parent_node = NodeItem::create(child_idx as u64);
                for _j in 0..self.branching_factor {
                    if child_idx >= children_level.end {
                        break;
                    }
                    parent_node.expand(&self.node_items[child_idx]);
                    child_idx += 1;
                }
                self.node_items[parent_idx] = parent_node;
                parent_idx += 1;
            }
        }
    }

    fn read_data(&mut self, num_nodes: usize, data: impl Read) -> Result<()> {
        read_node_vec(&mut self.node_items, num_nodes, data)?;
        for node in &self.node_items {
            self.extent.expand(node)
        }
        Ok(())
    }

    #[cfg(feature = "http")]
    async fn read_http(
        &mut self,
        client: &mut BufferedHttpRangeClient,
        index_begin: usize,
    ) -> Result<()> {
        let min_req_size = self.size(); // read full index at once
        let mut pos = index_begin;
        for i in 0..self.num_nodes() {
            let bytes = client
                .min_req_size(min_req_size)
                .get_range(pos, size_of::<NodeItem>())
                .await?;
            let n = NodeItem::from_bytes(bytes)?;
            self.extent.expand(&n);
            self.node_items[i] = n;
            pos += size_of::<NodeItem>();
        }
        Ok(())
    }

    fn num_nodes(&self) -> usize {
        self.node_items.len()
    }

    /// Build a packed R-Tree from sorted leaf nodes, reusing their allocation.
    ///
    /// `nodes` must contain **leaf nodes** (one per feature) in their desired leaf order, with
    /// offsets into the feature data section.
    /// - `extent` should describe the overall dataset bounds. (Writers commonly compute it via
    ///   [`calc_extent`].)
    /// - `node_size` is the branching factor; values are clamped to `[2, 65535]`.
    pub fn build(
        mut nodes: Vec<NodeItem>,
        extent: &NodeItem,
        node_size: u16,
    ) -> Result<PackedRTree> {
        let num_leaf_nodes = nodes.len();
        assert!(num_leaf_nodes > 0, "Cannot create empty tree");
        assert!(node_size >= 2, "Node size must be at least 2");
        let branching_factor = node_size.clamp(2, 65535);
        let level_bounds = PackedRTree::generate_level_bounds(num_leaf_nodes, branching_factor);
        let num_nodes = level_bounds
            .first()
            .expect("RTree has at least one level when node_size >= 2 and num_items > 0")
            .end;

        nodes.reserve_exact(num_nodes - num_leaf_nodes);
        nodes.resize(num_nodes, NodeItem::create(0));
        nodes.rotate_left(num_leaf_nodes);

        let mut tree = PackedRTree {
            extent: extent.clone(),
            node_items: nodes,
            num_leaf_nodes,
            branching_factor,
            level_bounds,
        };
        tree.generate_nodes();
        Ok(tree)
    }

    /// Read a packed R-Tree index from a byte stream into memory.
    ///
    /// The reader must be positioned at the start of the index bytes (i.e. right after the
    /// FlatGeobuf header). This function reads the entire index into memory.
    ///
    /// - `num_items` is the number of leaf items (features).
    /// - `node_size` is the branching factor from the FlatGeobuf header (`index_node_size`);
    ///   values are clamped to `[2, 65535]`.
    pub fn from_buf(data: impl Read, num_items: usize, node_size: u16) -> Result<PackedRTree> {
        Self::validate_num_items(num_items)?;
        let node_size = node_size.clamp(2, 65535);
        let level_bounds = PackedRTree::generate_level_bounds(num_items, node_size);
        let num_nodes = level_bounds
            .first()
            .expect("RTree has at least one level when node_size >= 2 and num_items > 0")
            .end;
        // Bound the speculative reservation to MAX_INDEX_PREALLOC_BYTES. Honest indices larger
        // than the budget still load — `read_node_vec` pushes the real `num_nodes` items and lets
        // the vector grow off the actual bytes — so only the untrusted *hint* is capped.
        let reserve = num_nodes.min(Self::MAX_INDEX_PREALLOC_BYTES / size_of::<NodeItem>());
        let mut tree = PackedRTree {
            extent: NodeItem::create(0),
            node_items: Vec::with_capacity(reserve),
            num_leaf_nodes: num_items,
            branching_factor: node_size,
            level_bounds,
        };
        tree.read_data(num_nodes, data)?;
        Ok(tree)
    }

    #[cfg(feature = "http")]
    pub async fn from_http(
        client: &mut BufferedHttpRangeClient,
        index_begin: usize,
        num_items: usize,
        node_size: u16,
    ) -> Result<PackedRTree> {
        Self::validate_num_items(num_items)?;
        let mut tree = PackedRTree {
            extent: NodeItem::create(0),
            node_items: Vec::new(),
            num_leaf_nodes: num_items,
            branching_factor: 0,
            level_bounds: Vec::new(),
        };
        tree.init(node_size)?;
        tree.read_http(client, index_begin).await?;
        Ok(tree)
    }

    /// Search an in-memory index for features intersecting the given bounding box.
    ///
    /// This traverses the packed tree and returns a list of leaf matches as [`SearchResultItem`]
    /// values, containing feature offsets and indices.
    pub fn search(
        &self,
        min_x: f64,
        min_y: f64,
        max_x: f64,
        max_y: f64,
    ) -> Result<Vec<SearchResultItem>> {
        let leaf_nodes_offset = self
            .level_bounds
            .first()
            .expect("RTree has at least one level when node_size >= 2 and num_items > 0")
            .start;
        let bounds = NodeItem::bounds(min_x, min_y, max_x, max_y);
        let mut results = Vec::new();
        let mut queue = VecDeque::new();
        queue.push_back((0, self.level_bounds.len() - 1));
        while let Some(next) = queue.pop_front() {
            let node_index = next.0;
            let level = next.1;
            let is_leaf_node = node_index >= self.num_nodes() - self.num_leaf_nodes;
            // find the end index of the node
            let end = min(
                node_index + self.branching_factor as usize,
                self.level_bounds[level].end,
            );
            // search through child nodes
            for pos in node_index..end {
                let node_item = &self.node_items[pos];
                if !bounds.intersects(node_item) {
                    continue;
                }
                if is_leaf_node {
                    results.push(SearchResultItem {
                        offset: node_item.offset as usize,
                        index: pos - leaf_nodes_offset,
                    });
                } else {
                    let first_child = first_child_index(
                        &self.level_bounds,
                        level,
                        pos,
                        self.branching_factor,
                        node_item.offset,
                    )?;
                    queue.push_back((first_child, level - 1));
                }
            }
        }
        Ok(results)
    }

    /// Search an index on a seekable stream without loading the entire index into memory.
    ///
    /// The stream must be positioned at the start of the index bytes. This function will:
    /// 1. traverse the index by seeking to the nodes needed for the search
    /// 2. return matching leaf offsets as [`SearchResultItem`] values
    /// 3. advance the stream position to the end of the index (so subsequent reads can start at
    ///    the feature data section)
    ///
    /// `num_items` must be the feature count, and `node_size` must match the header’s
    /// `index_node_size` (clamped to `[2, 65535]`).
    pub fn stream_search<R: Read + Seek>(
        data: &mut R,
        num_items: usize,
        node_size: u16,
        min_x: f64,
        min_y: f64,
        max_x: f64,
        max_y: f64,
    ) -> Result<Vec<SearchResultItem>> {
        Self::validate_num_items(num_items)?;
        let bounds = NodeItem::bounds(min_x, min_y, max_x, max_y);
        let level_bounds = PackedRTree::generate_level_bounds(num_items, node_size);
        let Range {
            start: leaf_nodes_offset,
            end: num_nodes,
        } = level_bounds
            .first()
            .expect("RTree has at least one level when node_size >= 2 and num_items > 0");

        // current position must be start of index
        let index_base = data.stream_position()?;

        // use ordered search queue to make index traversal in sequential order
        let mut queue = VecDeque::new();
        queue.push_back((0, level_bounds.len() - 1));
        let mut results = Vec::new();

        while let Some(next) = queue.pop_front() {
            let node_index = next.0;
            let level = next.1;
            trace!("popped next node_index: {node_index}, level: {level}");
            let is_leaf_node = node_index >= num_nodes - num_items;
            // find the end index of the node
            let end = min(node_index + node_size as usize, level_bounds[level].end);
            let length = end - node_index;
            let node_items = read_node_items(data, index_base, node_index, length)?;
            // search through child nodes
            for pos in node_index..end {
                let node_pos = pos - node_index;
                let node_item = &node_items[node_pos];
                if !bounds.intersects(node_item) {
                    continue;
                }
                if is_leaf_node {
                    let index = pos - leaf_nodes_offset;
                    let offset = node_item.offset as usize;
                    trace!("pushing leaf node. index: {index}, offset: {offset}");
                    results.push(SearchResultItem { offset, index });
                } else {
                    let offset =
                        first_child_index(&level_bounds, level, pos, node_size, node_item.offset)?;
                    let prev_level = level - 1;
                    trace!("pushing branch node. prev_level: {prev_level}, offset: {offset}");
                    queue.push_back((offset, prev_level));
                }
            }
        }
        // Skip rest of index
        data.seek(SeekFrom::Start(
            index_base + (num_nodes * size_of::<NodeItem>()) as u64,
        ))?;
        Ok(results)
    }

    #[cfg(feature = "http")]
    #[allow(clippy::too_many_arguments)]
    pub async fn http_stream_search<T: AsyncHttpRangeClient>(
        client: &mut AsyncBufferedHttpRangeClient<T>,
        index_begin: usize,
        num_items: usize,
        branching_factor: u16,
        min_x: f64,
        min_y: f64,
        max_x: f64,
        max_y: f64,
        combine_request_threshold: usize,
    ) -> Result<Vec<HttpSearchResultItem>> {
        let bounds = NodeItem::bounds(min_x, min_y, max_x, max_y);
        if num_items == 0 {
            return Ok(vec![]);
        }
        Self::validate_num_items(num_items)?;
        let level_bounds = PackedRTree::generate_level_bounds(num_items, branching_factor);
        let feature_begin = index_begin + PackedRTree::index_size(num_items, branching_factor);
        debug!(
            "http_stream_search - index_begin: {index_begin}, feature_begin: {feature_begin} num_items: {num_items}, branching_factor: {branching_factor}, level_bounds: {level_bounds:?}, GPS bounds:[({min_x}, {min_y}), ({max_x},{max_y})]"
        );

        #[derive(Debug, PartialEq, Eq)]
        struct NodeRange {
            level: usize,
            nodes: Range<usize>,
        }

        let mut queue = VecDeque::new();
        queue.push_back(NodeRange {
            nodes: 0..1,
            level: level_bounds.len() - 1,
        });
        let mut results = Vec::new();

        while let Some(node_range) = queue.pop_front() {
            debug!("next: {node_range:?}. {} items left in queue", queue.len());
            let node_items = read_http_node_items(client, index_begin, &node_range.nodes).await?;
            for (node_pos, node_item) in node_items.iter().enumerate() {
                if !bounds.intersects(node_item) {
                    continue;
                }

                if node_range.level == 0 {
                    // leaf node
                    let start = feature_begin + node_item.offset as usize;
                    if let Some(next_node_item) = &node_items.get(node_pos + 1) {
                        let end = feature_begin + next_node_item.offset as usize;
                        results.push(HttpSearchResultItem {
                            range: HttpRange::Range(start..end),
                        });
                    } else {
                        debug_assert_eq!(node_pos, num_items - 1);
                        results.push(HttpSearchResultItem {
                            range: HttpRange::RangeFrom(start..),
                        });
                    }
                } else {
                    let children_level = node_range.level - 1;
                    let first_child = first_child_index(
                        &level_bounds,
                        node_range.level,
                        node_range.nodes.start + node_pos,
                        branching_factor,
                        node_item.offset,
                    )?;
                    let mut children_nodes = first_child..first_child + branching_factor as usize;
                    if children_level == 0 {
                        // These children are leaf nodes.
                        //
                        // We can right-size our feature requests if we know the size of each feature.
                        //
                        // To infer the length of *this* feature, we need the start of the *next*
                        // feature, so we get an extra node here.
                        children_nodes.end += 1;
                    }
                    // always stay within level's bounds
                    children_nodes.end = min(children_nodes.end, level_bounds[children_level].end);

                    let children_range = NodeRange {
                        nodes: children_nodes,
                        level: children_level,
                    };

                    let Some(tail) = queue.back_mut() else {
                        debug!("Adding new request onto empty queue: {children_range:?}");
                        queue.push_back(children_range);
                        continue;
                    };

                    if tail.level != children_level {
                        debug!(
                            "Adding new request for new level: {children_range:?} (existing queue tail: {tail:?})"
                        );
                        queue.push_back(children_range);
                        continue;
                    }

                    let wasted_bytes = {
                        if children_range.nodes.start >= tail.nodes.end {
                            (children_range.nodes.start - tail.nodes.end) * size_of::<NodeItem>()
                        } else {
                            // To compute feature size, we fetch an extra leaf node, but computing
                            // wasted_bytes for adjacent ranges will overflow in that case, so
                            // we skip that computation.
                            //
                            // But let's make sure we're in the state we think we are:
                            debug_assert_eq!(
                                children_range.nodes.start + 1,
                                tail.nodes.end,
                                "we only ever fetch one extra node"
                            );
                            debug_assert_eq!(
                                children_level, 0,
                                "extra node fetching only happens with leaf nodes"
                            );
                            0
                        }
                    };
                    if wasted_bytes > combine_request_threshold {
                        debug!(
                            "Adding new request for: {children_range:?} rather than merging with distant NodeRange: {tail:?} (would waste {wasted_bytes} bytes)"
                        );
                        queue.push_back(children_range);
                        continue;
                    }

                    // Merge the ranges to avoid an extra request
                    debug!(
                        "Extending existing request {tail:?} with nearby children: {:?} (wastes {wasted_bytes} bytes)",
                        children_range.nodes
                    );
                    tail.nodes.end = children_range.nodes.end;
                }
            }
        }
        Ok(results)
    }

    pub fn size(&self) -> usize {
        self.num_nodes() * size_of::<NodeItem>()
    }

    /// Compute the size of the packed index in bytes.
    ///
    /// This is useful when you need to:
    /// - skip past the index to reach the feature data section, or
    /// - compute `feature_begin = index_begin + index_size(...)` for range-based access.
    ///
    /// `node_size` is clamped to `[2, 65535]`. Returns `0` for `num_items == 0` (no index bytes to
    /// skip) and saturates at `usize::MAX` for a feature count too large for the packed-tree
    /// arithmetic, so the function is total and never panics on untrusted input. Callers that need
    /// to reject implausible counts up front should use [`Self::validate_num_items`].
    pub fn index_size(num_items: usize, node_size: u16) -> usize {
        // Total over untrusted input: returns 0 for an empty tree and saturates at
        // usize::MAX for a count too large for the packed-tree arithmetic, rather than
        // panicking. Callers that need to reject implausible counts up front should use
        // [`Self::validate_num_items`].
        if num_items == 0 {
            return 0;
        }
        let node_size_min = node_size.clamp(2, 65535) as usize;
        let mut n = num_items;
        let mut num_nodes = n;
        loop {
            n = n.div_ceil(node_size_min);
            num_nodes = num_nodes.saturating_add(n);
            if n == 1 {
                break;
            }
        }
        num_nodes.saturating_mul(size_of::<NodeItem>())
    }

    /// Write all index nodes to `out`.
    ///
    /// This writes the packed index as a sequence of little-endian [`NodeItem`] records in the
    /// internal storage order used by the packed tree.
    pub fn stream_write<W: Write>(&self, out: &mut W) -> std::io::Result<()> {
        for item in &self.node_items {
            item.write(out)?;
        }
        Ok(())
    }

    pub fn extent(&self) -> NodeItem {
        self.extent.clone()
    }
}

#[cfg(feature = "http")]
pub(crate) mod http {
    use std::ops::{Range, RangeFrom};

    /// Byte range within a file. Suitable for an HTTP Range request.
    #[derive(Debug, Clone)]
    pub enum HttpRange {
        Range(Range<usize>),
        RangeFrom(RangeFrom<usize>),
    }

    impl HttpRange {
        pub fn start(&self) -> usize {
            match self {
                Self::Range(range) => range.start,
                Self::RangeFrom(range) => range.start,
            }
        }

        pub fn end(&self) -> Option<usize> {
            match self {
                Self::Range(range) => Some(range.end),
                Self::RangeFrom(_) => None,
            }
        }

        pub fn with_end(self, end: Option<usize>) -> Self {
            match end {
                Some(end) => Self::Range(self.start()..end),
                None => Self::RangeFrom(self.start()..),
            }
        }

        pub fn length(&self) -> Option<usize> {
            match self {
                Self::Range(range) => Some(range.end - range.start),
                Self::RangeFrom(_) => None,
            }
        }
    }

    #[derive(Debug)]
    /// Bbox filter search result
    pub struct HttpSearchResultItem {
        /// Byte offset in feature data section
        pub range: HttpRange,
    }
}
#[cfg(feature = "http")]
pub(crate) use http::*;

mod inspect {
    use super::*;
    use geozero::{ColumnValue, FeatureProcessor};

    impl PackedRTree {
        pub fn process_index<P: FeatureProcessor>(
            &self,
            processor: &mut P,
        ) -> geozero::error::Result<()> {
            processor.dataset_begin(Some("PackedRTree"))?;
            let mut fid = 0;
            for (levelno, level) in self.level_bounds.iter().rev().enumerate() {
                for pos in level.clone() {
                    let node = &self.node_items[pos];
                    processor.feature_begin(fid)?;
                    processor.properties_begin()?;
                    let _ =
                        processor.property(0, "levelno", &ColumnValue::ULong(levelno as u64))?;
                    let _ = processor.property(1, "pos", &ColumnValue::ULong(pos as u64))?;
                    let _ = processor.property(2, "offset", &ColumnValue::ULong(node.offset))?;
                    processor.properties_end()?;
                    processor.geometry_begin()?;
                    processor.polygon_begin(true, 1, 0)?;
                    processor.linestring_begin(false, 5, 0)?;
                    processor.xy(node.min_x, node.min_y, 0)?;
                    processor.xy(node.min_x, node.max_y, 1)?;
                    processor.xy(node.max_x, node.max_y, 2)?;
                    processor.xy(node.max_x, node.min_y, 3)?;
                    processor.xy(node.min_x, node.min_y, 4)?;
                    processor.linestring_end(false, 0)?;
                    processor.polygon_end(true, 0)?;
                    processor.geometry_end()?;
                    processor.feature_end(fid)?;
                    fid += 1;
                }
            }
            processor.dataset_end()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

    #[test]
    fn tree_2items() -> Result<()> {
        let mut nodes = Vec::new();
        nodes.push(NodeItem::bounds(0.0, 0.0, 1.0, 1.0));
        nodes.push(NodeItem::bounds(2.0, 2.0, 3.0, 3.0));
        let extent = calc_extent(&nodes);
        assert_eq!(extent, NodeItem::bounds(0.0, 0.0, 3.0, 3.0));
        assert!(nodes[0].intersects(&NodeItem::bounds(0.0, 0.0, 1.0, 1.0)));
        assert!(nodes[1].intersects(&NodeItem::bounds(2.0, 2.0, 3.0, 3.0)));
        hilbert_sort(&mut nodes, &extent);
        let mut offset = 0;
        for node in &mut nodes {
            node.offset = offset;
            offset += size_of::<NodeItem>() as u64;
        }
        assert!(nodes[1].intersects(&NodeItem::bounds(0.0, 0.0, 1.0, 1.0)));
        assert!(nodes[0].intersects(&NodeItem::bounds(2.0, 2.0, 3.0, 3.0)));
        let tree = PackedRTree::build(nodes.clone(), &extent, PackedRTree::DEFAULT_NODE_SIZE)?;
        let list = tree.search(0.0, 0.0, 1.0, 1.0)?;
        assert_eq!(list.len(), 1);
        assert!(nodes[list[0].index].intersects(&NodeItem::bounds(0.0, 0.0, 1.0, 1.0)));
        Ok(())
    }

    #[test]
    fn owned_tree_build_reuses_leaf_allocation() -> Result<()> {
        let mut nodes = Vec::with_capacity(22);
        for i in 0..19 {
            let x = i as f64;
            nodes.push(NodeItem::bounds(x, x * 2.0, x + 1.0, x * 2.0 + 1.0));
        }
        let extent = calc_extent(&nodes);
        hilbert_sort(&mut nodes, &extent);
        for (i, node) in nodes.iter_mut().enumerate() {
            node.offset = (i * 64) as u64;
        }

        let leaf_allocation = nodes.as_ptr();
        let expected_leaves = nodes.clone();
        let tree = PackedRTree::build(nodes, &extent, PackedRTree::DEFAULT_NODE_SIZE)?;
        assert_eq!(tree.node_items.as_ptr(), leaf_allocation);
        assert_eq!(&tree.node_items[3..], expected_leaves);
        assert_eq!(tree.search(10.0, 20.0, 11.0, 21.0)?.len(), 1);
        Ok(())
    }

    #[test]
    fn tree_19items_roundtrip_stream_search() -> Result<()> {
        let mut nodes = vec![
            NodeItem::bounds(0.0, 0.0, 1.0, 1.0),
            NodeItem::bounds(2.0, 2.0, 3.0, 3.0),
            NodeItem::bounds(100.0, 100.0, 110.0, 110.0),
            NodeItem::bounds(101.0, 101.0, 111.0, 111.0),
            NodeItem::bounds(102.0, 102.0, 112.0, 112.0),
            NodeItem::bounds(103.0, 103.0, 113.0, 113.0),
            NodeItem::bounds(104.0, 104.0, 114.0, 114.0),
            NodeItem::bounds(10010.0, 10010.0, 10110.0, 10110.0),
            NodeItem::bounds(10010.0, 10010.0, 10110.0, 10110.0),
            NodeItem::bounds(10010.0, 10010.0, 10110.0, 10110.0),
            NodeItem::bounds(10010.0, 10010.0, 10110.0, 10110.0),
            NodeItem::bounds(10010.0, 10010.0, 10110.0, 10110.0),
            NodeItem::bounds(10010.0, 10010.0, 10110.0, 10110.0),
            NodeItem::bounds(10010.0, 10010.0, 10110.0, 10110.0),
            NodeItem::bounds(10010.0, 10010.0, 10110.0, 10110.0),
            NodeItem::bounds(10010.0, 10010.0, 10110.0, 10110.0),
            NodeItem::bounds(10010.0, 10010.0, 10110.0, 10110.0),
            NodeItem::bounds(10010.0, 10010.0, 10110.0, 10110.0),
            NodeItem::bounds(10010.0, 10010.0, 10110.0, 10110.0),
        ];

        let extent = calc_extent(&nodes);
        hilbert_sort(&mut nodes, &extent);
        let mut offset = 0;
        for node in &mut nodes {
            node.offset = offset;
            offset += size_of::<NodeItem>() as u64;
        }
        let tree = PackedRTree::build(nodes.clone(), &extent, PackedRTree::DEFAULT_NODE_SIZE)?;
        let list = tree.search(102.0, 102.0, 103.0, 103.0)?;
        assert_eq!(list.len(), 4);

        let indexes: Vec<usize> = list.iter().map(|item| item.index).collect();
        let expected: Vec<usize> = vec![13, 14, 15, 16];
        assert_eq!(indexes, expected);

        let mut tree_data: Vec<u8> = Vec::new();
        let res = tree.stream_write(&mut tree_data);
        assert!(res.is_ok());
        assert_eq!(tree_data.len(), (nodes.len() + 3) * size_of::<NodeItem>());
        assert_eq!(size_of::<NodeItem>(), 40);

        let tree2 = PackedRTree::from_buf(
            &mut &tree_data[..],
            nodes.len(),
            PackedRTree::DEFAULT_NODE_SIZE,
        )?;
        let list = tree2.search(102.0, 102.0, 103.0, 103.0)?;
        assert_eq!(list.len(), 4);

        let indexes: Vec<usize> = list.iter().map(|item| item.index).collect();
        let expected: Vec<usize> = vec![13, 14, 15, 16];
        assert_eq!(indexes, expected);

        let mut reader = Cursor::new(&tree_data);
        let list = PackedRTree::stream_search(
            &mut reader,
            nodes.len(),
            PackedRTree::DEFAULT_NODE_SIZE,
            102.0,
            102.0,
            103.0,
            103.0,
        )?;
        assert_eq!(list.len(), 4);

        let indexes: Vec<usize> = list.iter().map(|item| item.index).collect();
        let expected: Vec<usize> = vec![13, 14, 15, 16];
        assert_eq!(indexes, expected);

        Ok(())
    }

    #[test]
    fn tree_100_000_items_in_denmark() -> Result<()> {
        use rand::distr::{Distribution, Uniform};

        let unifx = Uniform::try_from(466379..708929)?;
        let unify = Uniform::try_from(6096801..6322352)?;
        let mut rng = rand::rng();

        let mut nodes = Vec::new();
        for _ in 0..100000 {
            let x = unifx.sample(&mut rng) as f64;
            let y = unify.sample(&mut rng) as f64;
            nodes.push(NodeItem::bounds(x, y, x, y));
        }

        let extent = calc_extent(&nodes);
        hilbert_sort(&mut nodes, &extent);
        let num_items = nodes.len();
        let tree = PackedRTree::build(nodes, &extent, PackedRTree::DEFAULT_NODE_SIZE)?;
        let list = tree.search(690407.0, 6063692.0, 811682.0, 6176467.0)?;

        let mut tree_data: Vec<u8> = Vec::new();
        let res = tree.stream_write(&mut tree_data);
        assert!(res.is_ok());

        let mut reader = Cursor::new(&tree_data);
        let list2 = PackedRTree::stream_search(
            &mut reader,
            num_items,
            PackedRTree::DEFAULT_NODE_SIZE,
            690407.0,
            6063692.0,
            811682.0,
            6176467.0,
        )?;
        assert_eq!(list2.len(), list.len());
        let indexes: Vec<usize> = list.iter().map(|item| item.index).collect();
        let indexes2: Vec<usize> = list2.iter().map(|item| item.index).collect();
        assert_eq!(indexes2, indexes);
        Ok(())
    }

    #[test]
    fn tree_processing() -> Result<()> {
        use geozero::geojson::GeoJsonWriter;
        use std::io::BufWriter;
        use tempfile::tempfile;

        let mut nodes = Vec::new();
        nodes.push(NodeItem::bounds(0.0, 0.0, 1.0, 1.0));
        nodes.push(NodeItem::bounds(2.0, 2.0, 3.0, 3.0));
        let extent = calc_extent(&nodes);
        let mut offset = 0;
        for node in &mut nodes {
            node.offset = offset;
            offset += size_of::<NodeItem>() as u64;
        }
        let tree = PackedRTree::build(nodes, &extent, PackedRTree::DEFAULT_NODE_SIZE)?;
        let mut fout = BufWriter::new(tempfile()?);
        tree.process_index(&mut GeoJsonWriter::new(&mut fout))?;
        Ok(())
    }

    // Regression: an untrusted feature count must not panic the index read path.
    // Before the fix, `from_buf` cleaned up neither the `generate_level_bounds`
    // "Number of items too large" assert (usize::MAX) nor the `Vec::with_capacity`
    // "capacity overflow" (1e18) / multi-GB reservation (5e8). Each case must now
    // return Err (IllegalHeaderSize, NoIndex, or an underlying read error) without
    // panicking or reserving gigabytes up front.
    #[test]
    fn from_buf_rejects_untrusted_features_count() {
        let empty = std::io::Cursor::new(Vec::<u8>::new());

        // usize::MAX: previously panicked in generate_level_bounds.
        let r = PackedRTree::from_buf(empty.clone(), usize::MAX, 16);
        assert!(
            matches!(r, Err(crate::Error::IllegalHeaderSize(usize::MAX))),
            "usize::MAX must Err(IllegalHeaderSize), got {:?}",
            r.as_ref().err()
        );

        // 1e18: previously panicked at Vec::with_capacity with "capacity overflow". It is below the
        // usize::MAX/2 cutoff so it is not rejected up front; instead the short input must surface
        // a read error (UnexpectedEof) without reserving ~80 GB up front.
        let r = PackedRTree::from_buf(empty.clone(), 1_000_000_000_000_000_000, 16);
        assert!(
            r.is_err(),
            "1e18 must Err, not panic, got {:?}",
            r.as_ref().err()
        );

        // 5e8: previously reserved ~20 GB from a 4-byte lie before reading. Same as above: the
        // short input must fail as a read error without a huge reservation.
        let r = PackedRTree::from_buf(empty, 500_000_000, 16);
        assert!(
            r.is_err(),
            "short input for 5e8 items must Err, got {:?}",
            r.as_ref().err()
        );

        // Zero: the pub API must not reach the generate_level_bounds `num_items > 0`
        // assert; an empty tree has no index to read.
        let empty = std::io::Cursor::new(Vec::<u8>::new());
        let r = PackedRTree::from_buf(empty, 0, 16);
        assert!(
            matches!(r, Err(crate::Error::NoIndex)),
            "zero items must Err(NoIndex), got {:?}",
            r.as_ref().err()
        );
    }

    // Regression: `stream_search` shares the same untrusted `num_items` entry point.
    #[test]
    fn stream_search_rejects_untrusted_features_count() {
        let mut data = std::io::Cursor::new(Vec::<u8>::new());
        let r = PackedRTree::stream_search(&mut data, usize::MAX, 16, 0.0, 0.0, 1.0, 1.0);
        assert!(
            matches!(r, Err(crate::Error::IllegalHeaderSize(_))),
            "usize::MAX must Err(IllegalHeaderSize), got {:?}",
            r.as_ref().err()
        );

        let mut data = std::io::Cursor::new(Vec::<u8>::new());
        let r = PackedRTree::stream_search(&mut data, 0, 16, 0.0, 0.0, 1.0, 1.0);
        assert!(
            matches!(r, Err(crate::Error::NoIndex)),
            "zero items must Err(NoIndex), got {:?}",
            r.as_ref().err()
        );
    }

    // Regression: `index_size` must be total — no panic on zero or huge counts.
    // Huge counts saturate at usize::MAX instead of overflowing the node accumulator.
    #[test]
    fn index_size_is_total() {
        assert_eq!(PackedRTree::index_size(0, 16), 0);
        // node_size < 2 is clamped internally, so 0 features / tiny node must not panic.
        assert_eq!(PackedRTree::index_size(0, 1), 0);
        // Huge count: must not panic. Saturating result is at least the leaf bytes.
        let huge = PackedRTree::index_size(usize::MAX, 16);
        assert!(huge == usize::MAX || huge > 0);
        // Sanity: for realistic test set sizes the value is unchanged. With 1 leaf the
        // tree stores the leaf plus a single root node (ceil(1/16) = 1), so 2 NodeItems.
        let one = PackedRTree::index_size(1, 16);
        assert_eq!(one, 2 * size_of::<NodeItem>());
    }

    // Regression: a legitimate index larger than the speculative reserve budget
    // still round-trips through `from_buf`. With node_size = 2, an honest tree of
    // N leaves produces ~2N nodes, so 2_000_000 leaves (~160 MB of NodeItems) is
    // well above MAX_INDEX_PREALLOC_BYTES (64 MiB ≈ 1.7M NodeItems) and must still
    // load because `read_node_vec` pushes the real count off the actual bytes.
    #[test]
    fn from_buf_loads_honest_index_above_prealloc_budget() -> Result<()> {
        let num_items: usize = 2_000_000;
        let node_size = 2u16;
        let mut nodes: Vec<NodeItem> = Vec::with_capacity(num_items);
        for i in 0..num_items {
            let x = (i as f64) * 1e-6;
            nodes.push(NodeItem::bounds(x, 0.0, x + 1e-6, 1e-6));
        }
        let extent = calc_extent(&nodes);
        hilbert_sort(&mut nodes, &extent);
        let mut offset = 0u64;
        for node in &mut nodes {
            node.offset = offset;
            offset += size_of::<NodeItem>() as u64;
        }
        let tree = PackedRTree::build(nodes, &extent, node_size)?;
        let mut buf: Vec<u8> = Vec::new();
        tree.stream_write(&mut buf)?;

        let restored = PackedRTree::from_buf(std::io::Cursor::new(&buf), num_items, node_size)?;
        assert_eq!(restored.num_nodes(), tree.num_nodes());
        // The extent must round-trip exactly (read_data recomputes from parsed nodes).
        assert!((restored.extent().min_x - tree.extent().min_x).abs() < 1e-9);
        assert!((restored.extent().max_x - tree.extent().max_x).abs() < 1e-9);
        Ok(())
    }

    /// A query box that every item of [`diagonal_tree`] intersects.
    const EVERYTHING: [f64; 4] = [-1.0, -1.0, 1e9, 1e9];

    /// A serialized tree over `num_items` unit squares along the diagonal.
    fn diagonal_tree(num_items: usize, node_size: u16) -> Vec<u8> {
        let mut nodes: Vec<NodeItem> = (0..num_items)
            .map(|i| NodeItem::bounds(i as f64, i as f64, i as f64 + 1.0, i as f64 + 1.0))
            .collect();
        let extent = calc_extent(&nodes);
        hilbert_sort(&mut nodes, &extent);
        for (i, node) in nodes.iter_mut().enumerate() {
            node.offset = (i * 100) as u64;
        }
        let tree = PackedRTree::build(nodes, &extent, node_size).unwrap();
        let mut data = Vec::new();
        tree.stream_write(&mut data).unwrap();
        data
    }

    fn offset_of(tree_data: &[u8], node: usize) -> u64 {
        let at = node * size_of::<NodeItem>() + 32;
        u64::from_le_bytes(tree_data[at..at + 8].try_into().unwrap())
    }

    fn set_offset(tree_data: &mut [u8], node: usize, offset: u64) {
        let at = node * size_of::<NodeItem>() + 32;
        tree_data[at..at + 8].copy_from_slice(&offset.to_le_bytes());
    }

    fn assert_invalid_index<T>(result: crate::Result<T>, what: &str) {
        match result {
            Err(crate::Error::IO(e)) if e.kind() == std::io::ErrorKind::InvalidData => {}
            Err(e) => panic!("{what}: expected an invalid data error, got {e:?}"),
            Ok(_) => panic!("{what}: expected an invalid data error, got Ok"),
        }
    }

    /// The damaged trees of the regression tests below: a branch node (the root of a two level
    /// tree, and a node of a middle level of a four level tree with 300, 19, 2 and 1 nodes) with
    /// each of several offsets that are not the index of its first child.
    fn trees_with_a_wrong_branch_offset() -> Vec<(usize, Vec<u8>, String)> {
        let mut trees = Vec::new();
        for (num_items, node, first_child) in [(19usize, 0usize, 1u64), (300, 2, 19)] {
            let sound = diagonal_tree(num_items, PackedRTree::DEFAULT_NODE_SIZE);
            assert_eq!(offset_of(&sound, node), first_child);
            let num_nodes = (sound.len() / size_of::<NodeItem>()) as u64;
            let mut offsets = vec![
                0,
                first_child - 1,
                first_child + 1,
                num_nodes - 1,
                num_nodes,
                u64::MAX / 2,
                u64::MAX,
            ];
            offsets.dedup();
            for offset in offsets {
                let mut data = sound.clone();
                set_offset(&mut data, node, offset);
                let what = format!("{num_items} items, node {node} with offset {offset}");
                trees.push((num_items, data, what));
            }
        }
        trees
    }

    // A branch node's offset is the index of its first child, and the node's own position
    // already determines it. The searches rely on that when they refuse any other offset.
    #[test]
    fn branch_offsets_follow_from_node_positions() {
        for node_size in [2u16, 3, 16, 64] {
            for num_items in [1usize, 2, 3, 15, 16, 17, 255, 256, 257, 4097] {
                let data = diagonal_tree(num_items, node_size);
                let tree = PackedRTree::from_buf(&mut &data[..], num_items, node_size).unwrap();
                for level in 1..tree.level_bounds.len() {
                    for pos in tree.level_bounds[level].clone() {
                        let first_child = tree.level_bounds[level - 1].start
                            + (pos - tree.level_bounds[level].start) * node_size as usize;
                        assert_eq!(
                            tree.node_items[pos].offset, first_child as u64,
                            "{num_items} items, node size {node_size}, level {level}, node {pos}"
                        );
                    }
                }
                let [min_x, min_y, max_x, max_y] = EVERYTHING;
                let found = tree.search(min_x, min_y, max_x, max_y).unwrap();
                assert_eq!(found.len(), num_items);
                let found = PackedRTree::stream_search(
                    &mut Cursor::new(&data),
                    num_items,
                    node_size,
                    min_x,
                    min_y,
                    max_x,
                    max_y,
                )
                .unwrap();
                assert_eq!(found.len(), num_items);
            }
        }
    }

    // Regression: a branch node's offset comes from the file and was used as a node index
    // unchecked. For an offset past the node's level `stream_search` panicked with "attempt to
    // subtract with overflow" (in release builds, "capacity overflow" in `Vec::with_capacity`),
    // and for one that led back up the tree both searches underflowed the level counter. Any
    // offset other than the index of the node's first child must be an error.
    #[test]
    fn search_rejects_a_branch_offset_that_is_not_the_first_child() {
        let [min_x, min_y, max_x, max_y] = EVERYTHING;
        for (num_items, data, what) in trees_with_a_wrong_branch_offset() {
            let node_size = PackedRTree::DEFAULT_NODE_SIZE;
            let tree = PackedRTree::from_buf(&mut &data[..], num_items, node_size).unwrap();
            assert_invalid_index(tree.search(min_x, min_y, max_x, max_y), &what);
            assert_invalid_index(
                PackedRTree::stream_search(
                    &mut Cursor::new(&data),
                    num_items,
                    node_size,
                    min_x,
                    min_y,
                    max_x,
                    max_y,
                ),
                &what,
            );
        }
    }

    // The offset is checked where a search follows it, so a wrong one in a part of the tree
    // that the query does not visit goes unnoticed.
    #[test]
    fn search_checks_only_the_nodes_it_visits() -> Result<()> {
        let num_items = 300;
        let node_size = PackedRTree::DEFAULT_NODE_SIZE;
        let mut data = diagonal_tree(num_items, node_size);
        // Node 21 is the last node of the level above the leaves.
        let node = NodeItem::from_bytes(&data[21 * 40..22 * 40])?;
        assert_eq!(node.offset, 310);
        set_offset(&mut data, 21, 0);

        // Five items at the end of the diagonal that the node does not cover.
        let from = if node.min_x > 150.0 { 10.5 } else { 250.5 };
        let apart = [from, from, from + 4.0, from + 4.0];
        assert!(!NodeItem::bounds(apart[0], apart[1], apart[2], apart[3]).intersects(&node));

        for (query, visits_the_node) in [(apart, false), (EVERYTHING, true)] {
            let [min_x, min_y, max_x, max_y] = query;
            let tree = PackedRTree::from_buf(&mut &data[..], num_items, node_size)?;
            let found = tree.search(min_x, min_y, max_x, max_y);
            let found_in_stream = PackedRTree::stream_search(
                &mut Cursor::new(&data),
                num_items,
                node_size,
                min_x,
                min_y,
                max_x,
                max_y,
            );
            if visits_the_node {
                assert_invalid_index(found, "search");
                assert_invalid_index(found_in_stream, "stream_search");
            } else {
                assert_eq!(found?.len(), 5);
                assert_eq!(found_in_stream?.len(), 5);
            }
        }
        Ok(())
    }

    #[cfg(feature = "http")]
    mod http_search {
        use super::*;
        use crate::http_range_client::{HttpError, Result as HttpResult};
        use bytes::Bytes;

        struct MemoryClient(Vec<u8>);

        impl AsyncHttpRangeClient for MemoryClient {
            async fn get_range(&self, _url: &str, range: &str) -> HttpResult<Bytes> {
                let (begin, end) = range
                    .strip_prefix("bytes=")
                    .and_then(|r| r.split_once('-'))
                    .map(|(b, e)| (b.parse::<usize>().unwrap(), e.parse::<usize>().unwrap()))
                    .expect("well formed range");
                if begin >= self.0.len() {
                    return Err(HttpError::HttpStatus(416));
                }
                let end = min(end, self.0.len() - 1);
                Ok(Bytes::copy_from_slice(&self.0[begin..=end]))
            }

            async fn head_response_header(
                &self,
                _url: &str,
                _header: &str,
            ) -> HttpResult<Option<String>> {
                Ok(None)
            }
        }

        async fn search_everything(
            tree_data: &[u8],
            num_items: usize,
        ) -> crate::Result<Vec<HttpSearchResultItem>> {
            let client = MemoryClient(tree_data.to_vec());
            let mut client = AsyncBufferedHttpRangeClient::with(client, "memory://index");
            let [min_x, min_y, max_x, max_y] = EVERYTHING;
            PackedRTree::http_stream_search(
                &mut client,
                0,
                num_items,
                PackedRTree::DEFAULT_NODE_SIZE,
                min_x,
                min_y,
                max_x,
                max_y,
                256 * 1024,
            )
            .await
        }

        #[tokio::test]
        async fn finds_every_item_of_a_sound_index() {
            for num_items in [1usize, 16, 17, 19, 300, 4097] {
                let data = diagonal_tree(num_items, PackedRTree::DEFAULT_NODE_SIZE);
                let found = search_everything(&data, num_items).await.unwrap();
                assert_eq!(found.len(), num_items, "{num_items} items");
            }
        }

        // Regression: `http_stream_search` used the same unchecked offset to choose the nodes
        // to request, so a wrong one returned nodes of another level as features, or overflowed
        // on the way to the request.
        #[tokio::test]
        async fn rejects_a_branch_offset_that_is_not_the_first_child() {
            for (num_items, data, what) in trees_with_a_wrong_branch_offset() {
                assert_invalid_index(search_everything(&data, num_items).await, &what);
            }
        }
    }
}
