// Composite (multi column) B-tree indexes, spec section 8.1. Results are compared with a scan of the
// rows the data file was generated from, and with the same query on single column indexes.
import { describe, expect, it } from 'vitest';
import { ColumnType } from '../flat-geobuf/column-type.js';
import { deserialize } from '../geojson.js';
import {
    cmpKeys,
    compositeBounds,
    compositeComponent,
    concatBytes,
    datetimeKey,
    type KeyBound,
    type KeyKind,
    type KeyValue,
    keyFromRaw,
    keyKindForColumn,
    prefixSuccessor,
} from './codec.js';
import { type RangeBounds, SidecarReader } from './reader.js';
import { buildDataset, type DatasetColumn } from './test-utils.js';
import { evaluateWhere, normalizeWhere, type Where } from './where.js';

const INF = Number.POSITIVE_INFINITY;

function rng(seed: number): () => number {
    let s = seed >>> 0;
    return () => {
        s = (Math.imul(s, 1664525) + 1013904223) >>> 0;
        return s / 2 ** 32;
    };
}

const bytes = (...b: number[]) => new Uint8Array(b);
const kind = (t: ColumnType) => keyKindForColumn(t) as KeyKind;
const enc = (s: string) => new TextEncoder().encode(s);

describe('composite key components', () => {
    /** Byte order of the components is the order of `cmpKeys`, for every pair of keys. */
    const check = (k: KeyKind, keys: Uint8Array[]) => {
        for (const a of keys) {
            for (const b of keys) {
                const bytewise = Buffer.compare(compositeComponent(k, a), compositeComponent(k, b));
                expect(Math.sign(bytewise), `${k.kind} ${a} ${b}`).toBe(Math.sign(cmpKeys(k, a, b)));
            }
        }
    };
    const le = (n: bigint, width: number) => {
        const out = new Uint8Array(width);
        for (let i = 0, x = BigInt.asUintN(width * 8, n); i < width; i++, x >>= 8n) out[i] = Number(x & 0xffn);
        return out;
    };

    it('orders integers, floats, booleans and instants like their keys', () => {
        check(
            kind(ColumnType.Long),
            [-(2n ** 63n), -300n, -1n, 0n, 1n, 255n, 256n, 2n ** 63n - 1n].map((v) => le(v, 8)),
        );
        check(
            kind(ColumnType.Short),
            [-32768n, -1n, 0n, 1n, 32767n].map((v) => le(v, 2)),
        );
        check(
            kind(ColumnType.ULong),
            [0n, 1n, 255n, 256n, 2n ** 64n - 1n].map((v) => le(v, 8)),
        );
        check(kind(ColumnType.Bool), [bytes(0), bytes(1)]);
        const f64 = [-INF, -1e300, -2.5, -0, 0, 1e-300, 2.5, INF, Number.NaN].map((v) => {
            const b = new Uint8Array(8);
            new DataView(b.buffer).setFloat64(0, v, true);
            return keyFromRaw(kind(ColumnType.Double), b);
        });
        check(kind(ColumnType.Double), f64);
        const f32 = [-INF, -2.5, 0, 1e-30, 2.5, INF, Number.NaN].map((v) => {
            const b = new Uint8Array(4);
            new DataView(b.buffer).setFloat32(0, v, true);
            return keyFromRaw(kind(ColumnType.Float), b);
        });
        check(kind(ColumnType.Float), f32);
        check(
            kind(ColumnType.DateTime),
            [
                '1969-12-31T23:59:59.5Z',
                '1970-01-01T00:00:00Z',
                '1970-01-01T00:00:00.000000001Z',
                '2020-01-01T00:00:00Z',
                '2262-04-11T23:47:16Z',
            ].map(datetimeKey),
        );
    });

    it('makes a string self delimiting, with zero bytes and when followed by another component', () => {
        const words = ['', 'a', 'a\0', 'a\0b', 'a\u0001', 'ab', 'b', '\0'].map(enc);
        const k = kind(ColumnType.String);
        for (const a of words) {
            for (const b of words) {
                const same = Buffer.compare(a, b) === 0;
                const ca = compositeComponent(k, a);
                const cb = compositeComponent(k, b);
                expect(Math.sign(Buffer.compare(ca, cb))).toBe(Math.sign(Buffer.compare(a, b)));
                for (const [x, y] of [
                    [0, 255],
                    [255, 0],
                    [7, 7],
                ]) {
                    if (!same) {
                        const ka = concatBytes(ca, bytes(x));
                        const kb = concatBytes(cb, bytes(y));
                        expect(Math.sign(Buffer.compare(ka, kb))).toBe(Math.sign(Buffer.compare(a, b)));
                    }
                }
                // No component is a prefix of another unless they are equal.
                expect(same || !Buffer.from(cb).subarray(0, ca.length).equals(Buffer.from(ca))).toBe(true);
            }
        }
    });

    it('gives the bytes the spec lists', () => {
        expect([...compositeComponent(kind(ColumnType.Int), bytes(0xfe, 0xff, 0xff, 0xff))]).toEqual([
            0x7f, 0xff, 0xff, 0xfe,
        ]);
        expect([...compositeComponent(kind(ColumnType.UShort), bytes(0x34, 0x12))]).toEqual([0x12, 0x34]);
        expect([...compositeComponent(kind(ColumnType.String), enc('a\0b'))]).toEqual([0x61, 0, 0xff, 0x62, 0, 1]);
        // 1.0 as a double is 3FF0 0000 0000 0000, the sign bit 0, so only the top bit is inverted.
        const one = new Uint8Array(8);
        new DataView(one.buffer).setFloat64(0, 1, true);
        expect([...compositeComponent(kind(ColumnType.Double), one)]).toEqual([0xbf, 0xf0, 0, 0, 0, 0, 0, 0]);
        const minusOne = new Uint8Array(8);
        new DataView(minusOne.buffer).setFloat64(0, -1, true);
        expect([...compositeComponent(kind(ColumnType.Double), minusOne)]).toEqual([
            0x40, 0x0f, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        ]);
    });

    it('finds the next string after a prefix', () => {
        expect([...(prefixSuccessor(enc('ab')) as Uint8Array)]).toEqual([...enc('ac')]);
        expect([...(prefixSuccessor(bytes(1, 0xff)) as Uint8Array)]).toEqual([2]);
        expect(prefixSuccessor(bytes(0xff, 0xff))).toBeUndefined();
        expect(prefixSuccessor(bytes())).toBeUndefined();
    });

    /** `compositeBounds` against a brute force over keys that continue after the range column. */
    it('selects exactly the keys of the query', () => {
        const vals = [0, 1, 2, 254, 255];
        const keys: number[][] = [];
        for (const a of vals) {
            keys.push([a]);
            for (const b of vals) {
                keys.push([a, b]);
                for (const c of [0, 255]) keys.push([a, b, c]);
            }
        }
        const cmp = (x: number[], y: number[]) => Buffer.compare(Buffer.from(x), Buffer.from(y));
        const inside = (k: number[], lo: KeyBound, hi: KeyBound) =>
            (!lo || (lo.inclusive ? cmp(k, [...lo.key]) >= 0 : cmp(k, [...lo.key]) > 0)) &&
            (!hi || (hi.inclusive ? cmp(k, [...hi.key]) <= 0 : cmp(k, [...hi.key]) < 0));
        const bounds: KeyBound[] = [
            undefined,
            ...vals.map((v) => ({ key: bytes(v), inclusive: true })),
            ...vals.map((v) => ({ key: bytes(v), inclusive: false })),
        ];
        for (const a of vals) {
            const prefix = bytes(a);
            const p = compositeBounds(prefix) as NonNullable<ReturnType<typeof compositeBounds>>;
            for (const k of keys) expect(inside(k, p.lo, p.hi), `prefix ${a} key ${k}`).toBe(k[0] === a);
            for (const l of bounds) {
                for (const h of bounds) {
                    const want = (k: number[]) =>
                        k.length >= 2 &&
                        k[0] === a &&
                        (!l || (l.inclusive ? k[1] >= l.key[0] : k[1] > l.key[0])) &&
                        (!h || (h.inclusive ? k[1] <= h.key[0] : k[1] < h.key[0]));
                    const r = compositeBounds(prefix, { lower: l, upper: h });
                    if (!r) {
                        expect(
                            keys.every((k) => !want(k)),
                            `${a} ${JSON.stringify(l)} ${JSON.stringify(h)}`,
                        ).toBe(true);
                    } else {
                        for (const k of keys) {
                            expect(
                                inside(k, r.lo, r.hi),
                                `prefix ${a} ${JSON.stringify(l)}..${JSON.stringify(h)} key ${k}`,
                            ).toBe(want(k));
                        }
                    }
                }
            }
        }
    });
});

type Row = {
    grp: number | null;
    name: string | null;
    num: number | null;
    when: string | null;
    id: number;
};

const COLUMNS: DatasetColumn[] = [
    { name: 'grp', type: ColumnType.Int },
    { name: 'name', type: ColumnType.String },
    { name: 'num', type: ColumnType.Int },
    { name: 'when', type: ColumnType.DateTime },
    { name: 'id', type: ColumnType.Int },
];

// Strings with zero bytes and shared prefixes, to check that components are delimited.
const NAMES = ['', 'a', 'a\0', 'a\0b', 'ab', 'b', '\0', '\u00e4', 'zz'];

function makeRows(n: number): Row[] {
    const r = rng(777);
    return Array.from({ length: n }, (_, i) => {
        const g = Math.floor(r() * 6) - 2;
        const nm = NAMES[Math.floor(r() * 9)];
        const nu = Math.floor(r() * 12) - 6;
        // A few rows lack the first column, more the second, more the third: shorter keys, or none.
        const miss = r();
        const day = 1 + Math.floor(r() * 5);
        return {
            grp: miss > 0.03 ? g : null,
            name: miss > 0.12 || miss < 0.03 ? nm : null,
            num: miss > 0.25 || miss < 0.12 ? nu : null,
            when: r() > 0.1 ? `2020-09-0${day}T00:00:00Z` : null,
            id: i,
        };
    });
}

const rows = makeRows(4000);
const COMPOSITES = [
    ['grp', 'name', 'num', 'when'],
    ['num', 'grp'],
];
const withComposite = buildDataset(COLUMNS, rows, COMPOSITES);
const singles: DatasetColumn[] = COLUMNS.map((c) => (c.name === 'id' ? c : { ...c, index: 'btree' as const }));
const withSingles = buildDataset(singles, rows);

const offsetOf = (id: number) => withComposite.features[id].offset;
const sorted = (a: number[]) => [...a].sort((x, y) => x - y);
const expected = (test: (r: Row) => boolean) => rows.filter(test).map((r) => offsetOf(r.id));

async function run(ds: typeof withComposite, where: Where, limit = INF): Promise<number[]> {
    const sidecar = await SidecarReader.open(ds.sidecar, ds.columns);
    const conds = normalizeWhere(where);
    const ev = await evaluateWhere(sidecar, conds, limit, limit !== INF);
    return ev.offsets ?? [];
}

describe('composite index reader', () => {
    it('lists the index with its columns, apart from single column indexes', async () => {
        const r = await SidecarReader.open(withComposite.sidecar, withComposite.columns);
        expect(r.indexes).toEqual([
            { column: 'grp', type: 'composite', unique: false, columns: ['grp', 'name', 'num', 'when'] },
            { column: 'num', type: 'composite', unique: false, columns: ['num', 'grp'] },
        ]);
        expect(r.compositeIndexes()).toEqual(COMPOSITES);
        expect(r.hasComposite(['num', 'grp'])).toBe(true);
        expect(r.hasComposite(['grp', 'num'])).toBe(false);
        expect(r.hasBtree('grp')).toBe(false);
        expect(r.hasBtree('num')).toBe(false);
        await expect(r.lookup('grp', 1)).rejects.toThrow(/no B-tree index on column "grp"/);
        await expect(r.range('num', {})).rejects.toThrow(/no B-tree index on column "num"/);
        await expect(r.eqCursor('grp', 1)).rejects.toThrow(/no B-tree index/);
        // The planner must not take a composite index for the index of its first column: a query on
        // a later column alone cannot use it, and says so instead of reading it as the wrong kind.
        await expect(evaluateWhere(r, normalizeWhere({ name: { eq: 'a' } }))).rejects.toThrow(/no B-tree index/);
        const s = await SidecarReader.open(withSingles.sidecar, withSingles.columns);
        expect(s.compositeIndexes()).toEqual([]);
    });

    it('scans a prefix of the columns exactly', async () => {
        const r = await SidecarReader.open(withComposite.sidecar, withComposite.columns);
        const cols = COMPOSITES[0];
        for (const g of [-2, 0, 3]) {
            expect(await r.compositeScan(cols, [g], undefined, INF), `grp ${g}`).toEqual(
                sorted(expected((x) => x.grp === g)),
            );
            for (const name of NAMES) {
                expect(await r.compositeScan(cols, [g, name], undefined, INF), `${g} ${JSON.stringify(name)}`).toEqual(
                    sorted(expected((x) => x.grp === g && x.name === name)),
                );
                for (const num of [-6, 0, 5]) {
                    expect(await r.compositeScan(cols, [g, name, num], undefined, INF)).toEqual(
                        sorted(expected((x) => x.grp === g && x.name === name && x.num === num)),
                    );
                }
            }
        }
        const when = '2020-09-03T00:00:00Z';
        expect(await r.compositeScan(cols, [1, 'a', 3, when], undefined, INF)).toEqual(
            sorted(expected((x) => x.grp === 1 && x.name === 'a' && x.num === 3 && x.when === when)),
        );
    });

    it('scans a range on the column after the equalities, for every kind of bound', async () => {
        const r = await SidecarReader.open(withComposite.sidecar, withComposite.columns);
        const lows: RangeBounds[] = [
            {},
            { gte: 'a' },
            { gt: 'a' },
            { gt: 'a\0' },
            { gte: 'ab' },
            { gte: 'zz' },
            { gt: '~' },
        ];
        const highs: RangeBounds[] = [{}, { lte: 'a' }, { lt: 'a' }, { lte: 'a\0b' }, { lt: 'b' }, { lte: 'zz' }];
        for (const g of [-1, 0, 2]) {
            for (const lo of lows) {
                for (const hi of highs) {
                    const b: RangeBounds = { ...lo, ...hi };
                    const got = await r.compositeScan(COMPOSITES[0], [g], b, INF);
                    const want = expected((x) => {
                        const n = x.name;
                        if (x.grp !== g || n === null) return false;
                        if (b.gte !== undefined && !(n >= b.gte)) return false;
                        if (b.gt !== undefined && !(n > b.gt)) return false;
                        if (b.lte !== undefined && !(n <= b.lte)) return false;
                        if (b.lt !== undefined && !(n < b.lt)) return false;
                        return true;
                    });
                    expect(got, `grp ${g} ${JSON.stringify(b)}`).toEqual(sorted(want));
                }
            }
        }
        // A range on the third column, after equalities on two with a string between.
        for (const name of ['a', 'a\0', '']) {
            const got = await r.compositeScan(COMPOSITES[0], [0, name], { gt: -3, lte: 2 }, INF);
            const want = expected((x) => x.grp === 0 && x.name === name && x.num !== null && x.num > -3 && x.num <= 2);
            expect(got, JSON.stringify(name)).toEqual(sorted(want));
        }
    });

    it('finds features without a later value by the prefix, and not by a range', async () => {
        const r = await SidecarReader.open(withComposite.sidecar, withComposite.columns);
        expect(rows.some((x) => x.grp !== null && x.name === null)).toBe(true);
        const prefix = await r.compositeScan(COMPOSITES[0], [1], undefined, INF);
        expect(prefix).toEqual(sorted(expected((x) => x.grp === 1)));
        const ranged = await r.compositeScan(COMPOSITES[0], [1], {}, INF);
        expect(ranged).toEqual(sorted(expected((x) => x.grp === 1 && x.name !== null)));
        expect(ranged.length).toBeLessThan(prefix.length);
    });

    it('applies a limit to the smallest keys and reads fewer entries', async () => {
        const r = await SidecarReader.open(withComposite.sidecar, withComposite.columns);
        const all = await r.compositeScan(COMPOSITES[0], [0], undefined, INF);
        expect(all.length).toBeGreaterThan(300);
        const few = await r.compositeScan(COMPOSITES[0], [0], undefined, 5);
        expect(few).toHaveLength(6);
        for (const o of few) expect(all).toContain(o);
        expect(few).toEqual(sorted(few));
    });

    it('rejects what it cannot answer', async () => {
        const r = await SidecarReader.open(withComposite.sidecar, withComposite.columns);
        await expect(r.compositeScan(['grp', 'num'], [0])).rejects.toThrow(/no composite B-tree index/);
        await expect(r.compositeScan(COMPOSITES[1], [0, 1, 2])).rejects.toThrow(/more values than/);
        await expect(r.compositeScan(COMPOSITES[1], [0, 1], {})).rejects.toThrow(/needs a column after/);
        await expect(r.compositeScan(COMPOSITES[1], ['x'])).rejects.toThrow(/does not match/);
        await expect(r.compositeEqCursor(COMPOSITES[1], [0])).rejects.toThrow(/every column/);
        await expect(r.compositeScan(COMPOSITES[0], [0], { gt: 'a', gte: 'a' })).rejects.toThrow(/both gt and gte/);
    });
});

describe('deserialize with composite indexes', () => {
    it('returns the features of the query, with the sidecar bytes given', async () => {
        const cases: [Where, (x: Row) => boolean][] = [
            [{ grp: { eq: 1 } }, (x) => x.grp === 1],
            [{ grp: { eq: 0 }, name: { eq: 'a' } }, (x) => x.grp === 0 && x.name === 'a'],
            [{ name: { eq: 'a\0' }, grp: { eq: 0 } }, (x) => x.grp === 0 && x.name === 'a\0'],
            [
                { grp: { eq: 0 }, name: { gte: 'a', lt: 'b' } },
                (x) => x.grp === 0 && x.name !== null && x.name >= 'a' && x.name < 'b',
            ],
            [{ num: { eq: 1 }, grp: { gt: -1 } }, (x) => x.num === 1 && x.grp !== null && x.grp > -1],
        ];
        for (const [where, test] of cases) {
            const out: number[] = [];
            const it = deserialize(withComposite.data, { where, sidecar: withComposite.sidecar, limit: INF });
            for await (const f of it) out.push(f.properties?.id as number);
            expect(
                out.sort((a, b) => a - b),
                JSON.stringify(where),
            ).toEqual(rows.filter(test).map((x) => x.id));
        }
    });

    it('cuts a scan of one composite index at the smallest keys, and says so', async () => {
        let truncated: boolean | undefined;
        const got: number[] = [];
        const it = deserialize(withComposite.data, {
            where: { grp: { eq: 0 } },
            sidecar: withComposite.sidecar,
            limit: 7,
            truncatedFn: (t: boolean) => {
                truncated = t;
            },
        });
        for await (const f of it) got.push(f.properties?.id as number);
        const all = rows.filter((x) => x.grp === 0).map((x) => x.id);
        expect(all.length).toBeGreaterThan(7);
        // The only condition is answered by one scan, so the result holds the features with the
        // smallest keys, in ascending offset order, as for a range on one column.
        expect(got).toHaveLength(7);
        for (const id of got) expect(all).toContain(id);
        expect(got).toEqual([...got].sort((a, b) => a - b));
        expect(truncated).toBe(true);
    });
});

describe('where with composite indexes', () => {
    const eq = (v: KeyValue) => ({ eq: v });

    it('answers equality on the first columns, in any order of the conditions', async () => {
        for (const g of [-2, 0, 3]) {
            for (const name of NAMES) {
                const want = sorted(expected((x) => x.grp === g && x.name === name));
                expect(sorted(await run(withComposite, { grp: eq(g), name: eq(name) }))).toEqual(want);
                expect(sorted(await run(withComposite, { name: eq(name), grp: eq(g) }))).toEqual(want);
            }
        }
    });

    it('answers a single condition with the composite index when there is no other index for it', async () => {
        expect(sorted(await run(withComposite, { grp: eq(1) }))).toEqual(sorted(expected((x) => x.grp === 1)));
        // `num` is the first column of the second index.
        expect(sorted(await run(withComposite, { num: eq(2) }))).toEqual(sorted(expected((x) => x.num === 2)));
    });

    it('answers equality with a range on the next column', async () => {
        const got = await run(withComposite, { grp: eq(0), name: { gte: 'a', lt: 'b' } });
        expect(sorted(got)).toEqual(
            sorted(expected((x) => x.grp === 0 && x.name !== null && x.name >= 'a' && x.name < 'b')),
        );
        const g2 = await run(withComposite, { num: eq(1), grp: { gte: -1, lt: 2 } });
        expect(sorted(g2)).toEqual(sorted(expected((x) => x.num === 1 && x.grp !== null && x.grp >= -1 && x.grp < 2)));
    });

    it('works through single column indexes for what the composite index does not answer', async () => {
        const mixed = buildDataset(
            COLUMNS.map((c) => (c.name === 'id' ? { ...c, index: 'btree' as const } : c)),
            rows,
            [['grp', 'name']],
        );
        const where: Where = { grp: eq(0), name: eq('a'), id: { gte: 0, lt: 2000 } };
        const got = await run(mixed, where);
        const want = expected((x) => x.grp === 0 && x.name === 'a' && x.id >= 0 && x.id < 2000);
        // A superset of the matches, checked on the features.
        for (const o of want) expect(got).toContain(o);
        // A condition on a column with no index at all is an error, as without composite indexes.
        const sidecar = await SidecarReader.open(withComposite.sidecar, withComposite.columns);
        await expect(evaluateWhere(sidecar, normalizeWhere({ grp: eq(0), id: eq(30) }))).rejects.toThrow(
            /no B-tree index/,
        );
    });

    it('reads fewer index bytes than the single column plan for a selective pair', async () => {
        const n = 30_000;
        const big = Array.from({ length: n }, (_, i) => ({
            grp: i % 40,
            name: ['x', 'y', 'z'][i % 3],
            num: null,
            when: null,
            id: i,
        })) as Row[];
        const composite = buildDataset(COLUMNS, big, [['grp', 'name']]);
        const single = buildDataset(
            COLUMNS.map((c) => (c.name === 'grp' || c.name === 'name' ? { ...c, index: 'btree' as const } : c)),
            big,
        );
        const where: Where = { grp: eq(7), name: eq('y') };
        const bytesOf = async (ds: typeof composite, limit: number) => {
            const sidecar = await SidecarReader.open(ds.sidecar, ds.columns);
            sidecar.resetStats();
            const ev = await evaluateWhere(sidecar, normalizeWhere(where), limit, limit !== INF);
            const found = ev.driver ? await ev.driver.cursor.take(INF) : (ev.offsets ?? []);
            return { found: found.length, ...sidecar.stats };
        };
        for (const limit of [INF, 100]) {
            const a = await bytesOf(composite, limit);
            const b = await bytesOf(single, limit);
            expect(a.bytes, `limit ${limit}: ${JSON.stringify(a)} vs ${JSON.stringify(b)}`).toBeLessThan(b.bytes);
            expect(a.requests).toBeLessThanOrEqual(b.requests);
        }
        const full = await run(composite, where);
        expect(full).toHaveLength(n / 120);
    });

    it('agrees with a scan on random queries at several limits', async () => {
        const r = rng(4242);
        const sidecar = await SidecarReader.open(withComposite.sidecar, withComposite.columns);
        for (let q = 0; q < 200; q++) {
            const g = Math.floor(r() * 6) - 2;
            const nm = NAMES[Math.floor(r() * 9)];
            const nu = Math.floor(r() * 12) - 6;
            const useName = r() < 0.7;
            const useNum = r() < 0.5;
            const limit = [INF, 3, 100][Math.floor(r() * 3)];
            const where: Where = { grp: eq(g) };
            if (useName) where.name = eq(nm);
            if (useNum) where.num = eq(nu);
            const want = expected((x) => x.grp === g && (!useName || x.name === nm) && (!useNum || x.num === nu));
            const conds = normalizeWhere(where);
            const ev = await evaluateWhere(sidecar, conds, limit, limit !== INF);
            // The composite index serves all the conditions, so the candidates are the matches.
            const got = ev.driver ? await ev.driver.cursor.take(INF) : (ev.offsets ?? []);
            if (limit === INF) {
                expect(sorted(got), JSON.stringify(where)).toEqual(sorted(want));
            } else {
                // Every candidate is a match, and there are enough of them to fill the limit.
                for (const o of got) expect(want, JSON.stringify(where)).toContain(o);
                expect(got.length, JSON.stringify(where)).toBeGreaterThanOrEqual(Math.min(want.length, limit));
            }
        }
    });
});
