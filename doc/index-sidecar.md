# FlatGeobuf attribute index sidecar (draft)

Status: draft. Optional extension. The `.fgb` format is unchanged, and a reader
that ignores the sidecar remains conforming.

## 1. Scope

Version 1 defines B-tree indexes on one column or on several columns (composite
indexes, section 8.1), and trigram indexes on one column. Partial indexes are
not included.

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
  columns: [string] (required); // Header column names. Trigram: exactly one. BTree: one or more, see 8.1
  normalization: Normalization;
  unique: bool = false;         // BTree only: every key has exactly one feature
  offset: ulong;                // Blob start, relative to the blob section
  length: ulong;                // Blob length
  root_offset: ulong;           // Root page position in bytes from the blob start
  root_length: ulong;           // Root page size in bytes
  height: ubyte;                // Number of page levels from root to leaf
  upper_length: ulong;          // Combined size of all internal pages, see section 7
}

table Directory {
  indexes: [Index] (required);
}

root_type Directory;
```

## 4. Binding to the data file

The sidecar stores feature offsets into one specific version of the data file, but
it does not identify that version, and a reader cannot detect a mismatch. Keeping
the two files in step is the responsibility of whoever produces and publishes
them: a data file and its sidecar MUST be written, replaced and deleted together,
and a publisher MUST regenerate or remove the sidecar whenever the data file
changes.

Queries on a sidecar that does not match its data file can miss features or return
the wrong ones. Readers that evaluate the actual predicate on each fetched feature
(see section 9) remove wrong matches, but cannot find missing ones.

## 5. Columns

- A column name MUST match exactly one column in `Header.columns`.
- The columns of one index MUST be different from each other.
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

- Pages are written root first: the root page, then each internal level from the
  top down, then the leaf pages, then the posting lists. Pages of one level are
  contiguous and in key order. `root_offset` is therefore 0 in this version, but
  readers MUST use the field.
- `upper_length` is the combined size of all internal pages, which together form
  the first `upper_length` bytes of the blob. It is 0 if the root is a leaf.
- A page is `u32 n` followed by `n` entries. `n` is at least 1.
- Writers SHOULD target a page size of 8 to 16 KiB; the examples use 8 KiB. Page
  sizes are not stored, and readers MUST NOT assume one. An entry larger than the
  target is allowed.
  Internal pages MUST hold at least 2 entries, except the last page of a level.
- Each key appears in exactly one leaf entry.
- The reader starts at the root page, given by `root_offset` and `root_length`.
- Pages do not record their type. A page at level `height`, counting the root as
  level 1, is a leaf; pages above it are internal. With `height` = 1 the root is a
  leaf.
- An empty index has no pages: `height`, `root_offset`, `root_length` and
  `upper_length` are 0.

Entry: `varint key_length`, key bytes, value.

| Page     | Value |
|----------|-------|
| Internal | `varint child_offset` (relative to the blob), `varint child_length`. The key is the first key of the child |
| Leaf     | `varint count`, then if `count` = 1: `varint feature_offset`; else `varint list_offset` (relative to the blob), `varint list_length` |

A posting list holds `count` feature offsets in ascending order: the first as a
varint, each following one as a varint difference (> 0) from the previous one.
Posting lists are stored after the leaf pages.

A range scan locates the first and last leaf page. The bytes between them are
consecutive pages and can be read in one request.

### Example (informative)

A unique B-tree on an `Int` column `parcel_id`, with `height` = 2,
`root_offset` = 0, `root_length` = 60 and `upper_length` = 60. Sizes are
illustrative.

| Blob position | Page   | Content |
|---------------|--------|---------|
| 0             | root   | (1000 -> 60, 8000), (2000 -> 8060, 8000), (3000 -> 16060, 8000) |
| 60            | leaf 1 | keys 1000-1999 |
| 8060          | leaf 2 | keys 2000-2999 |
| 16060         | leaf 3 | keys 3000-3999 |

Lookup of `parcel_id` = 2345:

1. Read the first 60 bytes of the blob. This is level 1 of 2, so an internal page.
2. The last key not above 2345 is 2000. Read 8000 bytes at blob position 8060.
3. This is level 2 of 2, so a leaf. The entry for 2345 holds the feature offset.
4. Read the feature from the data file.

A reader that keeps the internal pages in memory skips step 1 for later lookups.

### Reading strategy (informative)

- **Opening.** A reader SHOULD request the first 4096 bytes of the sidecar (a
  source returns fewer bytes only at the end of the file). When the directory is
  small this is the only request, and it also delivers the start of the first
  blob, which is the root page of the first index. If the directory is larger, one
  more request completes it.
- **Internal pages.** Because they are the first `upper_length` bytes of the
  blob, one request can fetch all of them. That costs one round trip and keeps
  later lookups to one request (the leaf) plus the feature read, but it reads
  `upper_length` bytes up front, which is large for long keys: the pages of an
  index on 36 byte keys can take hundreds of KiB. A reader SHOULD therefore fetch
  all of them at once only when `upper_length` is small (the readers in this
  repository use 64 KiB), and otherwise read one page per level along the paths
  it needs, one batch per level, starting from the root page. In either case it
  SHOULD keep the internal pages it has read in memory across queries, within a
  budget. Walking down saves bytes and costs one more round trip per level on a
  cold lookup; a reader that expects few lookups on a slow link may prefer it
  even for small trees.
- **Limiting results.** The number of matches is not bounded by the format: a key that occurs in
  most features has a posting list that lists most of the file, and a short substring selects
  most of the file, so that reading the matching features costs as much as a scan. A reader
  SHOULD stop at a limit by default, 100 in the readers of this repository, and let the caller
  raise it or remove it. Offsets are in ascending order and each posting list is a sequence of
  varints, so the first `n` offsets of a list are in its first `n * 10` bytes at most, and a
  reader needs to read no more than that. To tell the caller that the result was cut, a reader
  can look for one more than the limit. A range query reads leaf pages in key order and can stop
  once it has enough offsets, so a cut result holds the offsets of the smallest keys. Candidates
  of a substring query may contain false positives, so a limit applies to the features that
  were checked and found to match, not to the candidates, unless the pattern is exactly 3 code
  points long and has a single trigram.
- **Several conditions.** A reader that combines indexes SHOULD NOT read every posting list in
  full when a limit applies: for a few common values that is megabytes of index to find 100
  features. The count of a key is in its leaf entry, so the lists can be ranked without reading
  them. A reader can read the short ones and intersect them, and check the remaining conditions
  on the features it fetches, taking the offsets from the start of the shortest list because they
  are in file order. A feature check MUST compare values the way the index does: build the key of
  the value found in the feature as the writer builds the key of an indexed value (section 8,
  including `-0` and NaN for floats and the instant for DateTime) and compare the key bytes, and
  MUST NOT convert 64 bit integers to a floating point number first. A feature without a value
  for the column is in no index and fails the condition. The Rust crate does this in
  `index_sidecar::select` and the TypeScript package in the `where` option.
- **Parallel requests.** Requests that do not depend on each other MAY be issued
  together. A multi-key query, such as the trigram lookups of a substring query,
  can descend all keys level by level with one batch of requests per level, and
  fetch the posting lists it needs in one batch.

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

### 8.1 Composite B-tree keys

A B-tree with two or more entries in `columns` is a composite index: one tree whose
keys combine the values of its columns, in the order of `columns`. A tree with one
column is not a composite index and uses the keys above, unchanged.

The key of a feature is the concatenation of one component for each of the leading
columns that the feature has a value for. The key ends at the first column without a
value, and later values are not part of it. A feature without a value for the first
column is not indexed. Keys are ordered as unsigned bytes. Because a component is
self delimiting, a feature that has the same values in the first `k` columns as another
has a key that starts with the same bytes, and the key of a feature that ends there
is a prefix of the other.

| Column type | Component | Order |
|-------------|-----------|-------|
| Bool        | 1 byte, 0 or 1 | numeric |
| Byte, Short, Int, Long | 1, 2, 4, 8 bytes, big endian, two's complement with the top bit inverted | signed |
| UByte, UShort, UInt, ULong | 1, 2, 4, 8 bytes, big endian | unsigned |
| Float, Double | 4, 8 bytes: the IEEE 754 bits after the normalization of the table above (`-0.0` and NaN), as a big endian unsigned integer, with the top bit inverted if the sign bit is 0 and all bits inverted if it is 1 | numeric, NaN last |
| String      | UTF-8 with each `00` byte replaced by `00 FF`, followed by `00 01` | unsigned bytewise |
| DateTime    | i64 seconds, big endian with the top bit inverted, then u32 nanoseconds, big endian (12 bytes) | by instant |
| Json, Binary | not supported | |

A reader that finds the features whose first `k` columns equal given values reads the
keys that start with the `k` components of those values: a range from the key of the
components to the next byte string that does not start with them. If it also has a range
on the next column, it reads the keys that start with the `k` components and continue with
a component in the range. A key that ends after the `k` components has no value for that
column and is not in the range. With `unique`, every key occurs once, including a key that
ends early.

A feature appears in an index of columns `A, B` for `A` alone as well as for `A` and `B`,
so one index answers queries on the leading columns. It cannot answer a query that gives
`B` without `A`.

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
2. Look up its trigrams, which can be done together (see the reading strategy in
   section 7). A missing trigram means there is no match.
3. Intersect posting lists, preferably starting with the lowest `count`. A reader
   MAY skip lists. Each entry gives the `count` and the byte length of its list
   before the list is fetched, so a reader can stop once fetching another list
   would cost more than reading the remaining candidate features.
   The counts of the trigrams of one pattern bound the number of candidates but
   do not predict it, because the trigrams of a word occur together. A reader
   that compares the index with scanning the data file SHOULD therefore decide
   from the candidate count after fetching the rarest list, not from the counts
   alone.
4. Read each candidate feature and evaluate the actual predicate.

The index serves case sensitive and case insensitive (SimpleCaseFold) substring
queries. Step 4 decides which.

## 10. Combining indexes

Results from several indexes, and from the spatial index, are sets of feature
offsets and can be intersected or united by the reader.

## 11. Compatibility

- A reader MUST skip an `Index` with an unknown `type` or `normalization`, or
  with a number of columns it does not support. A reader that supports only one
  column therefore skips composite indexes, and a writer that wants the queries on
  such a reader to be served can add single column indexes beside them.
- Several indexes MAY cover the same column if `type` or `normalization` differ.
- A change that alters which features or keys an index contains MUST use a new
  `type` or `normalization` value. A new field alone is not sufficient, because
  older readers would ignore it and return incomplete results. This applies to
  accent removal, padding and partial indexes.

Accent removal can therefore be added later as a new `normalization` value.
Older readers skip such an index. A writer can include a `SimpleCaseFold` index
beside it for them.
