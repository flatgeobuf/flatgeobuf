import * as flatbuffers from 'flatbuffers';
import type { ColumnMeta } from '../column-meta.js';
import { ColumnType } from '../flat-geobuf/column-type.js';
import { Directory } from '../flat-geobuf/fgx/directory.js';
import { IndexType } from '../flat-geobuf/fgx/index-type.js';
import { Normalization } from '../flat-geobuf/fgx/normalization.js';
import { HttpRangeClient, type RangeClient } from '../http-reader.js';
import {
    caseFoldCodePoints,
    cmpKeys,
    compositeBounds,
    compositeComponent,
    concatBytes,
    fail,
    type KeyBound,
    type KeyKind,
    type KeyValue,
    keyBound,
    keyFromQuery,
    keyKindForColumn,
    trigramKeys,
    withinBounds,
} from './codec.js';
import {
    type ChildEntry,
    decodeListPrefix,
    intersect,
    type LeafEntry,
    lastLe,
    MAX_OFFSET_VARINT,
    parseInternal,
    parseLeaf,
} from './tree.js';

/** Magic bytes of a sidecar: `fgx`, major version 1, `fgx`, patch level 0. The patch level is ignored. */
const MAGIC = [0x66, 0x67, 0x78, 0x01, 0x66, 0x67, 0x78];
/** Bytes requested first when opening, so the directory usually arrives in one request. */
const OPEN_PREFIX = 4096;
const MAX_DIRECTORY = 16 * 1024 * 1024;
/** Largest single range read, a guard against corrupt lengths. */
const MAX_READ = 64 * 1024 * 1024;
/** Merged requests do not grow beyond this. */
const MAX_SPAN = 16 * 1024 * 1024;
/** Posting lists closer together than this share one request. */
const COALESCE_GAP = 4096;
/** All internal pages are fetched at once, with one request, when they take at most this many bytes. */
const EAGER_UPPER_MAX = 64 * 1024;
/** Internal pages that are fetched one by one are kept in memory up to this many bytes per index. */
const UPPER_CACHE_MAX = 4 * 1024 * 1024;
/** Requests of one batch that are in flight at once. */
const MAX_CONCURRENT = 8;
/**
 * The number of results of a query after which the readers stop, unless the caller asks for more.
 * A query that has more matches returns `limit + 1` of them, so the caller can tell that it was cut
 * short. A very common key or a very short substring would otherwise select most of the file.
 */
export const DEFAULT_LIMIT = 100;
/** Leaf and internal pages fetched per round by a query with a limit, until it has enough entries. */
const LIMITED_PAGES_PER_ROUND = 4;
/** Posting lists fetched per round after the rarest one. */
const LIST_BATCH = 4;
/**
 * A further posting list is only fetched if it is shorter than this many bytes per remaining
 * candidate, because reading a candidate feature costs about that much. Not tuned: against a local
 * server that adds 10 to 150 ms per request, values from 128 to 32768 gave the same times on the
 * substring queries tried.
 */
const FEATURE_COST_BYTES = 512;

export type { KeyValue } from './codec.js';

/** Where an index sidecar is read from: a URL, the bytes themselves or a range client. */
export type SidecarSource = string | Uint8Array | RangeClient;

/**
 * Which kind of lookup an index serves. A `composite` index is a B-tree on several columns, see
 * section 8.1 of the format. It is not an index of its columns: `hasBtree` is false for them.
 */
export type SidecarIndexType = 'btree' | 'trigram' | 'composite';

export interface SidecarIndexInfo {
    /** The column, or the first column of a composite index. */
    column: string;
    type: SidecarIndexType;
    /** B-tree only: every key has exactly one feature. */
    unique: boolean;
    /** All columns of a composite index, in order. */
    columns?: string[];
}

/** Requests made to the sidecar. A round is a batch of requests issued together. */
export interface SidecarStats {
    requests: number;
    bytes: number;
    rounds: number;
}

/**
 * The posting list of one key, of which a prefix can be read: its size is known without reading it.
 * Offsets are ascending, so a prefix holds the features that come first in the file.
 */
export interface ListCursor {
    /** Number of features in the list. */
    count: number;
    /** Bytes of the list, 0 for a key of one feature, which is stored in the leaf. */
    listBytes: number;
    /** The first `n` offsets of the list, or all of them if there are fewer. Reads only that part. */
    take(n: number): Promise<number[]>;
}

/** Bounds of a range query on a B-tree index. At most one lower and one upper bound. */
export interface RangeBounds {
    gt?: KeyValue;
    gte?: KeyValue;
    lt?: KeyValue;
    lte?: KeyValue;
}

interface Idx extends SidecarIndexInfo {
    pos: number;
    kind: KeyKind;
    /** Key kind of each column of a composite index. */
    parts?: KeyKind[];
    offset: number;
    length: number;
    rootOffset: number;
    rootLength: number;
    height: number;
    upperLength: number;
    /** All internal pages, fetched once with one request, if they are small. */
    upper?: Promise<Uint8Array>;
    /** Internal pages fetched one by one, by offset, for a large index. */
    cache: Map<number, Promise<Uint8Array>>;
    cacheBytes: number;
}

type Range = readonly [offset: number, length: number];

class ArrayRangeClient implements RangeClient {
    constructor(private bytes: Uint8Array) {}

    async getRange(begin: number, length: number): Promise<ArrayBuffer> {
        return this.bytes.slice(begin, begin + length).buffer as ArrayBuffer;
    }
}

function toSafe(v: bigint, what: string): number {
    if (v > BigInt(Number.MAX_SAFE_INTEGER)) fail(`${what} is too large`);
    return Number(v);
}

function isRange(r: Range): boolean {
    return Number.isSafeInteger(r[0]) && Number.isSafeInteger(r[1]) && r[0] >= 0 && r[1] >= 0 && r[1] <= MAX_READ;
}

function checkLimit(limit: number): void {
    if (limit !== Number.POSITIVE_INFINITY && !(Number.isInteger(limit) && limit >= 1)) {
        fail(`limit must be a positive integer or Infinity, not ${String(limit)}`);
    }
}

/**
 * Reads an index sidecar (`data.fgb.fgx`): B-tree indexes for equality and range queries and
 * trigram indexes for substring queries. Results are feature offsets: byte offsets of features
 * in the feature section of the data file, ascending, which the readers can fetch.
 *
 * Independent requests are issued together. The pages above the leaves of each index are
 * fetched once and kept, so later lookups on the same index need one request for the leaf.
 */
export class SidecarReader {
    private stats_: SidecarStats = { requests: 0, bytes: 0, rounds: 0 };

    private constructor(
        private client: RangeClient,
        private prefix: Uint8Array,
        private complete: boolean,
        private blobStart: number,
        private indexes_: Idx[],
        private columns_: ColumnMeta[],
    ) {}

    /**
     * Open a sidecar. Takes one request if the directory fits in the first 4 KiB, otherwise two.
     *
     * The sidecar cannot be checked against the data file: keeping the two files in step is the
     * responsibility of whoever publishes them. Indexes of unknown kinds are skipped.
     *
     * @param source URL, bytes or range client of the sidecar
     * @param columns Columns of the data file header, which give the types of the indexed columns.
     *   May be a promise so the data file header and the sidecar can be fetched together.
     * @param nocache Disable caching, for URL sources
     * @param headers Additional HTTP headers, for URL sources
     * @param signal Abort the requests, for URL sources
     */
    static async open(
        source: SidecarSource,
        columns: ColumnMeta[] | null | Promise<ColumnMeta[] | null>,
        nocache = false,
        headers: HeadersInit = {},
        signal?: AbortSignal,
    ): Promise<SidecarReader> {
        const client: RangeClient =
            typeof source === 'string'
                ? new HttpRangeClient(source, nocache, headers, signal)
                : source instanceof Uint8Array
                  ? new ArrayRangeClient(source)
                  : source;
        const stats: SidecarStats = { requests: 0, bytes: 0, rounds: 1 };
        const [first, cols] = await Promise.all([client.getRange(0, OPEN_PREFIX, 'sidecar directory'), columns]);
        let prefix = new Uint8Array(first);
        stats.requests++;
        stats.bytes += prefix.length;
        if (prefix.length > OPEN_PREFIX) fail('the source ignored the range request');
        if (prefix.length < 12 || !MAGIC.every((b, i) => prefix[i] === b)) {
            fail('missing or unsupported sidecar magic bytes');
        }
        const dsize = new DataView(prefix.buffer, prefix.byteOffset, prefix.byteLength).getUint32(8, true);
        if (dsize < 8 || dsize > MAX_DIRECTORY) fail('illegal directory size');
        const need = 12 + dsize;
        let complete = prefix.length < OPEN_PREFIX;
        if (prefix.length < need) {
            if (complete) fail('truncated directory');
            const more = new Uint8Array(
                await client.getRange(prefix.length, need - prefix.length, 'sidecar directory'),
            );
            stats.requests++;
            stats.rounds++;
            stats.bytes += more.length;
            if (more.length !== need - prefix.length) fail('truncated directory');
            const joined = new Uint8Array(need);
            joined.set(prefix);
            joined.set(more, prefix.length);
            prefix = joined;
            complete = false;
        }
        const indexes = SidecarReader.parseDirectory(prefix.slice(8, need), dsize, cols ?? []);
        const reader = new SidecarReader(client, prefix, complete, need, indexes, cols ?? []);
        reader.stats_ = stats;
        return reader;
    }

    private static parseDirectory(buf: Uint8Array, dsize: number, columns: ColumnMeta[]): Idx[] {
        const out: Idx[] = [];
        try {
            const dir = Directory.getSizePrefixedRootAsDirectory(new flatbuffers.ByteBuffer(buf));
            const n = dir.indexesLength();
            if (n > dsize) fail('invalid directory');
            for (let i = 0; i < n; i++) {
                const ix = dir.indexes(i);
                if (!ix) fail('invalid directory');
                // The count comes from unverified bytes: a vector cannot hold more entries than the
                // directory has bytes.
                if (ix.columnsLength() > dsize) fail('invalid directory');
                const names: string[] = [];
                for (let c = 0; c < ix.columnsLength(); c++) names.push(ix.columns(c) as string);
                if (names.length === 0) continue;
                const column = names[0];
                // The type of each column. An index on a column the data file lacks, or that names a
                // column twice, is skipped.
                const cols = names.map((n) => columns.find((c) => c.name === n));
                if (cols.some((c) => !c) || names.some((n, a) => names.indexOf(n) !== a)) continue;
                const col = cols[0] as ColumnMeta;
                const t = ix.type();
                const nm = ix.normalization();
                let type: SidecarIndexType;
                let kind: KeyKind | undefined;
                let parts: KeyKind[] | undefined;
                if (t === IndexType.BTree && nm === Normalization.Exact && names.length > 1) {
                    type = 'composite';
                    const kinds = cols.map((c) => keyKindForColumn((c as ColumnMeta).type));
                    if (kinds.some((k) => !k)) continue;
                    parts = kinds as KeyKind[];
                    kind = { kind: 'composite' };
                } else if (names.length > 1) {
                    continue;
                } else if (t === IndexType.BTree && nm === Normalization.Exact) {
                    type = 'btree';
                    kind = keyKindForColumn(col.type);
                } else if (t === IndexType.Trigram && nm === Normalization.SimpleCaseFold) {
                    type = 'trigram';
                    kind = col.type === ColumnType.String ? { kind: 'utf8' } : undefined;
                } else {
                    continue;
                }
                if (!kind) continue;
                const length = toSafe(ix.length(), 'index length');
                const rootOffset = toSafe(ix.rootOffset(), 'root offset');
                const rootLength = toSafe(ix.rootLength(), 'root length');
                const upperLength = toSafe(ix.upperLength(), 'upper length');
                const height = ix.height();
                // An index without pages (height 0) has nothing to check.
                if (height > 0 && (rootLength === 0 || rootOffset + rootLength > length || upperLength > length)) {
                    fail('index root outside the index blob');
                }
                out.push({
                    pos: out.length,
                    column,
                    type,
                    unique: ix.unique(),
                    columns: type === 'composite' ? names : undefined,
                    parts,
                    kind,
                    offset: toSafe(ix.offset(), 'index offset'),
                    length,
                    rootOffset,
                    rootLength,
                    height,
                    upperLength,
                    cache: new Map(),
                    cacheBytes: 0,
                });
            }
        } catch (e) {
            if (e instanceof Error && e.name === 'SidecarError') throw e;
            return fail('invalid directory');
        }
        return out;
    }

    /** The indexes of this sidecar that this reader can use. */
    get indexes(): readonly SidecarIndexInfo[] {
        return this.indexes_.map(({ column, type, unique, columns }) =>
            columns ? { column, type, unique, columns } : { column, type, unique },
        );
    }

    get stats(): Readonly<SidecarStats> {
        return { ...this.stats_ };
    }

    resetStats(): void {
        this.stats_ = { requests: 0, bytes: 0, rounds: 0 };
    }

    /**
     * The key kind of the B-tree index on a column, or of the trigram index if `type` is
     * `'trigram'`.
     * @throws if the column has no such index, naming the indexes the sidecar has
     */
    indexKind(column: string, type: SidecarIndexType = 'btree'): KeyKind {
        return this.require(column, type).kind;
    }

    /**
     * The posting list of a key, to be read from its start in growing prefixes. Its size is known
     * from the leaf entry, so this reads no list.
     * @throws if the column has no B-tree index or the value does not fit its type
     */
    async eqCursor(column: string, value: KeyValue): Promise<ListCursor> {
        const idx = this.require(column, 'btree');
        const [entry] = await this.pointEntries(idx, [keyFromQuery(idx.kind, value)]);
        return this.cursor(idx, entry);
    }

    /** The key of the first `values.length` columns of a composite index, one value for each. */
    private compositePrefix(idx: Idx, values: readonly KeyValue[]): Uint8Array {
        const parts = idx.parts as KeyKind[];
        if (values.length > parts.length) fail('more values than the index has columns');
        return concatBytes(...values.map((v, k) => compositeComponent(parts[k], keyFromQuery(parts[k], v))));
    }

    /**
     * The posting list of the key that holds one value for each column of a composite B-tree, to
     * be read from its start. Its size is known from the leaf entry, so this reads no list.
     * @throws if there is no such composite index or a value does not fit its column
     */
    async compositeEqCursor(columns: readonly string[], values: readonly KeyValue[]): Promise<ListCursor> {
        const idx = this.requireComposite(columns);
        if (values.length !== columns.length) fail('a point lookup needs a value for every column of the index');
        const [entry] = await this.pointEntries(idx, [this.compositePrefix(idx, values)]);
        return this.cursor(idx, entry);
    }

    /**
     * Feature offsets of the features of a composite B-tree whose first columns equal `eq` and, if
     * `range` is given, whose next column is within it, ascending. If more than `limit` features
     * match, the result holds `limit + 1` of them, those with the smallest keys. Pass `Infinity` for
     * all of them.
     *
     * `columns` are all the columns of the index. `eq` holds a value for each of the first
     * `eq.length` of them, which can be none, and the range is on the column after those. A feature
     * without a value for a column that the query uses is not in the result.
     * @throws if there is no such composite index or a value does not fit its column
     */
    async compositeScan(
        columns: readonly string[],
        eq: readonly KeyValue[],
        range?: RangeBounds,
        limit: number = DEFAULT_LIMIT,
    ): Promise<number[]> {
        checkLimit(limit);
        const idx = this.requireComposite(columns);
        const prefix = this.compositePrefix(idx, eq);
        let bounds: ReturnType<typeof compositeBounds>;
        if (!range) bounds = compositeBounds(prefix);
        else {
            if (range.gt !== undefined && range.gte !== undefined) fail('both gt and gte given');
            if (range.lt !== undefined && range.lte !== undefined) fail('both lt and lte given');
            const kind = (idx.parts as KeyKind[])[eq.length];
            if (!kind) return fail('a range needs a column after the equality values');
            const one = (v: KeyValue | undefined, inclusive: boolean) =>
                v === undefined ? undefined : { key: compositeComponent(kind, keyFromQuery(kind, v)), inclusive };
            bounds = compositeBounds(prefix, {
                lower: one(range.gte ?? range.gt, range.gte !== undefined),
                upper: one(range.lte ?? range.lt, range.lte !== undefined),
            });
        }
        if (!bounds) return [];
        return this.scanKeys(idx, bounds.lo, bounds.hi, limit);
    }

    /**
     * The posting list of the rarest trigram of a pattern. Every feature that contains the pattern
     * is in it, so it is a superset of the candidates, in file order, from which a prefix can be
     * checked against the real predicate. Its count is zero if a trigram is not in the index, so no
     * feature can match. Undefined if the pattern has fewer than 3 code points.
     * @throws if the column has no trigram index
     */
    async trigramCursor(column: string, pattern: string): Promise<ListCursor | undefined> {
        const idx = this.require(column, 'trigram');
        if (caseFoldCodePoints(pattern).length < 3) return undefined;
        let rarest: LeafEntry | undefined;
        for (const e of await this.pointEntries(idx, trigramKeys(pattern))) {
            if (!e) return this.cursor(idx, undefined);
            if (!rarest || e.count < rarest.count) rarest = e;
        }
        return this.cursor(idx, rarest);
    }

    private cursor(idx: Idx, entry: LeafEntry | undefined): ListCursor {
        if (!entry) return { count: 0, listBytes: 0, take: async () => [] };
        return {
            count: entry.count,
            listBytes: entry.listLength ?? 0,
            take: async (n) => {
                const want = Math.min(n, entry.count);
                return want < 1 ? [] : (await this.entryLists(idx, [entry], [want]))[0];
            },
        };
    }

    /**
     * The key kind of a column of the data file, from its header, or undefined if the column is not
     * there or cannot be indexed by a B-tree. It does not need an index on the column.
     */
    columnKind(column: string): KeyKind | undefined {
        const col = this.columns_.find((c) => c.name === column);
        return col ? keyKindForColumn(col.type) : undefined;
    }

    hasBtree(column: string): boolean {
        return this.find(column, 'btree') !== undefined;
    }

    hasTrigram(column: string): boolean {
        return this.find(column, 'trigram') !== undefined;
    }

    /** True if there is a composite B-tree on exactly these columns, in this order. */
    hasComposite(columns: readonly string[]): boolean {
        return this.findComposite(columns) !== undefined;
    }

    /** The columns of each composite B-tree, in the order of the index. */
    compositeIndexes(): string[][] {
        return this.indexes_.flatMap((i) => (i.columns ? [[...i.columns]] : []));
    }

    private find(column: string, type: SidecarIndexType): Idx | undefined {
        return this.indexes_.find((i) => i.column === column && i.type === type && !i.columns);
    }

    private findComposite(columns: readonly string[]): Idx | undefined {
        return this.indexes_.find(
            (i) => i.columns && i.columns.length === columns.length && i.columns.every((c, k) => c === columns[k]),
        );
    }

    private requireComposite(columns: readonly string[]): Idx {
        const idx = this.findComposite(columns);
        if (idx) return idx;
        return fail(`no composite B-tree index on columns ${JSON.stringify(columns)}`);
    }

    private require(column: string, type: SidecarIndexType): Idx {
        const idx = this.find(column, type);
        if (idx) return idx;
        const have =
            this.indexes_
                .map((i) => (i.columns ? `${i.columns.join(' + ')} (composite)` : `${i.column} (${i.type})`))
                .join(', ') || 'none';
        return fail(
            `no ${type === 'btree' ? 'B-tree' : 'trigram'} index on column ${JSON.stringify(column)}; the sidecar has: ${have}`,
        );
    }

    private async fetch(start: number, length: number): Promise<Uint8Array> {
        const buf = new Uint8Array(await this.client.getRange(start, length, 'sidecar'));
        if (buf.length !== length) fail('short read from the sidecar source');
        this.stats_.requests++;
        this.stats_.bytes += length;
        return buf;
    }

    /**
     * Read ranges relative to the blob section as one batch. Ranges inside the bytes read when
     * opening cost nothing, and ranges closer together than `gap` share one request.
     */
    private async readMany(ranges: readonly Range[], gap = 0): Promise<Uint8Array[]> {
        const out: Uint8Array[] = new Array(ranges.length);
        const pending: { i: number; start: number; end: number }[] = [];
        for (let i = 0; i < ranges.length; i++) {
            if (!isRange(ranges[i])) fail('range read too large');
            const [offset, length] = ranges[i];
            const start = this.blobStart + offset;
            const end = start + length;
            if (length === 0) out[i] = new Uint8Array(0);
            else if (end <= this.prefix.length) out[i] = this.prefix.subarray(start, end);
            else if (this.complete) fail('range beyond the end of the sidecar');
            else pending.push({ i, start, end });
        }
        pending.sort((a, b) => a.start - b.start);
        const spans: { start: number; end: number; members: typeof pending }[] = [];
        for (const p of pending) {
            const last = spans[spans.length - 1];
            if (last && p.start <= last.end + gap && Math.max(last.end, p.end) - last.start <= MAX_SPAN) {
                last.end = Math.max(last.end, p.end);
                last.members.push(p);
            } else {
                spans.push({ start: p.start, end: p.end, members: [p] });
            }
        }
        // At most MAX_CONCURRENT requests at once; each group of them is one round.
        for (let from = 0; from < spans.length; from += MAX_CONCURRENT) {
            const group = spans.slice(from, from + MAX_CONCURRENT);
            this.stats_.rounds++;
            const bufs = await Promise.all(group.map((s) => this.fetch(s.start, s.end - s.start)));
            group.forEach((s, k) => {
                for (const m of s.members) out[m.i] = bufs[k].subarray(m.start - s.start, m.end - s.start);
            });
        }
        return out;
    }

    /**
     * Pages of an index, as ranges relative to its blob, in one batch.
     *
     * If all internal pages are small they are fetched once, with one request, and served from
     * memory. Otherwise only the pages on the paths that are looked up are fetched, one batch per
     * level, and internal pages are kept in memory up to a budget, so the top of the tree is paid
     * for once however many lookups follow.
     */
    private async pages(idx: Idx, pages: readonly Range[]): Promise<Uint8Array[]> {
        const inside = ([o, l]: Range) => o + l <= idx.upperLength;
        if (idx.upperLength > 0 && idx.upperLength <= EAGER_UPPER_MAX && pages.some(inside)) {
            idx.upper ??= this.readMany([[idx.offset, idx.upperLength]]).then((r) => r[0]);
            let upper: Uint8Array;
            try {
                upper = await idx.upper;
            } catch (e) {
                idx.upper = undefined;
                throw e;
            }
            const missing: number[] = [];
            const out: Uint8Array[] = new Array(pages.length);
            pages.forEach((p, i) => {
                if (inside(p)) out[i] = upper.subarray(p[0], p[0] + p[1]);
                else missing.push(i);
            });
            (await this.readMany(missing.map((i) => [idx.offset + pages[i][0], pages[i][1]] as Range))).forEach(
                (b, k) => {
                    out[missing[k]] = b;
                },
            );
            return out;
        }
        const waits: Promise<Uint8Array>[] = new Array(pages.length);
        const missing: number[] = [];
        pages.forEach((p, i) => {
            const cached = inside(p) ? idx.cache.get(p[0]) : undefined;
            if (cached) waits[i] = cached;
            else missing.push(i);
        });
        if (missing.length > 0) {
            const fetched = this.readMany(missing.map((i) => [idx.offset + pages[i][0], pages[i][1]] as Range));
            missing.forEach((i, k) => {
                const page = fetched.then((b) => b[k]);
                waits[i] = page;
                const [offset, length] = pages[i];
                // Concurrent lookups share the request of a page that is on its way.
                if (inside(pages[i]) && idx.cacheBytes + length <= UPPER_CACHE_MAX) {
                    idx.cache.set(offset, page);
                    idx.cacheBytes += length;
                    page.catch(() => {
                        if (idx.cache.get(offset) === page) {
                            idx.cache.delete(offset);
                            idx.cacheBytes -= length;
                        }
                    });
                }
            });
        }
        return Promise.all(waits);
    }

    /** Leaf entries for several keys, descending all keys together: one batch per level. */
    private async pointEntries(idx: Idx, keys: Uint8Array[]): Promise<(LeafEntry | undefined)[]> {
        const out: (LeafEntry | undefined)[] = new Array(keys.length).fill(undefined);
        if (idx.height === 0) return out;
        let cur: (Range | undefined)[] = keys.map(() => [idx.rootOffset, idx.rootLength] as Range);
        for (let level = 1; level <= idx.height; level++) {
            const pageIds = new Map<string, number>();
            const pages: Range[] = [];
            for (const c of cur) {
                if (c && !pageIds.has(`${c[0]}:${c[1]}`)) {
                    pageIds.set(`${c[0]}:${c[1]}`, pages.length);
                    pages.push(c);
                }
            }
            if (pages.length === 0) break;
            const bufs = await this.pages(idx, pages);
            if (level === idx.height) {
                const parsed = bufs.map((b) => parseLeaf(b, idx.kind, idx.length));
                cur.forEach((c, k) => {
                    if (!c) return;
                    const entries = parsed[pageIds.get(`${c[0]}:${c[1]}`) as number];
                    const i = lowerBound(entries, idx.kind, keys[k]);
                    if (i < entries.length && cmpKeys(idx.kind, entries[i].key, keys[k]) === 0) out[k] = entries[i];
                });
            } else {
                const parsed = bufs.map((b) => parseInternal(b, idx.kind, idx.length));
                cur = cur.map((c, k) => {
                    if (!c) return undefined;
                    const ch = parsed[pageIds.get(`${c[0]}:${c[1]}`) as number];
                    const i = lastLe(ch, idx.kind, keys[k]);
                    return i < 0 ? undefined : ([ch[i].offset, ch[i].length] as Range);
                });
            }
        }
        return out;
    }

    /** Feature offsets of several entries, with all posting lists fetched as one batch. */
    /**
     * The posting lists of leaf entries. With `wanted`, only the first `wanted[i]` offsets of the
     * list of entry `i` are read, which for a long list is a small part of its bytes.
     */
    private async entryLists(idx: Idx, entries: readonly LeafEntry[], wanted?: readonly number[]): Promise<number[][]> {
        const out: number[][] = new Array(entries.length);
        const ranges: Range[] = [];
        const slot: number[] = [];
        entries.forEach((e, i) => {
            if (e.inline !== undefined) out[i] = [e.inline];
            else {
                const n = wanted?.[i] ?? e.count;
                const bytes = Math.min(e.listLength as number, n * MAX_OFFSET_VARINT);
                ranges.push([idx.offset + (e.listOffset as number), bytes]);
                slot.push(i);
            }
        });
        (await this.readMany(ranges, COALESCE_GAP)).forEach((b, k) => {
            const i = slot[k];
            out[i] = decodeListPrefix(b, entries[i].count, wanted?.[i] ?? entries[i].count);
        });
        return out;
    }

    /**
     * Feature offsets of the features whose column equals `value`, ascending. If more than `limit`
     * features match, the result holds the first `limit + 1` of them and only that part of the list
     * is read. Pass `Infinity` for all of them.
     * @throws if the column has no B-tree index or the value does not fit its type
     */
    async lookup(column: string, value: KeyValue, limit: number = DEFAULT_LIMIT): Promise<number[]> {
        checkLimit(limit);
        const idx = this.require(column, 'btree');
        const key = keyFromQuery(idx.kind, value);
        const [entry] = await this.pointEntries(idx, [key]);
        return entry ? (await this.entryLists(idx, [entry], [limit + 1]))[0] : [];
    }

    /**
     * Feature offsets of the features whose column lies within the bounds, ascending. If more than
     * `limit` features match, the result holds `limit + 1` of them, those with the smallest keys,
     * and the pages and lists beyond them are not read. Pass `Infinity` for all of them.
     * @throws if the column has no B-tree index or a value does not fit its type
     */
    async range(column: string, bounds: RangeBounds, limit: number = DEFAULT_LIMIT): Promise<number[]> {
        checkLimit(limit);
        const idx = this.require(column, 'btree');
        if (bounds.gt !== undefined && bounds.gte !== undefined) fail('both gt and gte given');
        if (bounds.lt !== undefined && bounds.lte !== undefined) fail('both lt and lte given');
        const lo = keyBound(idx.kind, bounds.gte ?? bounds.gt, bounds.gte !== undefined);
        const hi = keyBound(idx.kind, bounds.lte ?? bounds.lt, bounds.lte !== undefined);
        return this.scanKeys(idx, lo, hi, limit);
    }

    /** Offsets of the entries of an index whose key is within byte bounds, as for {@link range}. */
    private async scanKeys(idx: Idx, lo: KeyBound, hi: KeyBound, limit: number): Promise<number[]> {
        const want = limit + 1;
        if (idx.height === 0) return [];

        const within = (key: Uint8Array): boolean => withinBounds(idx.kind, key, lo, hi);

        // One batch per level; the leaf pages of a range are consecutive and share requests. With a
        // limit the pages are read in key order, a few per round, until there are enough entries.
        const perRound = Number.isFinite(want) ? LIMITED_PAGES_PER_ROUND : Number.POSITIVE_INFINITY;
        const entries: LeafEntry[] = [];
        let found = 0;
        const walk = async (level: Range[], lv: number): Promise<void> => {
            for (let from = 0; from < level.length && found < want; from += perRound) {
                const bufs = await this.pages(idx, level.slice(from, from + perRound));
                if (lv === idx.height) {
                    for (const b of bufs) {
                        for (const e of parseLeaf(b, idx.kind, idx.length)) {
                            if (within(e.key)) {
                                entries.push(e);
                                found += e.count;
                            }
                        }
                    }
                    continue;
                }
                const next: Range[] = [];
                for (const b of bufs) {
                    const ch: ChildEntry[] = parseInternal(b, idx.kind, idx.length);
                    const first = lo ? Math.max(lastLe(ch, idx.kind, lo.key), 0) : 0;
                    const last = hi ? lastLe(ch, idx.kind, hi.key) : ch.length - 1;
                    for (let i = first; i <= last; i++) next.push([ch[i].offset, ch[i].length]);
                }
                await walk(next, lv + 1);
            }
        };
        await walk([[idx.rootOffset, idx.rootLength]], 1);

        // The entries with the smallest keys that hold `want` offsets, and the part of the last list needed.
        const out: number[] = [];
        const lists: LeafEntry[] = [];
        const wanted: number[] = [];
        let taken = 0;
        for (const e of entries) {
            if (taken >= want) break;
            const n = Math.min(e.count, want - taken);
            taken += n;
            if (e.inline !== undefined) out.push(e.inline);
            else {
                lists.push(e);
                wanted.push(n);
            }
        }
        for (const l of await this.entryLists(idx, lists, wanted)) for (const o of l) out.push(o);
        out.sort((a, b) => a - b);
        return out.filter((o, i) => i === 0 || o !== out[i - 1]);
    }

    /**
     * Candidate feature offsets for a substring query on a String column with a trigram index,
     * ascending, or undefined if the pattern has fewer than 3 code points so the index cannot
     * be used. Candidates can be false positives: check the real predicate on each feature.
     *
     * At most `limit + 1` candidates are returned, the first ones in offset order. Because some
     * candidates are not matches, a short result does not mean the real matches were all found:
     * to get `limit` real matches, check candidates in chunks of the full list (`limit` `Infinity`),
     * as the `where` option does. For a pattern of 3 code points only the start of the one posting
     * list is read.
     *
     * All trigrams are looked up together, one batch per tree level. The rarest posting list is
     * fetched first; further lists only while they are cheaper than the candidates they remove.
     * @throws if the column has no trigram index
     */
    async substring(column: string, pattern: string, limit: number = DEFAULT_LIMIT): Promise<number[] | undefined> {
        checkLimit(limit);
        const idx = this.require(column, 'trigram');
        if (caseFoldCodePoints(pattern).length < 3) return undefined;
        const found = await this.pointEntries(idx, trigramKeys(pattern));
        const entries: LeafEntry[] = [];
        for (const e of found) {
            if (!e) return [];
            entries.push(e);
        }
        entries.sort((a, b) => a.count - b.count);
        if (entries.length === 1) return (await this.entryLists(idx, entries, [limit + 1]))[0];
        let cand = (await this.entryLists(idx, [entries[0]]))[0];
        let next = 1;
        while (next < entries.length && cand.length > 0) {
            const batch: LeafEntry[] = [];
            let worthwhile = true;
            while (next < entries.length && batch.length < LIST_BATCH) {
                if ((entries[next].listLength ?? 0) > cand.length * FEATURE_COST_BYTES) {
                    worthwhile = false;
                    break;
                }
                batch.push(entries[next++]);
            }
            for (const list of await this.entryLists(idx, batch)) cand = intersect(cand, list);
            if (!worthwhile) break;
        }
        return cand.slice(0, limit + 1);
    }
}

/** Index of the first entry whose key is at least `key`. */
function lowerBound(entries: LeafEntry[], kind: KeyKind, key: Uint8Array): number {
    let lo = 0;
    let hi = entries.length;
    while (lo < hi) {
        const mid = (lo + hi) >> 1;
        if (cmpKeys(kind, entries[mid].key, key) < 0) lo = mid + 1;
        else hi = mid;
    }
    return lo;
}
