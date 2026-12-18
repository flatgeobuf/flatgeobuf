import { readFileSync } from 'node:fs';
import * as flatbuffers from 'flatbuffers';
import { describe, expect, it } from 'vitest';
import { ArrayReader } from '../array-reader.js';
import type { ColumnMeta } from '../column-meta.js';
import { ColumnType } from '../flat-geobuf/column-type.js';
import { Directory } from '../flat-geobuf/fgx/directory.js';
import type { RangeClient } from '../http-reader.js';
import { caseFold, cmpKeys, keyFromQuery, keyKindForColumn, SidecarError, trigramKeys } from './codec.js';
import { SidecarReader } from './reader.js';
import { buildSidecar, scanFeatures, type TestIndex } from './test-utils.js';

const file = (name: string) => new Uint8Array(readFileSync(`test/data/${name}`));

function column(name: string, type: ColumnType): ColumnMeta {
    return {
        name,
        type,
        title: null,
        description: null,
        width: -1,
        precision: -1,
        scale: -1,
        nullable: true,
        unique: false,
        primary_key: false,
    };
}

/** A source over bytes that records every request. */
class Recording implements RangeClient {
    calls: [number, number][] = [];
    constructor(private bytes: Uint8Array) {}
    async getRange(begin: number, length: number): Promise<ArrayBuffer> {
        this.calls.push([begin, length]);
        return this.bytes.slice(begin, begin + length).buffer as ArrayBuffer;
    }
}

const sorted = (a: number[]) => [...a].sort((x, y) => x - y);

describe('sidecars written by the Rust implementation', () => {
    const countries = scanFeatures(file('countries.fgb'));
    const us = scanFeatures(file('UScounties.fgb'));
    const poly = scanFeatures(file('poly00.fgb'));

    const offsetsWhere = (s: ReturnType<typeof scanFeatures>, test: (p: Record<string, unknown>) => boolean) =>
        s.features.filter((f) => test(f.properties)).map((f) => f.offset);

    it('lists the usable indexes', async () => {
        const r = await SidecarReader.open(file('countries.fgb.fgx'), countries.columns);
        expect(r.indexes).toEqual([
            { column: 'id', type: 'btree', unique: true },
            { column: 'name', type: 'btree', unique: false },
            { column: 'name', type: 'trigram', unique: false },
        ]);
        expect(r.hasBtree('id')).toBe(true);
        expect(r.hasTrigram('id')).toBe(false);
        expect(r.hasTrigram('name')).toBe(true);
    });

    it('reads a composite index written by the Rust writer, beside the single column ones', async () => {
        // Written with `unique:id btree:name,id trigram:name`.
        const r = await SidecarReader.open(file('countries.composite.fgb.fgx'), countries.columns);
        expect(r.indexes).toEqual([
            { column: 'id', type: 'btree', unique: true },
            { column: 'name', type: 'composite', unique: false, columns: ['name', 'id'] },
            { column: 'name', type: 'trigram', unique: false },
        ]);
        // A composite index is not an index of its columns.
        expect(r.hasBtree('name')).toBe(false);
        expect(r.hasComposite(['name', 'id'])).toBe(true);
        expect(r.hasComposite(['id', 'name'])).toBe(false);
        for (const f of countries.features) {
            const name = f.properties.name as string;
            expect(await r.compositeScan(['name', 'id'], [name, f.properties.id as string])).toEqual([f.offset]);
            expect(await r.compositeScan(['name', 'id'], [name])).toEqual([f.offset]);
        }
        expect(await r.compositeScan(['name', 'id'], ['France', 'XXX'])).toEqual([]);
        for (const f of countries.features) {
            expect(await r.lookup('id', f.properties.id as string)).toEqual([f.offset]);
        }
        const withAnd = countries.features.filter((f) => /and/i.test(f.properties.name as string));
        expect(withAnd.length).toBeGreaterThan(0);
        const found = sorted((await r.substring('name', 'and')) ?? []);
        for (const f of withAnd) expect(found).toContain(f.offset);
    });

    it('looks up values, finding every feature and nothing else', async () => {
        const r = await SidecarReader.open(file('countries.fgb.fgx'), countries.columns);
        for (const f of countries.features) {
            expect(await r.lookup('id', f.properties.id as string)).toEqual([f.offset]);
            expect(await r.lookup('name', f.properties.name as string)).toEqual([f.offset]);
        }
        expect(await r.lookup('id', 'XXX')).toEqual([]);
        expect(await r.lookup('id', '')).toEqual([]);
        expect(await r.lookup('name', 'france')).toEqual([]);
    });

    it('answers range queries like a scan, for every kind of bound', async () => {
        const r = await SidecarReader.open(file('countries.fgb.fgx'), countries.columns);
        const names = countries.features.map((f) => f.properties.name as string);
        const probes = ['', 'A', 'Argentina', 'Chad', 'France', 'N', 'Zz', '\u00e9'];
        for (const a of probes) {
            for (const b of probes) {
                for (const [lo, hi] of [
                    ['gte', 'lt'],
                    ['gt', 'lte'],
                    ['gte', 'lte'],
                    ['gt', 'lt'],
                ] as const) {
                    const got = await r.range('name', { [lo]: a, [hi]: b }, Number.POSITIVE_INFINITY);
                    const want = offsetsWhere(countries, (p) => {
                        const n = p.name as string;
                        // Strings order bytewise, which equals code point order for these ASCII probes.
                        const okLo = lo === 'gte' ? n >= a : n > a;
                        const okHi = hi === 'lte' ? n <= b : n < b;
                        return okLo && okHi;
                    });
                    expect(got, `${lo} ${a} ${hi} ${b}`).toEqual(sorted(want));
                }
            }
        }
        expect((await r.range('name', {}, Number.POSITIVE_INFINITY)).length).toBe(names.length);
        expect((await r.range('name', { gte: 'M' }, Number.POSITIVE_INFINITY)).length).toBe(
            names.filter((n) => n >= 'M').length,
        );
        expect((await r.range('name', { lt: 'M' }, Number.POSITIVE_INFINITY)).length).toBe(
            names.filter((n) => n < 'M').length,
        );
    });

    it('finds substring candidates that include every true match, ignoring case', async () => {
        const r = await SidecarReader.open(file('countries.fgb.fgx'), countries.columns);
        for (const pattern of ['stan', 'STAN', 'land', 'ia', 'United', 'and', 'Rep', 'zzz', 'antarc', 'republic of']) {
            const cand = await r.substring('name', pattern, Number.POSITIVE_INFINITY);
            const want = offsetsWhere(countries, (p) => caseFold(p.name as string).includes(caseFold(pattern)));
            if (caseFold(pattern).length < 3) {
                expect(cand).toBeUndefined();
                continue;
            }
            expect(cand, pattern).toBeDefined();
            for (const o of want) expect(cand, `${pattern} misses ${o}`).toContain(o);
            expect(cand).toEqual(sorted(cand as number[]));
            // Candidates share every trigram of the pattern, so they are few for a selective pattern.
            if (pattern === 'zzz') expect(cand).toEqual([]);
        }
        expect(await r.substring('name', 'ab')).toBeUndefined();
        expect(await r.substring('name', '')).toBeUndefined();
        expect(await r.substring('name', '\u00e9\u00e9')).toBeUndefined();
    });

    it('reads multi-level trees and posting lists', async () => {
        const r = await SidecarReader.open(file('UScounties.fgb.fgx'), us.columns);
        for (const f of us.features.filter((_, i) => i % 37 === 0)) {
            expect(await r.lookup('FIPS', f.properties.FIPS as string)).toEqual([f.offset]);
        }
        // STATE has few keys with long posting lists.
        const tx = await r.lookup('STATE', 'TX', Number.POSITIVE_INFINITY);
        expect(tx).toEqual(sorted(offsetsWhere(us, (p) => p.STATE === 'TX')));
        expect(tx.length).toBeGreaterThan(200);
        const cand = (await r.substring('NAME', 'Washington', Number.POSITIVE_INFINITY)) as number[];
        const want = offsetsWhere(us, (p) => (p.NAME as string).includes('Washington'));
        expect(want.length).toBeGreaterThan(5);
        for (const o of want) expect(cand).toContain(o);
        const range = await r.range('FIPS', { gte: '48000', lt: '49000' }, Number.POSITIVE_INFINITY);
        expect(range).toEqual(
            sorted(offsetsWhere(us, (p) => (p.FIPS as string) >= '48000' && (p.FIPS as string) < '49000')),
        );
    });

    it('encodes the key of every column type as the Rust writer does', async () => {
        // One composite index over all 13 types, written by the Rust encoder. Finding the feature
        // through it with values given here means both sides make the same bytes for each type.
        const data = file('alldatatypes.fgb');
        const columns = ArrayReader.open(data).header.columns as ColumnMeta[];
        const r = await SidecarReader.open(file('alldatatypes.composite.fgb.fgx'), columns);
        const names = [
            'byte',
            'ubyte',
            'bool',
            'short',
            'ushort',
            'int',
            'uint',
            'long',
            'ulong',
            'float',
            'double',
            'string',
            'datetime',
        ];
        expect(r.compositeIndexes()).toEqual([names]);
        const values: (number | bigint | boolean | string)[] = [
            -1,
            255,
            true,
            -1,
            65535,
            -1,
            4294967295,
            -1n,
            18446744073709551615n,
            0,
            0,
            'X',
            '2020-02-29T12:34:56Z',
        ];
        // Every prefix of the columns finds the feature, so every component is read in turn.
        for (let n = 1; n <= names.length; n++) {
            expect(await r.compositeScan(names, values.slice(0, n)), names[n - 1]).toEqual([0]);
        }
        // A different value in any one place does not.
        const other: (number | bigint | boolean | string)[] = [
            1,
            254,
            false,
            1,
            1,
            1,
            1,
            1n,
            1n,
            1,
            1,
            'Y',
            '2020-02-29T12:34:57Z',
        ];
        for (let k = 0; k < names.length; k++) {
            const v = [...values];
            v[k] = other[k];
            expect(await r.compositeScan(names, v), names[k]).toEqual([]);
        }
        // A range on a column after equalities on the ones before it.
        expect(await r.compositeScan(names, values.slice(0, 5), { gte: 65535 }, Number.POSITIVE_INFINITY)).toEqual([]);
        expect(await r.compositeScan(names, values.slice(0, 4), { gte: 65535 }, Number.POSITIVE_INFINITY)).toEqual([0]);
    });

    it('reads every fixed width column type, with the values the Rust test file holds', async () => {
        const data = file('alldatatypes.fgb');
        const columns = ArrayReader.open(data).header.columns as ColumnMeta[];
        const r = await SidecarReader.open(file('alldatatypes.fgb.fgx'), columns);
        const hits: [string, number | bigint | boolean | string | Date][] = [
            ['byte', -1],
            ['ubyte', 255],
            ['bool', true],
            ['short', -1],
            ['ushort', 65535],
            ['int', -1],
            ['uint', 4294967295],
            ['long', -1n],
            ['ulong', 18446744073709551615n],
            ['float', 0],
            ['double', 0],
            ['string', 'X'],
            ['datetime', '2020-02-29T12:34:56Z'],
            ['datetime', new Date('2020-02-29T12:34:56Z')],
            ['datetime', '2020-02-29T14:34:56+02:00'],
            ['datetime', '2020-02-29T12:34:56'],
        ];
        for (const [name, value] of hits) expect(await r.lookup(name, value), `${name} ${String(value)}`).toEqual([0]);
        const misses: [string, number | bigint | boolean | string | Date][] = [
            ['byte', 1],
            ['ubyte', 254],
            ['bool', false],
            ['ulong', 18446744073709551614n],
            ['float', 1],
            ['string', 'x'],
            ['datetime', '2020-02-29T12:34:57Z'],
        ];
        for (const [name, value] of misses) expect(await r.lookup(name, value), `${name} ${String(value)}`).toEqual([]);
        expect(await r.range('ulong', { gt: 18446744073709551614n })).toEqual([0]);
        expect(await r.range('long', { lt: 0n })).toEqual([0]);
        expect(await r.range('long', { gte: 0n })).toEqual([]);
        // The trigram index on `string` is empty (the only value has one character).
        expect(r.hasTrigram('string')).toBe(true);
        expect(await r.substring('string', 'XXX')).toEqual([]);
        // A value of the wrong type is rejected, not silently coerced.
        await expect(r.lookup('byte', 'a')).rejects.toThrow(SidecarError);
        await expect(r.lookup('byte', 300)).rejects.toThrow(/out of range/);
        await expect(r.lookup('string', 1)).rejects.toThrow(/does not match/);
    });

    it('reads float columns exactly as stored', async () => {
        const columns = ArrayReader.open(file('poly00.fgb')).header.columns as ColumnMeta[];
        const r = await SidecarReader.open(file('poly00.fgb.fgx'), columns);
        for (const f of poly.features) {
            expect(await r.lookup('EAS_ID', f.properties.EAS_ID as number)).toEqual([f.offset]);
            expect(await r.lookup('AREA', f.properties.AREA as number)).toEqual([f.offset]);
        }
        const big = await r.range('AREA', { gt: 250000 }, Number.POSITIVE_INFINITY);
        expect(big).toEqual(sorted(offsetsWhere(poly, (p) => (p.AREA as number) > 250000)));
        for (const pattern of ['350434', '3504341', '043', '35043369']) {
            const cand = (await r.substring('PRFEDEA', pattern, Number.POSITIVE_INFINITY)) as number[];
            const want = offsetsWhere(poly, (p) => (p.PRFEDEA as string).includes(pattern));
            expect(want.length).toBeGreaterThan(0);
            for (const o of want) expect(cand, pattern).toContain(o);
        }
    });
});

describe('trees of every shape', () => {
    const intKind = keyKindForColumn(ColumnType.Int) as NonNullable<ReturnType<typeof keyKindForColumn>>;
    const strKind = keyKindForColumn(ColumnType.String) as NonNullable<ReturnType<typeof keyKindForColumn>>;

    // Pseudo random but reproducible.
    let seed = 12345;
    const rand = (n: number) => {
        seed = (seed * 1103515245 + 12345) & 0x7fffffff;
        return seed % n;
    };

    function makeInt(n: number, duplicates: boolean, leafEntries: number, fanout: number) {
        const values: number[] = [];
        for (let i = 0; i < n; i++) values.push(duplicates ? rand(Math.max(n / 4, 2)) * 3 - 100 : i * 3 - 100);
        const rows = values.map((v, i) => ({ v, offset: i * 40 + (i % 7) }));
        const keyOf = (v: number) => keyFromQuery(intKind, v);
        const grouped = new Map<number, number[]>();
        for (const r of rows) grouped.set(r.v, [...(grouped.get(r.v) ?? []), r.offset]);
        const entries = [...grouped.entries()]
            .map(([v, offsets]) => ({ key: keyOf(v), offsets: sorted(offsets) }))
            .sort((a, b) => cmpKeys(intKind, a.key, b.key));
        const index: TestIndex = { column: 'v', type: 'btree', kind: intKind, entries, leafEntries, fanout };
        return { rows, bytes: buildSidecar([index]), columns: [column('v', ColumnType.Int)] };
    }

    it.each([
        { n: 0, dup: false, leaf: 4, fan: 3 },
        { n: 1, dup: false, leaf: 4, fan: 3 },
        { n: 4, dup: false, leaf: 4, fan: 3 },
        { n: 5, dup: false, leaf: 4, fan: 3 },
        { n: 300, dup: false, leaf: 4, fan: 3 },
        { n: 2000, dup: true, leaf: 5, fan: 2 },
        { n: 2000, dup: true, leaf: 64, fan: 16 },
        { n: 700, dup: true, leaf: 1, fan: 2 },
    ])(
        'answers lookups and ranges like a scan: $n values, duplicates $dup, leaves of $leaf, fanout $fan',
        async (c) => {
            const { rows, bytes, columns } = makeInt(c.n, c.dup, c.leaf, c.fan);
            const r = await SidecarReader.open(bytes, columns);
            const lookup = (v: number) => sorted(rows.filter((x) => x.v === v).map((x) => x.offset));
            for (let i = 0; i < 60; i++) {
                const v = rand(Math.max(c.n, 2)) * 3 - 100 + (i % 3 === 0 ? 1 : 0);
                expect(await r.lookup('v', v, Number.POSITIVE_INFINITY), `lookup ${v}`).toEqual(lookup(v));
            }
            for (let i = 0; i < 40; i++) {
                const a = rand(Math.max(c.n, 2) * 3) - 120;
                const b = a + rand(300);
                for (const [lo, hi] of [
                    ['gte', 'lte'],
                    ['gt', 'lt'],
                    ['gte', 'lt'],
                ] as const) {
                    const got = await r.range('v', { [lo]: a, [hi]: b }, Number.POSITIVE_INFINITY);
                    const want = sorted(
                        rows
                            .filter((x) => (lo === 'gte' ? x.v >= a : x.v > a) && (hi === 'lte' ? x.v <= b : x.v < b))
                            .map((x) => x.offset),
                    );
                    expect(got, `${lo} ${a} ${hi} ${b}`).toEqual(want);
                }
            }
            expect(await r.range('v', {}, Number.POSITIVE_INFINITY)).toEqual(sorted(rows.map((x) => x.offset)));
            expect(await r.range('v', { gt: 5, lt: 5 })).toEqual([]);
            expect(await r.range('v', { gt: 10, lt: 5 })).toEqual([]);
        },
    );

    it('fetches the internal pages once and then one leaf per lookup', async () => {
        const { bytes, columns } = makeInt(3000, false, 6, 4);
        const client = new Recording(bytes);
        const r = await SidecarReader.open(client, columns);
        expect(client.calls).toEqual([[0, 4096]]);
        r.resetStats();
        await r.lookup('v', 1500 * 3 - 100);
        // One request for all internal pages, one for the leaf.
        expect(r.stats.requests).toBe(2);
        expect(r.stats.rounds).toBe(2);
        r.resetStats();
        await r.lookup('v', 20 * 3 - 100);
        await r.lookup('v', 2999 * 3 - 100);
        expect(r.stats).toEqual({ requests: 2, bytes: expect.any(Number), rounds: 2 });
        // Pages are not fetched again for concurrent lookups either.
        const fresh = await SidecarReader.open(new Recording(bytes), columns);
        fresh.resetStats();
        await Promise.all([1, 500, 900, 1400, 2000].map((i) => fresh.lookup('v', i * 3 - 100)));
        expect(fresh.stats.requests).toBeLessThanOrEqual(1 + 5);
    });

    describe('a tree whose internal pages are large', () => {
        // 300 byte keys make the internal pages of 12,000 entries about 100 KiB, above the limit
        // for fetching them all at once, so lookups walk down from the root.
        const key = (i: number) => `${String(i).padStart(300, '0')}`;
        const enc = new TextEncoder();
        const entries = Array.from({ length: 12_000 }, (_, i) => ({ key: enc.encode(key(i)), offsets: [i * 100] }));
        const bytes = buildSidecar([
            { column: 'k', type: 'btree', kind: strKind, entries, leafEntries: 40, fanout: 8 },
        ]);
        const columns = [column('k', ColumnType.String)];

        it('is large enough to take the path walking branch', async () => {
            const r = await SidecarReader.open(bytes, columns);
            const dsize = new DataView(bytes.buffer).getUint32(8, true);
            const dir = Directory.getSizePrefixedRootAsDirectory(
                new flatbuffers.ByteBuffer(bytes.slice(8, 12 + dsize)),
            );
            expect(Number(dir.indexes(0)?.upperLength())).toBeGreaterThan(64 * 1024);
            r.resetStats();
            await r.lookup('k', key(777));
            // A cold lookup reads a page per level, not all of the internal pages.
            expect(r.stats.bytes).toBeLessThan(40_000);
        });

        it('reads one page per level for a cold lookup, not all internal pages', async () => {
            const client = new Recording(bytes);
            const r = await SidecarReader.open(client, columns);
            r.resetStats();
            expect(await r.lookup('k', key(9_001))).toEqual([900_100]);
            // One request per level: root, middle, bottom, leaf (the root may arrive with the open prefix).
            expect(r.stats.requests).toBeLessThanOrEqual(4);
            expect(r.stats.requests).toBeGreaterThanOrEqual(3);
            expect(r.stats.rounds).toBe(r.stats.requests);
            expect(r.stats.bytes).toBeLessThan(40_000);
        });

        it('keeps the internal pages it has read, so later lookups fetch only what is new', async () => {
            const r = await SidecarReader.open(new Recording(bytes), columns);
            r.resetStats();
            await r.lookup('k', key(9_001));
            const cold = r.stats.requests;
            // Same leaf: every internal page is cached, so only the leaf is read (leaves are not kept).
            r.resetStats();
            expect(await r.lookup('k', key(9_002))).toEqual([900_200]);
            expect(r.stats.requests).toBe(1);
            // Another leaf below the same bottom internal page (320 keys each): only its leaf.
            r.resetStats();
            expect(await r.lookup('k', key(9_100))).toEqual([910_000]);
            expect(r.stats.requests).toBe(1);
            // The next bottom page was not read yet: that page and the leaf.
            r.resetStats();
            expect(await r.lookup('k', key(9_600))).toEqual([960_000]);
            expect(r.stats.requests).toBe(2);
            // Far away, under another second level page: the root came with the open prefix, so
            // this costs as much as the cold lookup.
            r.resetStats();
            expect(await r.lookup('k', key(100))).toEqual([10_000]);
            expect(r.stats.requests).toBe(cold);
        });

        it('shares requests between concurrent lookups', async () => {
            const r = await SidecarReader.open(new Recording(bytes), columns);
            r.resetStats();
            const got = await Promise.all([10, 11, 12, 5000, 5001, 11_999].map((i) => r.lookup('k', key(i))));
            expect(got).toEqual([[1000], [1100], [1200], [500_000], [500_100], [1_199_900]]);
            // Six lookups, three distinct root-to-leaf paths: far fewer requests than 6 times the height.
            expect(r.stats.requests).toBeLessThanOrEqual(12);
        });

        it('answers lookups, ranges and misses like a scan', async () => {
            const r = await SidecarReader.open(new Recording(bytes), columns);
            for (const i of [0, 1, 39, 40, 41, 6000, 11_998, 11_999])
                expect(await r.lookup('k', key(i))).toEqual([i * 100]);
            expect(await r.lookup('k', key(12_000))).toEqual([]);
            expect(await r.lookup('k', 'zzz')).toEqual([]);
            expect(await r.lookup('k', '')).toEqual([]);
            const got = await r.range('k', { gte: key(2_500), lt: key(2_700) }, Number.POSITIVE_INFINITY);
            expect(got).toEqual(Array.from({ length: 200 }, (_, i) => (2_500 + i) * 100));
            expect((await r.range('k', {}, Number.POSITIVE_INFINITY)).length).toBe(12_000);
        });

        it('recovers after a failed request', async () => {
            let fail = true;
            const flaky: RangeClient = {
                getRange: async (begin, length) => {
                    if (begin > 0 && fail) throw new Error('network down');
                    return bytes.slice(begin, begin + length).buffer as ArrayBuffer;
                },
            };
            const r = await SidecarReader.open(flaky, columns);
            await expect(r.lookup('k', key(5_000))).rejects.toThrow(/network down/);
            fail = false;
            expect(await r.lookup('k', key(5_000))).toEqual([500_000]);
        });
    });

    it('reads a range with consecutive leaf pages in few requests', async () => {
        const { rows, bytes, columns } = makeInt(4000, false, 8, 4);
        const r = await SidecarReader.open(new Recording(bytes), columns);
        r.resetStats();
        const got = await r.range('v', { gte: 100, lt: 6000 }, Number.POSITIVE_INFINITY);
        expect(got).toEqual(sorted(rows.filter((x) => x.v >= 100 && x.v < 6000).map((x) => x.offset)));
        expect(got.length).toBeGreaterThan(1900);
        // 240 leaf pages and their posting data come in a handful of requests, not hundreds.
        expect(r.stats.requests).toBeLessThan(12);
    });

    it('looks up several trigrams with one batch per level', async () => {
        const words = ['alpha', 'beta', 'gamma', 'delta', 'omega', 'sigma', 'kappa', 'theta'];
        const rows: { offset: number; name: string }[] = [];
        for (let i = 0; i < 1500; i++)
            rows.push({ offset: i * 64, name: `${words[i % 8]} ${words[(i * 5) % 8]} #${i}` });
        const grams = new Map<string, number[]>();
        for (const r of rows)
            for (const g of trigramKeys(r.name).map((k) => new TextDecoder().decode(k))) {
                grams.set(g, [...(grams.get(g) ?? []), r.offset]);
            }
        const entries = [...grams.entries()]
            .map(([g, offsets]) => ({ key: new TextEncoder().encode(g), offsets }))
            .sort((a, b) => cmpKeys(strKind, a.key, b.key));
        const bytes = buildSidecar([
            { column: 'name', type: 'trigram', kind: strKind, entries, leafEntries: 6, fanout: 4 },
        ]);
        const client = new Recording(bytes);
        const r = await SidecarReader.open(client, [column('name', ColumnType.String)]);
        r.resetStats();
        const cand = (await r.substring('name', 'alpha beta #1', Number.POSITIVE_INFINITY)) as number[];
        const want = rows.filter((x) => x.name.includes('alpha beta #1')).map((x) => x.offset);
        for (const o of want) expect(cand).toContain(o);
        expect(cand.length).toBeLessThan(rows.length / 4);
        // Thirteen trigrams, a tree of several levels: far fewer requests than keys times levels.
        expect(r.stats.rounds).toBeLessThanOrEqual(8);
        expect(r.stats.requests).toBeLessThanOrEqual(12);
    });
});

describe('limit', () => {
    const intKind = keyKindForColumn(ColumnType.Int) as NonNullable<ReturnType<typeof keyKindForColumn>>;
    // 5 keys with 3000 features each, so every key has a long posting list, and 400 keys with one.
    const entries = [
        ...Array.from({ length: 5 }, (_, k) => ({
            key: keyFromQuery(intKind, k),
            offsets: Array.from({ length: 3000 }, (_, i) => i * 1000 + k),
        })),
        ...Array.from({ length: 400 }, (_, k) => ({ key: keyFromQuery(intKind, 10 + k), offsets: [7_000_000 + k] })),
    ];
    const bytes = buildSidecar([{ column: 'v', type: 'btree', kind: intKind, entries, leafEntries: 16, fanout: 4 }]);
    const columns = [column('v', ColumnType.Int)];
    const open = () => {
        const client = new Recording(bytes);
        return SidecarReader.open(client, columns).then((r) => ({ r, client }));
    };
    const key2 = Array.from({ length: 3000 }, (_, i) => i * 1000 + 2);

    it('returns at most limit + 1 offsets, the first ones, and reads only that much of a long list', async () => {
        const { r } = await open();
        const all = await r.lookup('v', 2, Number.POSITIVE_INFINITY);
        expect(all).toEqual(key2);
        r.resetStats();
        const cut = await r.lookup('v', 2, 100);
        expect(cut).toEqual(key2.slice(0, 101));
        // The list is about 6 KB (3000 offsets in 2 bytes); 101 of them take at most 101 * 8 bytes.
        const cutBytes = r.stats.bytes;
        r.resetStats();
        await r.lookup('v', 2, Number.POSITIVE_INFINITY);
        expect(cutBytes).toBeLessThan(r.stats.bytes);
        expect(await r.lookup('v', 2)).toEqual(key2.slice(0, 101));
        // The boundary: a list of exactly the limit is complete, one more is visibly longer.
        expect(await r.lookup('v', 2, 3000)).toEqual(key2);
        expect(await r.lookup('v', 2, 2999)).toEqual(key2);
        expect(await r.lookup('v', 2, 2998)).toEqual(key2.slice(0, 2999));
        expect(await r.lookup('v', 10 + 5, 1)).toEqual([7_000_005]);
    });

    it('stops reading a range once it has limit + 1 offsets, taking the smallest keys', async () => {
        const { r } = await open();
        const full = await r.range('v', { gte: 0 }, Number.POSITIVE_INFINITY);
        expect(full.length).toBe(5 * 3000 + 400);
        r.resetStats();
        const cut = await r.range('v', { gte: 0 }, 100);
        // Key 0 alone has 3000 offsets, so the first 101 of key 0 are the answer.
        expect(cut).toEqual(Array.from({ length: 101 }, (_, i) => i * 1000));
        const cutBytes = r.stats.bytes;
        r.resetStats();
        await r.range('v', { gte: 0 }, Number.POSITIVE_INFINITY);
        expect(cutBytes).toBeLessThan(r.stats.bytes / 4);

        // Among 400 single feature keys the 101 smallest keys come back.
        const singles = await r.range('v', { gte: 10 }, 100);
        expect(singles).toEqual(Array.from({ length: 101 }, (_, i) => 7_000_000 + i));
        // Exactly the limit is complete.
        expect(await r.range('v', { gte: 10 }, 400)).toEqual(Array.from({ length: 400 }, (_, i) => 7_000_000 + i));
        expect(await r.range('v', { gte: 10 }, 399)).toHaveLength(400);
        expect(await r.range('v', { gte: 10, lt: 15 }, 100)).toEqual(
            Array.from({ length: 5 }, (_, i) => 7_000_000 + i),
        );
    });

    it('reads enough bytes of a list whose offsets need long varints', async () => {
        // Offsets 2^48 apart take 7 bytes each; a prefix sized for fewer bytes per offset would cut one.
        // The last offsets are near 2^53 - 1, the largest a reader accepts: 8 bytes each.
        const wide = [
            ...Array.from({ length: 30 }, (_, i) => (i + 1) * 2 ** 48),
            2 ** 53 - 3,
            2 ** 53 - 2,
            2 ** 53 - 1,
        ];
        const sc = buildSidecar([
            { column: 'v', type: 'btree', kind: intKind, entries: [{ key: keyFromQuery(intKind, 1), offsets: wide }] },
        ]);
        const r = await SidecarReader.open(new Recording(sc), columns);
        for (const limit of [1, 2, 3, 4, 5, 8, 20, 29, 30, 31, 32, 33]) {
            expect(await r.lookup('v', 1, limit), `limit ${limit}`).toEqual(wide.slice(0, limit + 1));
            expect(await r.range('v', {}, limit), `range limit ${limit}`).toEqual(wide.slice(0, limit + 1));
        }
    });

    it('reads enough bytes for the widest offsets: 8 bytes for the first, 8 for the next difference', async () => {
        // 2^52 and the difference up to 2^53 - 2 each take 8 bytes, so two offsets need 16 of the
        // 16 bytes allowed. A bound of 7 bytes per offset fails here.
        const tight = [2 ** 52, 2 ** 53 - 2, 2 ** 53 - 1];
        const sc = buildSidecar([
            { column: 'v', type: 'btree', kind: intKind, entries: [{ key: keyFromQuery(intKind, 1), offsets: tight }] },
        ]);
        const r = await SidecarReader.open(new Recording(sc), columns);
        // limit 1 asks for two offsets, the widest pair; limit 2 asks for all three.
        expect(await r.lookup('v', 1, 1)).toEqual(tight.slice(0, 2));
        expect(await r.lookup('v', 1, 2)).toEqual(tight);
        expect(await r.range('v', {}, 1)).toEqual(tight.slice(0, 2));
    });

    it('reads enough bytes for the prefixes that where() takes from the start of a list', async () => {
        // Offsets near 2^53 take 8 bytes each. A cursor that reads one offset's bytes too few cuts one.
        const wide = [
            ...Array.from({ length: 30 }, (_, i) => (i + 1) * 2 ** 48),
            2 ** 53 - 3,
            2 ** 53 - 2,
            2 ** 53 - 1,
        ];
        const sc = buildSidecar([
            { column: 'v', type: 'btree', kind: intKind, entries: [{ key: keyFromQuery(intKind, 1), offsets: wide }] },
        ]);
        const r = await SidecarReader.open(new Recording(sc), columns);
        const cursor = await r.eqCursor('v', 1);
        expect(cursor.count).toBe(wide.length);
        for (const n of [1, 2, 3, 5, 31, 32, 33, 34, 100]) {
            expect(await cursor.take(n), `n ${n}`).toEqual(wide.slice(0, n));
        }
        const none = await r.eqCursor('v', 2);
        expect(none.count).toBe(0);
        expect(await none.take(5)).toEqual([]);
    });

    it('reads few pages for a small limit on a big range', async () => {
        const { r } = await open();
        r.resetStats();
        await r.range('v', { gte: 10 }, 20);
        const small = r.stats.requests;
        r.resetStats();
        await r.range('v', { gte: 10 }, Number.POSITIVE_INFINITY);
        expect(small).toBeLessThanOrEqual(r.stats.requests);
        expect(small).toBeLessThanOrEqual(6);
    });

    it('applies to substring candidates and reads a prefix of the only list of a 3 character pattern', async () => {
        const strKind = keyKindForColumn(ColumnType.String) as NonNullable<ReturnType<typeof keyKindForColumn>>;
        const enc = new TextEncoder();
        const offsets = Array.from({ length: 2000 }, (_, i) => i * 300);
        const trigram = buildSidecar([
            {
                column: 'name',
                type: 'trigram',
                kind: strKind,
                entries: [{ key: enc.encode('abc'), offsets }],
            },
        ]);
        const r = await SidecarReader.open(trigram, [column('name', ColumnType.String)]);
        expect(await r.substring('name', 'abc', Number.POSITIVE_INFINITY)).toEqual(offsets);
        expect(await r.substring('name', 'ABC')).toEqual(offsets.slice(0, 101));
        expect(await r.substring('name', 'abc', 2000)).toEqual(offsets);
        expect(await r.substring('name', 'abc', 1999)).toEqual(offsets);
        expect(await r.substring('name', 'abc', 1998)).toEqual(offsets.slice(0, 1999));
    });

    it('rejects a limit that is not a positive integer or Infinity', async () => {
        const { r } = await open();
        for (const limit of [0, -1, 2.5, Number.NaN]) {
            await expect(r.lookup('v', 1, limit), String(limit)).rejects.toThrow(/limit must be/);
            await expect(r.range('v', {}, limit), String(limit)).rejects.toThrow(/limit must be/);
        }
    });
});

describe('compatibility', () => {
    const strKind = keyKindForColumn(ColumnType.String) as NonNullable<ReturnType<typeof keyKindForColumn>>;
    const enc = (s: string) => new TextEncoder().encode(s);
    const one = (extra: Partial<TestIndex> = {}): TestIndex => ({
        column: 'name',
        type: 'btree',
        kind: strKind,
        entries: [{ key: enc('a'), offsets: [5] }],
        ...extra,
    });
    const cols = [column('name', ColumnType.String), column('blob', ColumnType.Binary), column('n', ColumnType.Int)];

    it('skips indexes of an unknown type or normalization, and unusable ones', async () => {
        const bytes = buildSidecar([
            one({ rawType: 7 }),
            one({ rawNormalization: 9 }),
            one({ type: 'trigram', rawNormalization: 0 }), // trigram with Exact normalization
            one({ type: 'btree', rawNormalization: 1 }), // btree with SimpleCaseFold
            one({ column: 'missing' }),
            one({ column: 'blob' }), // Binary has no B-tree
            one({ column: 'n', type: 'trigram' }), // trigram on a non-String column
            one(),
        ]);
        const r = await SidecarReader.open(bytes, cols);
        expect(r.indexes).toEqual([{ column: 'name', type: 'btree', unique: false }]);
        expect(await r.lookup('name', 'a')).toEqual([5]);
    });

    it('keeps an index of several columns apart from the single column ones, and skips unusable ones', async () => {
        // Not the key bytes of a one column index, so it is never mistaken for one. A composite index
        // on a column is not an index of that column.
        const composite = one({
            column: 'name',
            type: 'btree',
            kind: { kind: 'composite' },
            extraColumns: ['n'],
            entries: [{ key: new Uint8Array([0x7a, 0, 1, 0x80, 0, 0, 1]), offsets: [99] }],
        });
        const r = await SidecarReader.open(buildSidecar([composite]), cols);
        expect(r.indexes).toEqual([{ column: 'name', type: 'composite', unique: false, columns: ['name', 'n'] }]);
        await expect(r.lookup('name', 'zzz')).rejects.toThrow(/no B-tree index on column "name".*composite/);
        expect(await r.compositeScan(['name', 'n'], ['z', 1])).toEqual([99]);
        // Next to a normal index on the same column the normal one is used by lookup.
        const both = await SidecarReader.open(buildSidecar([composite, one()]), cols);
        expect(both.hasBtree('name')).toBe(true);
        expect(await both.lookup('name', 'a')).toEqual([5]);
        expect(await both.lookup('name', 'zzz')).toEqual([]);
        // An index with no columns, one that names a column twice, one on a column the data file
        // lacks and one on a type that has no B-tree are skipped.
        const skipped = [
            one({ noColumns: true }),
            one({ extraColumns: ['name'], kind: { kind: 'composite' } }),
            one({ extraColumns: ['missing'], kind: { kind: 'composite' } }),
            one({ extraColumns: ['blob'], kind: { kind: 'composite' } }),
            // A trigram index has one column.
            one({ type: 'trigram', extraColumns: ['n'] }),
        ];
        expect((await SidecarReader.open(buildSidecar([...skipped, one()]), cols)).indexes).toEqual([
            { column: 'name', type: 'btree', unique: false },
        ]);
    });

    it('ignores the patch level and rejects another major version', async () => {
        const bytes = buildSidecar([one()]);
        const patched = bytes.slice();
        patched[7] = 9;
        expect(await (await SidecarReader.open(patched, cols)).lookup('name', 'a')).toEqual([5]);
        const v2 = bytes.slice();
        v2[3] = 2;
        await expect(SidecarReader.open(v2, cols)).rejects.toThrow(/magic/);
    });

    it('names the indexes it has when asked for one that does not exist', async () => {
        const r = await SidecarReader.open(buildSidecar([one()]), cols);
        await expect(r.lookup('n', 1)).rejects.toThrow(/no B-tree index on column "n".*name \(btree\)/);
        await expect(r.substring('name', 'abc')).rejects.toThrow(/no trigram index/);
        await expect(r.range('missing', {})).rejects.toThrow(SidecarError);
        await expect(r.range('name', { gt: 'a', gte: 'a' })).rejects.toThrow(/both gt and gte/);
        await expect(r.range('name', { lt: 'a', lte: 'a' })).rejects.toThrow(/both lt and lte/);
    });

    it('accepts the column list as a promise and with unknown columns', async () => {
        const r = await SidecarReader.open(buildSidecar([one()]), Promise.resolve(cols));
        expect(r.hasBtree('name')).toBe(true);
        const none = await SidecarReader.open(buildSidecar([one()]), null);
        expect(none.indexes).toEqual([]);
    });

    it('opens an empty sidecar and an index without entries', async () => {
        expect((await SidecarReader.open(buildSidecar([]), cols)).indexes).toEqual([]);
        const r = await SidecarReader.open(buildSidecar([one({ entries: [] })]), cols);
        expect(await r.lookup('name', 'a')).toEqual([]);
        expect(await r.range('name', {})).toEqual([]);
    });
});

describe('bad input', () => {
    const data = file('countries.fgb');
    const columns = ArrayReader.open(data).header.columns as ColumnMeta[];
    const good = file('countries.fgb.fgx');

    it('rejects what is not a sidecar', async () => {
        for (const bytes of [
            new Uint8Array(0),
            new Uint8Array(11),
            data.slice(0, 5000),
            good.slice(0, 10),
            good.slice(0, 40),
        ]) {
            await expect(SidecarReader.open(bytes, columns)).rejects.toThrow(SidecarError);
        }
        const huge = good.slice();
        new DataView(huge.buffer).setUint32(8, 0x7fffffff, true);
        await expect(SidecarReader.open(huge, columns)).rejects.toThrow(/directory size/);
        const tiny = good.slice();
        new DataView(tiny.buffer).setUint32(8, 3, true);
        await expect(SidecarReader.open(tiny, columns)).rejects.toThrow(/directory size/);
    });

    it('reports a source that ignores the range, or answers short', async () => {
        const whole: RangeClient = { getRange: async () => good.slice().buffer as ArrayBuffer };
        await expect(SidecarReader.open(whole, columns)).rejects.toThrow(/ignored the range/);

        // A larger sidecar, so that pages are fetched after opening. The source cuts the last
        // byte of every later request, as a server that closes the connection early might.
        const usData = file('UScounties.fgb');
        const usColumns = ArrayReader.open(usData).header.columns as ColumnMeta[];
        const us = file('UScounties.fgb.fgx');
        const cutting: RangeClient = {
            getRange: async (begin, length) =>
                us.slice(begin, begin + (begin === 0 ? length : length - 1)).buffer as ArrayBuffer,
        };
        const r = await SidecarReader.open(cutting, usColumns);
        await expect(r.lookup('FIPS', '48201')).rejects.toThrow(/short read/);
        // The failure is not remembered: a source that works afterwards works.
        const flaky = { fail: true };
        const recovering: RangeClient = {
            getRange: async (begin, length) => {
                if (begin > 0 && flaky.fail) throw new Error('network down');
                return us.slice(begin, begin + length).buffer as ArrayBuffer;
            },
        };
        const r2 = await SidecarReader.open(recovering, usColumns);
        await expect(r2.lookup('FIPS', '48201')).rejects.toThrow(/network down/);
        flaky.fail = false;
        expect(await r2.lookup('FIPS', '48201')).toHaveLength(1);
    });

    it('never crashes or hangs on corrupted bytes', async () => {
        // Flip each byte of the directory and of the first blobs in turn, and flip random bytes.
        let seed = 99;
        const rand = (n: number) => {
            seed = (seed * 1103515245 + 12345) & 0x7fffffff;
            return seed % n;
        };
        const attempts: Uint8Array[] = [];
        for (let i = 8; i < 700; i++) {
            const b = good.slice();
            b[i] ^= 0xff;
            attempts.push(b);
        }
        for (let i = 0; i < 400; i++) {
            const b = good.slice();
            for (let k = 0; k < 1 + rand(4); k++) b[rand(b.length)] = rand(256);
            attempts.push(b);
        }
        let usable = 0;
        for (const bytes of attempts) {
            try {
                const r = await SidecarReader.open(bytes, columns);
                for (const idx of r.indexes) {
                    if (idx.type === 'btree') {
                        await r.lookup(idx.column, 'France');
                        await r.range(idx.column, { gte: 'B', lt: 'D' });
                    } else {
                        await r.substring(idx.column, 'stan');
                    }
                }
                usable++;
            } catch (e) {
                // Only a SidecarError (or a flatbuffers read error on a broken directory) may escape.
                expect(e).toBeInstanceOf(Error);
                expect((e as Error).name, (e as Error).message).toBe('SidecarError');
            }
        }
        expect(usable).toBeGreaterThan(0);
    });
});
