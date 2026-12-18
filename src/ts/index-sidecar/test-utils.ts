// Helpers for the index sidecar tests: a scan of a data file and a small sidecar writer that can
// produce layouts the Rust writer does not (tiny pages, deep trees, hand-made entries).
import * as flatbuffers from 'flatbuffers';
import { ArrayReader } from '../array-reader.js';
import type { ColumnMeta } from '../column-meta.js';
import { magicbytes, SIZE_PREFIX_LEN } from '../constants.js';
import type { ColumnType } from '../flat-geobuf/column-type.js';
import { Directory } from '../flat-geobuf/fgx/directory.js';
import { Index } from '../flat-geobuf/fgx/index.js';
import { IndexType } from '../flat-geobuf/fgx/index-type.js';
import { Normalization } from '../flat-geobuf/fgx/normalization.js';
import { GeometryType } from '../flat-geobuf/geometry-type.js';
import type { IProperties } from '../generic/feature.js';
import { buildFeature, parseProperties } from '../generic/feature.js';
import { buildHeader } from '../generic/featurecollection.js';
import type { IParsedGeometry } from '../generic/geometry.js';
import type { HeaderMeta } from '../header-meta.js';
import { calcTreeSize } from '../packedrtree.js';
import {
    cmpBytes,
    cmpKeys,
    compositeComponent,
    concatBytes,
    type KeyKind,
    type KeyValue,
    keyFromQuery,
    keyKindForColumn,
    trigramKeys,
} from './codec.js';

export interface ScannedFeature {
    /** Byte offset in the feature section, which is what an index stores. */
    offset: number;
    properties: IProperties;
}

/** All features of a data file, found by walking the feature section. Independent of any index. */
export function scanFeatures(data: Uint8Array): { columns: ColumnMeta[]; features: ScannedFeature[] } {
    const reader = ArrayReader.open(data);
    const header = reader.header;
    const view = new DataView(data.buffer, data.byteOffset, data.byteLength);
    const headerLength = view.getUint32(8, true);
    let at = 8 + SIZE_PREFIX_LEN + headerLength;
    if (header.indexNodeSize > 0) at += calcTreeSize(header.featuresCount, header.indexNodeSize);
    const start = at;
    const features: ScannedFeature[] = [];
    while (at < data.length) {
        const size = view.getUint32(at, true);
        const feature = reader.featureAt(at - start);
        features.push({ offset: at - start, properties: parseProperties(feature, header.columns) });
        at += 4 + size;
    }
    return { columns: header.columns ?? [], features };
}

export function varint(v: number): number[] {
    const out: number[] = [];
    let x = v;
    while (x >= 0x80) {
        out.push((x % 0x80) | 0x80);
        x = Math.floor(x / 0x80);
    }
    out.push(x);
    return out;
}

export interface TestEntry {
    key: Uint8Array;
    offsets: number[];
}

export interface TestIndex {
    column: string;
    type: 'btree' | 'trigram';
    kind: KeyKind;
    /** Entries in key order. */
    entries: TestEntry[];
    unique?: boolean;
    /** Entries per leaf page. */
    leafEntries?: number;
    /** Children per internal page. */
    fanout?: number;
    /** More column names after `column`, to make an index of several columns. */
    extraColumns?: string[];
    /** Leave out `column` too, to make an index with no columns. */
    noColumns?: boolean;
    /** Override the directory type or normalization, to make an index of an unknown kind. */
    rawType?: number;
    rawNormalization?: number;
}

function encodeList(offsets: number[]): number[] {
    const out: number[] = [];
    let prev = 0;
    offsets.forEach((o, i) => {
        out.push(...varint(i === 0 ? o : o - prev));
        prev = o;
    });
    return out;
}

interface Built {
    blob: Uint8Array;
    rootOffset: number;
    rootLength: number;
    height: number;
    upperLength: number;
}

/** Build the blob of one index, root page first, then internal levels top down, leaves, lists. */
function buildBlob(idx: TestIndex): Built {
    const { entries } = idx;
    if (entries.length === 0)
        return { blob: new Uint8Array(0), rootOffset: 0, rootLength: 0, height: 0, upperLength: 0 };
    const leafN = idx.leafEntries ?? 64;
    const fan = Math.max(idx.fanout ?? 16, 2);
    const chunk = <T>(a: T[], n: number): T[][] => {
        const out: T[][] = [];
        for (let i = 0; i < a.length; i += n) out.push(a.slice(i, i + n));
        return out;
    };
    const leaves = chunk(entries, leafN);
    // Levels bottom up, each a list of pages made of the first keys of the pages below.
    const levels: { firstKey: Uint8Array }[][] = [leaves.map((l) => ({ firstKey: l[0].key }))];
    while (levels[levels.length - 1].length > 1) {
        levels.push(chunk(levels[levels.length - 1], fan).map((c) => ({ firstKey: c[0].firstKey })));
    }
    const height = levels.length;
    // Page order in the blob: top level first. levelPages[0] is the root level.
    const order = levels.map((l) => l.length).reverse();
    // Positions are found by iterating, because varint widths depend on them.
    let sizes = order.map((n) => new Array(n).fill(0) as number[]);
    let starts: number[][] = [];
    let listBase = 0;
    let pages: number[][][] = [];
    for (let iter = 0; iter < 20; iter++) {
        starts = [];
        let pos = 0;
        for (const lv of sizes) {
            starts.push(lv.map((s) => (pos += s) - s));
        }
        listBase = pos;
        pages = [];
        // Internal levels, then leaves.
        for (let lv = 0; lv < height; lv++) {
            const lvPages: number[][] = [];
            const isLeaf = lv === height - 1;
            const count = order[lv];
            for (let p = 0; p < count; p++) {
                const body: number[] = [];
                let n = 0;
                if (isLeaf) {
                    const base = leaves.slice(0, p).reduce((a, l) => a + l.length, 0);
                    let listPos = listBase;
                    for (let i = 0; i < base; i++) {
                        if (entries[i].offsets.length > 1) listPos += encodeList(entries[i].offsets).length;
                    }
                    for (const e of leaves[p]) {
                        body.push(...varint(e.key.length), ...e.key, ...varint(e.offsets.length));
                        if (e.offsets.length === 1) body.push(...varint(e.offsets[0]));
                        else {
                            const list = encodeList(e.offsets);
                            body.push(...varint(listPos), ...varint(list.length));
                            listPos += list.length;
                        }
                        n++;
                    }
                } else {
                    // This page covers children from the level below it (levels index is reversed).
                    const below = height - 1 - (lv + 1);
                    const first = p * fan;
                    const kids = levels[below].slice(first, first + fan);
                    kids.forEach((k, i) => {
                        const childIdx = first + i;
                        body.push(
                            ...varint(k.firstKey.length),
                            ...k.firstKey,
                            ...varint(starts[lv + 1][childIdx]),
                            ...varint(sizes[lv + 1][childIdx] || 1),
                        );
                        n++;
                    });
                }
                lvPages.push([n & 255, (n >> 8) & 255, (n >> 16) & 255, (n >>> 24) & 255, ...body]);
            }
            pages.push(lvPages);
        }
        const next = pages.map((lv) => lv.map((pg) => pg.length));
        if (JSON.stringify(next) === JSON.stringify(sizes)) break;
        sizes = next;
    }
    const bytes: number[] = [];
    for (const lv of pages) for (const pg of lv) bytes.push(...pg);
    for (const e of entries) if (e.offsets.length > 1) bytes.push(...encodeList(e.offsets));
    // All pages above the leaves, which form the start of the blob.
    const upperLength = sizes.slice(0, height - 1).reduce((a, lv) => a + lv.reduce((x, y) => x + y, 0), 0);
    return { blob: new Uint8Array(bytes), rootOffset: 0, rootLength: sizes[0][0], height, upperLength };
}

/** Assemble a sidecar from hand-made indexes. */
export function buildSidecar(indexes: TestIndex[]): Uint8Array {
    const builder = new flatbuffers.Builder();
    const blobs = indexes.map(buildBlob);
    let blobStart = 0;
    const offsets = indexes.map((ix, i) => {
        const b = blobs[i];
        const names = ix.noColumns ? [] : [ix.column, ...(ix.extraColumns ?? [])];
        const columns = Index.createColumnsVector(
            builder,
            names.map((n) => builder.createString(n)),
        );
        Index.startIndex(builder);
        Index.addType(builder, ix.rawType ?? (ix.type === 'btree' ? IndexType.BTree : IndexType.Trigram));
        Index.addColumns(builder, columns);
        Index.addNormalization(
            builder,
            ix.rawNormalization ?? (ix.type === 'btree' ? Normalization.Exact : Normalization.SimpleCaseFold),
        );
        Index.addUnique(builder, ix.unique ?? false);
        Index.addOffset(builder, BigInt(blobStart));
        Index.addLength(builder, BigInt(b.blob.length));
        Index.addRootOffset(builder, BigInt(b.rootOffset));
        Index.addRootLength(builder, BigInt(b.rootLength));
        Index.addHeight(builder, b.height);
        Index.addUpperLength(builder, BigInt(b.upperLength));
        blobStart += b.blob.length;
        return Index.endIndex(builder);
    });
    const vec = Directory.createIndexesVector(builder, offsets);
    Directory.startDirectory(builder);
    Directory.addIndexes(builder, vec);
    builder.finishSizePrefixed(Directory.endDirectory(builder));
    const dir = builder.asUint8Array();
    const magic = [0x66, 0x67, 0x78, 0x01, 0x66, 0x67, 0x78, 0x00];
    const out = new Uint8Array(8 + dir.length + blobStart);
    out.set(magic);
    out.set(dir, 8);
    let at = 8 + dir.length;
    for (const b of blobs) {
        out.set(b.blob, at);
        at += b.blob.length;
    }
    return out;
}

/** One column of a generated dataset. */
export interface DatasetColumn {
    name: string;
    type: ColumnType;
    /** Build a B-tree index on it, or a trigram index for a String column. */
    index?: 'btree' | 'trigram';
}

/**
 * A data file of points without a spatial index, and a sidecar for it, made from the values the
 * rows were generated from. The sidecar keys come from `keyFromQuery`, so they are independent of
 * the code that reads values back out of a feature. A `null` value leaves the column out of the
 * feature, and so out of the indexes.
 */
export function buildDataset(
    columns: DatasetColumn[],
    rows: Record<string, unknown>[],
    /** Composite B-trees to build, each a list of column names in order. */
    composites: string[][] = [],
): { data: Uint8Array; sidecar: Uint8Array; columns: ColumnMeta[]; features: ScannedFeature[] } {
    const meta: ColumnMeta[] = columns.map((c) => ({
        name: c.name,
        type: c.type,
        title: null,
        description: null,
        width: -1,
        precision: -1,
        scale: -1,
        nullable: true,
        unique: false,
        primary_key: false,
    }));
    const header: HeaderMeta = {
        geometryType: GeometryType.Point,
        columns: meta,
        envelope: null,
        featuresCount: rows.length,
        indexNodeSize: 0,
        crs: null,
        title: null,
        description: null,
        metadata: null,
    };
    const head = buildHeader(header);
    const buffers = rows.map((row, i) =>
        buildFeature({ xy: [i, i], type: GeometryType.Point } as IParsedGeometry, row as IProperties, header),
    );
    const data = new Uint8Array(magicbytes.length + head.length + buffers.reduce((n, b) => n + b.length, 0));
    data.set(magicbytes);
    data.set(head, magicbytes.length);
    let at = magicbytes.length + head.length;
    for (const b of buffers) {
        data.set(b, at);
        at += b.length;
    }
    const { features } = scanFeatures(data);

    const indexes: TestIndex[] = [];
    for (const c of columns) {
        if (!c.index) continue;
        const kind = keyKindForColumn(c.type) as KeyKind;
        const byKey = new Map<string, { key: Uint8Array; offsets: number[] }>();
        const add = (key: Uint8Array, offset: number) => {
            const id = Array.from(key).join(',');
            const e = byKey.get(id) ?? { key, offsets: [] };
            if (e.offsets[e.offsets.length - 1] !== offset) e.offsets.push(offset);
            byKey.set(id, e);
        };
        rows.forEach((row, i) => {
            const v = row[c.name];
            if (v === null || v === undefined) return;
            if (c.index === 'trigram') for (const k of trigramKeys(v as string)) add(k, features[i].offset);
            else add(keyFromQuery(kind, v as KeyValue), features[i].offset);
        });
        const entries = [...byKey.values()].sort((a, b) =>
            c.index === 'trigram' ? cmpBytes(a.key, b.key) : cmpKeys(kind, a.key, b.key),
        );
        indexes.push({ column: c.name, type: c.index, kind, entries, leafEntries: 32, fanout: 8 });
    }
    for (const names of composites) {
        const kinds = names.map(
            (n) => keyKindForColumn(columns.find((c) => c.name === n)?.type as ColumnType) as KeyKind,
        );
        const byKey = new Map<string, { key: Uint8Array; offsets: number[] }>();
        rows.forEach((row, i) => {
            // The components of the leading columns the feature has a value for.
            const parts: Uint8Array[] = [];
            for (let k = 0; k < names.length; k++) {
                const v = row[names[k]];
                if (v === null || v === undefined) break;
                parts.push(compositeComponent(kinds[k], keyFromQuery(kinds[k], v as KeyValue)));
            }
            if (parts.length === 0) return;
            const key = concatBytes(...parts);
            const id = Array.from(key).join(',');
            const e = byKey.get(id) ?? { key, offsets: [] };
            e.offsets.push(features[i].offset);
            byKey.set(id, e);
        });
        const entries = [...byKey.values()].sort((a, b) => cmpBytes(a.key, b.key));
        indexes.push({
            column: names[0],
            extraColumns: names.slice(1),
            type: 'btree',
            kind: { kind: 'composite' },
            entries,
            leafEntries: 32,
            fanout: 8,
        });
    }
    return { data, sidecar: buildSidecar(indexes), columns: meta, features };
}
