# Changelog

## [7.2.1] - 2026-12-18

- [rust] Update dependencies. Dev dependencies: `rand` 0.10.5, `tokio` 1.54.2, `yocalhost` 0.6. The
  minimum versions of the regular dependencies are unchanged, and `flatbuffers` stays at 25.12.19.
  No change to the code or the API.

## [7.2.0] - 2026-12-18

- [rust] Experimental, `index-sidecar` feature: composite (multi column) B-tree indexes, see
  section 8.1 of `doc/index-sidecar.md`. `IndexSpec::composite_btree(&["A", "B"])` and
  `unique_composite_btree` build one tree over the combined values. `select` uses it for equality
  conditions on the first `k` columns and a range on the next, in one lookup instead of one per
  column and an intersection; `SidecarReader::composite_scan` does the same without a data file.
  Single column indexes are unchanged, and `IndexSpec::column: String` became
  `columns: Vec<String>`. A reader that supports one column per index skips a composite index, as
  the format requires. The `index_sidecar_write` example takes `btree:A,B`. The TypeScript package
  reads composite indexes too: `where` uses them, and `SidecarReader.compositeScan` reads them
  directly. (#562)

## [7.1.1] - 2026-12-11

- [rust] `FgbWriter::add_feature` and `add_feature_geom` now return an error, and do not add the
  feature, when its properties refer to a column that was not declared with `add_column`. Before,
  the properties were written without a column and the file could not be read back (reading its
  properties failed with "geometry format"). Code that declares its columns is not affected. The
  documentation examples now declare their columns. (#216)
- [rust] Fix `GeometryCollection` members that are `Polygon`, `MultiPoint`, `MultiLineString` or
  `MultiPolygon` being written corrupted: parts were split or lost, and a `MultiPolygon` member made
  the file unreadable. Features outside collections are written as before. Files written by earlier
  versions with such collections are still corrupted and need to be written again. (#557)
- [rust] The R-tree searches (`select_bbox`, `select_bbox_seq` and the HTTP reader) check the child
  offset of each index node they follow. A wrong offset in an otherwise sound file now gives an
  `Error::IO` with `InvalidData`, where it caused a panic or wrong results. Valid files are not
  affected. (#554)
- [rust] An HTTP server that answers `416 Range Not Satisfiable` to a prefetch past the end of a
  small file no longer breaks reading: the request is repeated once for just the bytes that are
  needed. (#338, #549)

## [7.1.0] - 2026-12-08

- [rust] Experimental attribute index sidecar behind the new `index-sidecar` feature, see
  `doc/index-sidecar.md`. The format is a draft and may change. `index_sidecar::write_sidecar` writes
  B-tree and trigram indexes for a data file, `SidecarReader` and `RangeFeatureFetcher` read them
  with range requests, and `index_sidecar::select` returns the features that satisfy several
  conditions (equality, range, substring) with a result limit, 100 by default in the readers.
  The examples `index_sidecar_write` and `index_sidecar_query` build a sidecar and run queries.
  Nothing changes for code that does not enable the feature.

## [7.0.0] - 2026-12-02

- [rust] **Breaking:** Adopt the async parts of [`http-range-client`](https://github.com/pka/http-range-client)
  into the crate as `flatgeobuf::http_range_client` (behind the `http` feature), and drop the dependency.
  The types are no longer the ones from the `http-range-client` crate, so code that implements
  `AsyncHttpRangeClient` or passes an `AsyncBufferedHttpRangeClient` to `HttpFgbReader::new`
  needs to change `use http_range_client::...` to `use flatgeobuf::http_range_client::...`.
  The blocking `HttpReader` / `SyncBufferedHttpRangeClient` / `ureq` APIs are not included.
- [rust] **Breaking:** Upgrade to `reqwest` 0.13. `reqwest::Client` is part of the public API
  (`HttpFgbReader<T = reqwest::Client>`), and the `default-tls` feature now uses `rustls`
  instead of the platform TLS library (native-tls).
- [rust] **Breaking:** Minimum supported Rust version is now 1.88 (it was declared as 1.85, but
  the dependency tree already required 1.88), and the crate uses edition 2024.
- [rust] **Breaking:** `AsyncHttpRangeClient` now uses native `async fn` in traits instead of the
  `async-trait` macro, which is removed as a dependency. Implementations must remove their
  `#[async_trait]` attribute and write plain `async fn`s (implementations using `#[async_trait]`
  fail to compile with E0195). The returned futures must be `Send`, except on `wasm32`.
- [rust] Upgrade to flatbuffers 25.12.19 (runtime and generated code). The generated code is now
  produced unmodified by `flatc` 25.12.19, and the hand-applied lifetime fixes are no longer needed.
  Files written by this version are byte-identical to those written by the previous version.
  The other FGB clients are not upgraded together with this.
- [rust] `HttpError` no longer depends on `thiserror`, and request logging no longer uses `read-logger`.
  Range requests are logged with the `log` crate at `debug` level, and reads at `trace` level.
- [rust] The crate now includes code licensed `MIT OR Apache-2.0` (see `src/http_range_client/`)

## [6.1.0] - 2026-12-02

- [rust] Harden R-tree read path against untrusted `features_count` preallocation (#507)
- [rust] Bound geometry part ends to the coordinate count (#542)
- [rust] Bound property reads to the feature's properties (#544)
- [rust] Reduce index writer memory use (#521)
- [rust] Speed up `FgbWriter::write` (#546)
- [rust] Hold features in memory on `wasm32-unknown-unknown` (#543)
- [rust] Fix remaining clippy warnings (#535)
- [rust] Upgrade deps

## [6.0.0] - 2025-12-28

- [rust] bump geozero (#475)
- [rust] Upgrade deps

## [5.0.0] - 2025-07-29

- [rust] Update to geo-traits 0.3.0 (#439)

## [4.6.0] - 2025-02-12

- [all]  Upgrade to flatbuffers 24.12.23 (#410)
- [rust] Allow downstream crates to choose TLS provider (#404)
- [rust] Expose `Seekable` and `NotSeekable` marker traits (#402)

## [4.5.0] - 2024-12-09

- [rust] Add `geo-traits` reader implementation (#392)

## [4.4.0] - 2024-09-26

- [rust] Upgrade to geozero 0.14

## [4.3.0] - 2024-08-16

- [all] Upgrade to flatbuffers 24.3.25 (#380)
- Update flatbuffers, reqwest, yocalhost (#378)
- Fix too-small request sizing after making a large request. (#376)

## [4.2.1] - 2024-06-17

- Fix WASM build for Rust (#366)

## [4.2.0] - 2024-05-28

- Fix "UnexpectedEof" error when bbox results includes first item.
- Upgrade to geozero 0.13.0

## [4.1.0] - 2024-02-24

- Potentially reduce requests for feature data by correctly including distance
  to the next feature in the index traversal in all cases.
- Fix HTTP 416 on webservers that don't support Range requests that extend
  beyond the end of the file. This was only applicable to bbox requests.
- Upgrade to geozero 0.12.0
- Make HttpFgbReader generic

## [4.0.0] - 2023-10-14

- Breaking: `select_all` and `select_bbox` now return a FeatureIter instead of a
  modified Self type.
- Ensure reading from tls is supported.
- Breaking: Added flatgeobuf::Error with more specific errors and use it where possible
  rather than geozero::GeozeroError.
- Added feature batching for HTTP client to optimize remote reading.

## [3.27.0] - 2023-08-28

- Fix: Columns of type `short` are now correctly 16 bit, previously they were
  considered to be 8 bits, resulting in unexpected overflow.
  - Note that this fix could cause newly appearing breaks in behavior if you
    have a legacy FGB file (written with version `<= 3.26.0`) which contains a
    `short` column, because all subsequent property columns would be
    incorrectly offset.
- Fix `size` inconsistency with `linestring_begin` (#287)
- Breaking: Remove lifetimes from FgbReader/FgbWriter
- FgbReader/FgbWriter as well as borrow, can now own their inner reader/writer
- Breaking: Replace pub dim field of FeatureWriter with constructor
- Bump deps & 2021 edition, reexports, clippy (#282)
- Upgrade to geozero 0.11

## [3.26.1] - 2023-07-19

- Fix inconsistent result ordering (#279)

## [3.26.0] - 2023-07-08

- Upgrade to geozero 0.10

## [3.25.0] - 2023-03-08

- Upgrade to Flatbuffers 23.1.21

## [3.24.0] - 2022-11-04

- Upgrade to Flatbuffers 22.10.26

## [0.8.0] - 2022-05-04

- Breaking: New create methods for FgbWriter, with or without options
- Optional conversion from single to multi geometry types
- Support reading files with undefined feature count
  - Breaking: features_count returns None if undefined
- Support for file reading without seek
- Make reader state types public
- Writer: Fix bounding boxes in index
- Writer: Reduced file size
- Update to geozero 0.9

## [0.7.0] - 2022-03-14

- Add explicit reader/writer state to avoid wrong API use
  - Breaking: select_all/select_bbox now return the reader struct
- Optional reading without FlatBuffers verification
- Handle empty columns in header in rust reader
- Support GeometryCollection in writer
- Update to geozero 0.8.0

## [0.6.2] - 2021-11-19

- Write support for basic geometry types
- Fix reading FGB without index or properties

## [0.6.1] - 2021-10-02

- Make all impl. lenient on magic bytes patch level (#146)

## [0.6.0] - 2021-09-01

- Update to Rust Flatbuffers 2.0 (#105)
- Verify Flatbuffers when reading
- Indicate correct license
- Use seek_bufread::BufReader in benches (#111)
- Drop driver trait impl
- Impl GeozeroDatasource for FgbReader
- Update to geozero 0.7
- Make http an optional feature

## [0.5.0] - 2021-02-26

- Disable default features of reqwest

## [0.4.1] - 2021-01-26

- Impl FeatureAccess traits
- Add property access functions
- Impl FallibleStreamingIterator

## [0.4.0] - 2022-12-24

- Rename HttpClient to HttpRangeClient
- Make smaller index requests, merging where possible
- Prefetch some index layers
- Fix crashing bug in HttpClient
- Log network usage (adds log crate)
- Avoid FlatBuffers panic caused by malicious header data (#86)
- Fix memory exhaustion with malicious header size (#85)
- Add fuzz target for feature reading
- Add fuzz target for the Rust crate. (#84)
- Additional metadata fields (#75)

## [0.3.4] - 2020-08-12

- Fix WASM build

## [0.3.3] - 2020-08-11

- Add support for triangle/polyhedralsurface/tin
- Add support for curve types
- Add support for GeometryCollection type

## [0.3.2] - 2020-05-11

- Rust API and index improvements (#54)

## [0.3.1] - 2020-04-05

- Rust FlatGeobuf reading via HTTP (#49)
- Add Rust docs URL and update README files (#48)

## [0.3.0] - 2020-03-20

- Rust implementation (#47)
