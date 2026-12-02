# FlatGeobuf attribute index sidecar (draft)

Status: draft. Optional extension. The `.fgb` format is unchanged, and a reader
that ignores the sidecar remains conforming.

## 1. Scope

Version 1 defines single column B-tree and trigram indexes. Composite and
partial indexes are not included.

## 2. Naming

The sidecar name is the data file name with `.fgx` appended:
`parcels.fgb` -> `parcels.fgb.fgx`. Readers SHOULD also accept an explicit
path or URL. All indexes for a data file are stored in one sidecar.

## 3. File layout

All integers are little-endian. "varint" is unsigned LEB128, at most 64 bits.

| Part      | Content |
|-----------|---------|
| Magic     | 8 bytes: `66 67 78 01 66 67 78 00`. Byte 3 is the major version, byte 7 the patch level |
| Directory | Size-prefixed (u32) FlatBuffers `Directory` |
| Blobs     | Index blobs. "Blob section" starts directly after the directory |

```fbs
namespace FlatGeobuf.Fgx;

enum IndexType : ubyte { Unknown = 0, BTree = 1, Trigram = 2 }

enum Normalization : ubyte { Exact = 0, SimpleCaseFold = 1 }

table Index {
  type: IndexType;
  columns: [string] (required); // Header column names. Version 1: exactly one
  normalization: Normalization;
  unique: bool = false;         // BTree only: every key has exactly one feature
  offset: ulong;                // Blob start, relative to the blob section
  length: ulong;                // Blob length
  root_offset: ulong;           // Root page position in bytes from the blob start
  root_length: ulong;           // Root page size in bytes
  height: ubyte;                // Number of page levels from root to leaf
}

table Directory {
  data_size: ulong;                   // Size of the data file in bytes
  header_sha256: [ubyte] (required);  // SHA-256 of magic bytes and header
  data_sha256: [ubyte] (required);    // SHA-256 of the whole data file
  indexes: [Index] (required);
}

root_type Directory;
```

## 4. Binding to the data file

`header_sha256` covers the data file from byte 0 to the end of the header (magic
bytes, header size prefix and header). `data_sha256` covers the whole data file.

A reader MUST NOT use the sidecar if `data_size` or `header_sha256` differs from
the data file. A reader MAY also verify `data_sha256`, and MUST NOT use the
sidecar if that verification fails. A reader that does not verify it cannot
detect a rewrite that keeps both `data_size` and the header. Publishers MUST
regenerate or remove the sidecar whenever the data file changes.

## 5. Columns

- A column name MUST match exactly one column in `Header.columns`.
- Files where a feature overrides the schema (`Feature.columns`) cannot be
  indexed.
- A feature without a value for the column is not indexed.
- If a feature repeats the column, the writer MUST fail.

## 6. Feature references

A feature is referenced by the byte offset of its size prefix, relative to the
start of the feature section. This is the same base as in the spatial index. A
spatial index is not required.

## 7. Tree

Both index types use the same static tree.

- Leaf pages are written first, contiguous and in key order. Each internal level
  follows, ending with the root.
- A page is `u32 n` followed by `n` entries. `n` is at least 1.
- The target page size is 8 KiB. An entry larger than the target is allowed.
  Internal pages MUST hold at least 2 entries, except the last page of a level.
- Each key appears in exactly one leaf entry.
- The reader starts at the root page, given by `root_offset` and `root_length`.
- Pages do not record their type. A page at level `height`, counting the root as
  level 1, is a leaf; pages above it are internal. With `height` = 1 the root is a
  leaf.
- An empty index has no pages: `height`, `root_offset` and `root_length` are 0.

Entry: `varint key_length`, key bytes, value.

| Page     | Value |
|----------|-------|
| Internal | `varint child_offset` (relative to the blob), `varint child_length`. The key is the first key of the child |
| Leaf     | `varint count`, then if `count` = 1: `varint feature_offset`; else `varint list_offset` (relative to the blob), `varint list_length` |

A posting list holds `count` feature offsets in ascending order: the first as a
varint, each following one as a varint difference (> 0) from the previous one.
Posting lists are stored after the root page.

A range scan locates the first and last leaf page. The bytes between them are
consecutive pages and can be read in one request.

### Example (informative)

A unique B-tree on an `Int` column `parcel_id`, with `height` = 2,
`root_offset` = 24000 and `root_length` = 60. Sizes are illustrative.

| Blob position | Page   | Content |
|---------------|--------|---------|
| 0             | leaf 1 | keys 1000-1999 |
| 8000          | leaf 2 | keys 2000-2999 |
| 16000         | leaf 3 | keys 3000-3999 |
| 24000         | root   | (1000 -> 0, 8000), (2000 -> 8000, 8000), (3000 -> 16000, 8000) |

Lookup of `parcel_id` = 2345:

1. Read 60 bytes at blob position 24000. This is level 1 of 2, so an internal page.
2. The last key not above 2345 is 2000. Read 8000 bytes at blob position 8000.
3. This is level 2 of 2, so a leaf. The entry for 2345 holds the feature offset.
4. Read the feature from the data file.

## 8. B-tree keys

| Column type | Key bytes | Order |
|-------------|-----------|-------|
| Bool        | 1 byte, 0 or 1 | numeric |
| Byte, Short, Int, Long | 1, 2, 4, 8 bytes, two's complement | signed |
| UByte, UShort, UInt, ULong | 1, 2, 4, 8 bytes | unsigned |
| Float, Double | 4, 8 bytes, IEEE 754 | numeric; `-0.0` is stored as `+0.0`; all NaN are stored as the quiet NaN `7FC00000` / `7FF8000000000000`, equal to each other and greater than `+inf` |
| String      | UTF-8, not truncated | unsigned bytewise |
| DateTime    | i64 seconds since 1970-01-01T00:00:00Z, u32 nanoseconds | by instant |
| Json, Binary | not supported | |

A DateTime without a time zone is read as UTC. The writer MUST fail on a value it
cannot parse, or with more than nanosecond precision.

B-tree indexes use `normalization = Exact`.

## 9. Trigram index

- `String` columns only. `normalization = SimpleCaseFold`.
- SimpleCaseFold maps each code point using the entries with status `C` and `S`
  in `CaseFolding.txt` of Unicode 17.0.0. No other normalization is applied, so
  composed and decomposed forms are different.
- Keys are all sequences of 3 consecutive code points of the normalized value,
  encoded as UTF-8, ordered bytewise. No padding is added.
- A feature appears at most once in a posting list.

Query for a substring:

1. Normalize the pattern. If it has fewer than 3 code points, the index cannot
   be used.
2. Look up its trigrams. A missing trigram means there is no match.
3. Intersect posting lists, preferably starting with the lowest `count`. A reader
   MAY skip lists.
4. Read each candidate feature and evaluate the actual predicate.

The index serves case sensitive and case insensitive (SimpleCaseFold) substring
queries. Step 4 decides which.

## 10. Combining indexes

Results from several indexes, and from the spatial index, are sets of feature
offsets and can be intersected or united by the reader.

## 11. Compatibility

- A reader MUST skip an `Index` with an unknown `type` or `normalization`, or
  with a number of columns it does not support.
- Several indexes MAY cover the same column if `type` or `normalization` differ.
- A change that alters which features or keys an index contains MUST use a new
  `type` or `normalization` value. A new field alone is not sufficient, because
  older readers would ignore it and return incomplete results. This applies to
  accent removal, padding and partial indexes.

Accent removal can therefore be added later as a new `normalization` value.
Older readers skip such an index. A writer can include a `SimpleCaseFold` index
beside it for them.
