# FlatGeobuf for JavaScript / TypeScript

## Building

### Prerequisites

You must have [`pnpm`](https://pnpm.io) installed.

### Install FlatGeobuf dependencies

    pnpm install

### Build

To compile the typescript into a javascript bundle

    pnpm build

See the `scripts` section in [package.json](../../package.json) for other actions.

## Writing a spatial index

Pass `spatialIndex: true` to the GeoJSON, generic, or OpenLayers serializer to enable bounding-box reads on the output.

```ts
const bytes = geojson.serialize(collection, { spatialIndex: true, crsCode: 4326 });
const features = geojson.deserialize(bytes, { rect: { minX: 2, minY: 48, maxX: 3, maxY: 49 } });
```

An indexed file stores features in Hilbert order. Every indexed feature needs a finite XY extent.
By default the writer preserves input order and omits the index.

## Seekable Zstandard

The GeoJSON API can read an externally produced, standard seekable-Zstandard
wrapper from bytes or a range-enabled URL. The wrapper leaves the FlatGeobuf
bytes unchanged. Create wrapped files with external seekable-Zstandard tooling.

```ts
import { geojson } from 'flatgeobuf';

const features = geojson.deserialize('https://example.com/data.fgb.zst', {
    rect: { minX: -106.88, minY: 36.75, maxX: -101.11, maxY: 41.24 },
    seekableZstd: true,
});
```

Indexed reads fetch only the seek-table, FlatGeobuf index, and frames needed for
the requested features. URL sources must support HTTP byte ranges and expose
the `Content-Range` response header for cross-origin requests.
When using a prebuilt browser bundle, serve the generated `zstd.wasm` file next
to the bundle.

## Attribute indexes (experimental)

A FlatGeobuf file can have an index sidecar next to it, `data.fgb.fgx`, which
holds B-tree indexes for equality and range queries and trigram indexes for
substring search. The format is a draft, see [doc/index-sidecar.md](../../doc/index-sidecar.md).
With a sidecar, a query fetches only the index pages it needs and the matching
features, instead of reading the whole file.

```ts
import { geojson } from 'flatgeobuf';

// The sidecar is read from the URL of the file with `.fgx` appended.
const features = geojson.deserialize('https://example.com/parcels.fgb', {
    where: {
        STATE: { eq: 'TX' },
        NAME: { contains: 'wash' }, // ignores case
        AREA: { gte: 1000, lt: 5000 },
    },
    // Optional: also filter spatially. Needs a spatial index in the data file.
    rect: { minX: -106.88, minY: 36.75, maxX: -101.11, maxY: 41.24 },
    // Optional: at most this many features, 100 by default. Called with true if there were more.
    limit: 100,
    truncatedFn: (truncated) => truncated && console.log('more features match'),
});
for await (const feature of features) console.log(feature.properties);
```

- **A query returns at most 100 features by default.** A broad condition, such as a very common
  value or a short substring, matches a large part of the file, and reading it costs about as
  much as downloading the file. Pass `limit` for another number, or `limit: Infinity` for all
  matches. `truncatedFn` is called once the result is complete, with `true` if more than `limit`
  features matched. It is not called if you stop reading early. `limit` without `where` is an error.
- The features returned are the first `limit` matches in file order, and they are returned in file
  order. The one exception is a single range condition (`gt`, `gte`, `lt`, `lte`): the index is then
  read only as far as the smallest values, so the result holds features with the smallest values,
  not the first in file order.
- Only the matches within the limit are read from the data file.
- With several conditions and a limit, the index lists are not all read in full, which for a few
  common values means megabytes. Lists of up to 1000 features (or `limit`) are read and
  intersected. Otherwise the shortest list of an `eq` or `contains` condition is read from its start
  in growing parts, and the other conditions are checked on the features that are fetched. If that
  needs more features than reading the lists would cost, the lists are read in full. The result is
  the same either way. A range condition is only used if all of it is small, because its list is
  ordered by key, not by position in the file. With `rect`, or with `limit: Infinity`, the lists
  are read in full.

- A column in `where` takes `eq`, or `contains`, or bounds (`gt` or `gte`, and `lt` or `lte`).
  All conditions must hold. A condition that is not understood throws, it is never ignored.
- `eq` and the bounds need a B-tree index on that column, `contains` a trigram index. The error
  for a missing index lists the indexes the sidecar has.
- A composite index, a B-tree on several columns such as `btree:KOMMUNE,MATRIKEL`, answers `eq`
  on its first columns and a range on the column after them, in one lookup instead of one per
  column and an intersection. `where: { KOMMUNE: { eq: 101 }, MATRIKEL: { eq: '12a' } }` uses it,
  and so does `KOMMUNE` alone. It is not an index of its columns: a query on `MATRIKEL` alone
  needs an index of its own, and a column that you also query alone should keep a single column
  index, which is cheaper for that query.
- Values: numbers for integer and float columns (`bigint` for 64 bit values beyond 2^53),
  booleans, strings, and strings or `Date` for DateTime columns.
- `contains` ignores case by Unicode simple case folding; pass `caseSensitive: true` to compare
  exactly. Patterns shorter than 3 characters cannot use the index. They are checked on the
  features that another condition or `rect` selected.
- `sidecar` gives another location: a URL, the sidecar bytes, or a range client. It is required
  when the input is a byte array.
- The `id` of a feature is its byte offset in the feature section, and the order of features is
  not defined. A stream input is not supported.
- The sidecar is not checked against the data file. Rebuild it whenever the file changes.

The lower level `SidecarReader` returns the offsets of the matching features without reading
them:

```ts
import { generic, SidecarReader } from 'flatgeobuf';

const { columns } = await generic.readMetadata('https://example.com/parcels.fgb');
const sidecar = await SidecarReader.open('https://example.com/parcels.fgb.fgx', columns);
const offsets = await sidecar.lookup('PARCEL_ID', 2345);
const inRange = await sidecar.range('AREA', { gte: 1000, lt: 5000 });
const candidates = await sidecar.substring('NAME', 'wash'); // undefined if too short

// A composite index on KOMMUNE, MATRIKEL: equality on the first columns, then a range.
const cols = ['KOMMUNE', 'MATRIKEL'];
const parcel = await sidecar.compositeScan(cols, [101, '12a']);
const municipality = await sidecar.compositeScan(cols, [101]);
const after = await sidecar.compositeScan(cols, [101], { gte: '12' });
```

These return at most `limit + 1` offsets, 101 by default, so that a longer result tells you it
was cut short, and they read only that much of the index. The third argument is the limit, and
`Infinity` returns everything: `sidecar.range('AREA', { gte: 1000 }, Infinity)`.

Build a sidecar with the Rust example `index_sidecar_write`:

    cargo run --release --features index-sidecar --example index_sidecar_write -- \
        parcels.fgb parcels.fgb.fgx unique:PARCEL_ID btree:AREA trigram:NAME btree:KOMMUNE,MATRIKEL

### Testing the examples locally.

The examples are hard coded to pull in the publicly released artifact.
If you'd like to test against your local changes, after running `pnpm build`,
update the `<script src=` tags in the examples.

For example:

```diff
diff --git a/examples/leaflet/filtered.html b/examples/leaflet/filtered.html
index 2e13dfc..da4b07e 100644
--- a/examples/leaflet/filtered.html
+++ b/examples/leaflet/filtered.html
@@ -4,7 +4,7 @@
     <link rel="stylesheet" href="/examples/site.css" />
     <script src="https://unpkg.com/underscore@1.13.6/underscore-min.js"></script>
     <script src="https://unpkg.com/leaflet@1.9.4/dist/leaflet.js"></script>
-    <script src="https://unpkg.com/flatgeobuf@4.3.3/dist/flatgeobuf-geojson.min.js"></script>
+    <script src="/dist/flatgeobuf-geojson.min.js"></script>
     <script src="https://unpkg.com/json-formatter-js@2.5.23/dist/json-formatter.umd.js"></script>
```

Serve the repo root with a static server that supports HTTP range requests, e.g. `npx http-server -p 8000 .`

Then, open the example in your browser. For example: `open http://localhost:8000/examples/leaflet/filtered.html`.
