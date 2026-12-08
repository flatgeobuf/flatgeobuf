import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:http';
import type { AddressInfo } from 'node:net';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import sirv from 'sirv';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { ArrayReader } from '../array-reader.js';
import { ColumnType } from '../flat-geobuf/column-type.js';
import type { IGeoJsonFeature } from '../geojson/feature.js';
import { deserialize } from '../geojson.js';
import type { RangeClient } from '../http-reader.js';
import { SidecarReader } from './reader.js';
import { buildDataset, type DatasetColumn } from './test-utils.js';
import { evaluateWhere, featureCheck, normalizeWhere, type Where } from './where.js';

const INF = Number.POSITIVE_INFINITY;
const N = 20_000;

// A small deterministic generator, so that failures can be reproduced.
function rng(seed: number): () => number {
    let s = seed >>> 0;
    return () => {
        s = (Math.imul(s, 1664525) + 1013904223) >>> 0;
        return s / 2 ** 32;
    };
}

const COLUMNS: DatasetColumn[] = [
    { name: 'id', type: ColumnType.Int, index: 'btree' },
    { name: 'cls', type: ColumnType.Int, index: 'btree' },
    { name: 'flag', type: ColumnType.Bool, index: 'btree' },
    { name: 'grp', type: ColumnType.Short, index: 'btree' },
    { name: 'u', type: ColumnType.UInt, index: 'btree' },
    { name: 'tag', type: ColumnType.String, index: 'btree' },
    { name: 'name', type: ColumnType.String, index: 'trigram' },
    { name: 'val', type: ColumnType.Double, index: 'btree' },
    { name: 'fl', type: ColumnType.Float, index: 'btree' },
    { name: 'when', type: ColumnType.DateTime, index: 'btree' },
    { name: 'big', type: ColumnType.Long, index: 'btree' },
    // `dr` is the driver: its list is the shortest. Its first candidates mostly fail `flt`, a longer list.
    { name: 'dr', type: ColumnType.Int, index: 'btree' },
    { name: 'flt', type: ColumnType.Int, index: 'btree' },
    // Not indexed: only ever checked.
    { name: 'plain', type: ColumnType.Int },
];

type Row = Record<string, number | bigint | boolean | string | null>;

const SPECIAL_DOUBLES = [-0, 0, Number.NaN, 1.5, -2.5, 1e300, Number.POSITIVE_INFINITY, Number.NEGATIVE_INFINITY, 0.1];
const WORDS = ['alpha', 'Beta', 'GAMMA', 'delta', 'stra\u00dfe', '\u00e4rger', 'omega'];

function makeRows(): Row[] {
    const r = rng(12345);
    const rows: Row[] = [];
    for (let i = 0; i < N; i++) {
        const p = r();
        const cls = p < 0.7 ? 0 : p < 0.95 ? 1 : 2;
        // 'mid' only among class 1: together with class 0 it matches nothing.
        const q = r();
        const tag = i % 700 === 3 ? 'rare' : cls === 1 && q < 0.6 ? 'mid' : `x${Math.floor(r() * 7)}`;
        const v = r();
        const secs = Date.UTC(2020, 0, 1) / 1000 + i * 7;
        const iso = new Date(secs * 1000).toISOString().replace('.000Z', '');
        const offset = i % 9 === 0 ? '+02:00' : i % 9 === 1 ? '-03:30' : 'Z';
        // The same instants written with different zones, so the key has to be compared as an instant.
        const shifted = new Date(
            secs * 1000 + (offset === '+02:00' ? 2 * 3600e3 : offset === '-03:30' ? -3.5 * 3600e3 : 0),
        );
        const when = offset === 'Z' ? `${iso}Z` : `${shifted.toISOString().replace('.000Z', '')}${offset}`;
        rows.push({
            id: i,
            cls,
            flag: r() < 0.5,
            grp: Math.floor(r() * 50),
            u: i % 100,
            tag,
            name: `${WORDS[i % 7]} ${WORDS[Math.floor(r() * 7)]} ${i}`,
            val:
                v < 0.03
                    ? null
                    : v < 0.2
                      ? SPECIAL_DOUBLES[Math.floor(r() * SPECIAL_DOUBLES.length)]
                      : Math.floor(r() * 2000) - 1000,
            fl: i % 50 === 0 ? 0.1 : Math.fround((i % 40) * 0.25 - 3),
            when,
            big: i % 11 === 0 ? -(2n ** 53n) - BigInt(i % 5) : 2n ** 53n + BigInt(i % 5),
            plain: i % 3,
            dr: i % 2 === 0 ? 1 : 0,
            // The odd rows make this list the longer one; the even rows it holds are the matches.
            flt: i % 2 === 1 || (i < 5000 && i % 28 === 0) || (i >= 12_000 && i % 4 === 0) ? 1 : 0,
        });
    }
    // A few rows without a value for some columns: not in the indexes, and failing every condition.
    for (const i of [5, 6, 700, 12_001]) {
        rows[i].cls = null;
        rows[i].tag = null;
    }
    return rows;
}

const rows = makeRows();
const ds = buildDataset(COLUMNS, rows);
const offsetOf = (i: number) => ds.features[i].offset;

// The order of doubles the format specifies: NaN is equal to NaN and above +Infinity.
const cmpDouble = (a: number, b: number): number => {
    const an = Number.isNaN(a);
    const bn = Number.isNaN(b);
    if (an || bn) return an && bn ? 0 : an ? 1 : -1;
    return a < b ? -1 : a > b ? 1 : 0;
};
const instant = (s: string) => Date.parse(s);

interface Case {
    label: string;
    where: Where;
    test: (row: Row) => boolean;
}

const fold = (s: string) => s.toLowerCase();
const cases: Case[] = [
    {
        label: 'two common equalities',
        where: { cls: { eq: 0 }, flag: { eq: true } },
        test: (r) => r.cls === 0 && r.flag === true,
    },
    {
        label: 'three conditions',
        where: { cls: { eq: 0 }, flag: { eq: true }, tag: { eq: 'x3' } },
        test: (r) => r.cls === 0 && r.flag === true && r.tag === 'x3',
    },
    {
        label: 'rare tag and common class',
        where: { tag: { eq: 'rare' }, cls: { eq: 0 } },
        test: (r) => r.tag === 'rare' && r.cls === 0,
    },
    { label: 'mid tag that never meets class 0', where: { tag: { eq: 'mid' }, cls: { eq: 0 } }, test: () => false },
    {
        label: 'mid tag and class 1',
        where: { tag: { eq: 'mid' }, cls: { eq: 1 } },
        test: (r) => r.tag === 'mid' && r.cls === 1,
    },
    {
        label: 'a wide range and a class',
        where: { cls: { eq: 0 }, id: { gte: 100, lt: 15_000 } },
        test: (r) => r.cls === 0 && (r.id as number) >= 100 && (r.id as number) < 15_000,
    },
    {
        label: 'a narrow range and a class',
        where: { cls: { eq: 0 }, id: { gt: 100, lte: 160 } },
        test: (r) => r.cls === 0 && (r.id as number) > 100 && (r.id as number) <= 160,
    },
    {
        label: 'small group and a substring',
        where: { grp: { eq: 7 }, name: { contains: 'alpha' } },
        test: (r) => r.grp === 7 && fold(r.name as string).includes('alpha'),
    },
    {
        label: 'exact trigram and class',
        where: { name: { contains: 'alp' }, cls: { eq: 0 } },
        test: (r) => fold(r.name as string).includes('alp') && r.cls === 0,
    },
    {
        label: 'short pattern checked on features',
        where: { name: { contains: 'al' }, cls: { eq: 2 } },
        test: (r) => fold(r.name as string).includes('al') && r.cls === 2,
    },
    {
        label: 'case sensitive substring',
        where: { name: { contains: 'Beta', caseSensitive: true }, cls: { eq: 0 } },
        test: (r) => (r.name as string).includes('Beta') && r.cls === 0,
    },
    {
        label: 'case folding of a sharp s',
        where: { name: { contains: 'STRA\u00dfE' }, flag: { eq: false } },
        test: (r) => fold(r.name as string).includes(fold('STRA\u00dfE')) && r.flag === false,
    },
    {
        label: 'double equal to negative zero',
        where: { val: { eq: -0 }, cls: { eq: 0 } },
        test: (r) => r.val !== null && cmpDouble(r.val as number, 0) === 0 && r.cls === 0,
    },
    {
        label: 'double equal to NaN',
        where: { val: { eq: Number.NaN }, flag: { eq: true } },
        test: (r) => r.val !== null && Number.isNaN(r.val as number) && r.flag === true,
    },
    {
        label: 'double above a huge value, which includes NaN and infinity',
        where: { val: { gt: 1e300 }, cls: { eq: 0 } },
        test: (r) => r.val !== null && cmpDouble(r.val as number, 1e300) > 0 && r.cls === 0,
    },
    {
        label: 'double range from minus infinity',
        where: { val: { gte: Number.NEGATIVE_INFINITY, lte: 0 }, grp: { lt: 10 } },
        test: (r) =>
            r.val !== null &&
            cmpDouble(r.val as number, Number.NEGATIVE_INFINITY) >= 0 &&
            cmpDouble(r.val as number, 0) <= 0 &&
            (r.grp as number) < 10,
    },
    {
        label: 'float that is not exact',
        where: { fl: { eq: 0.1 }, cls: { eq: 0 } },
        test: (r) => Math.fround(r.fl as number) === Math.fround(0.1) && r.cls === 0,
    },
    {
        label: 'float range',
        where: { fl: { gte: -1, lt: 2 }, flag: { eq: true } },
        test: (r) => (r.fl as number) >= -1 && (r.fl as number) < 2 && r.flag === true,
    },
    {
        label: 'datetime written with another zone',
        where: { when: { eq: '2020-01-01T00:07:00Z' }, cls: { eq: 0 } },
        test: (r) => instant(r.when as string) === instant('2020-01-01T00:07:00Z') && r.cls === 0,
    },
    {
        label: 'datetime range',
        where: { when: { gte: '2020-01-02T00:00:00Z', lt: '2020-01-02T06:00:00+01:00' }, flag: { eq: true } },
        test: (r) =>
            instant(r.when as string) >= instant('2020-01-02T00:00:00Z') &&
            instant(r.when as string) < instant('2020-01-02T06:00:00+01:00') &&
            r.flag === true,
    },
    {
        label: '64 bit values beyond 2^53',
        where: { big: { eq: 2n ** 53n + 1n }, cls: { eq: 0 } },
        test: (r) => r.big === 2n ** 53n + 1n && r.cls === 0,
    },
    {
        label: '64 bit range beyond 2^53',
        where: { big: { gt: 2n ** 53n + 2n }, flag: { eq: true } },
        test: (r) => (r.big as bigint) > 2n ** 53n + 2n && r.flag === true,
    },
    {
        label: 'negative 64 bit values',
        where: { big: { lte: -(2n ** 53n) - 3n }, cls: { eq: 0 } },
        test: (r) => (r.big as bigint) <= -(2n ** 53n) - 3n && r.cls === 0,
    },
    {
        label: 'unsigned and small ranges',
        where: { u: { gte: 10, lt: 20 }, grp: { eq: 3 }, cls: { eq: 0 } },
        test: (r) => (r.u as number) >= 10 && (r.u as number) < 20 && r.grp === 3 && r.cls === 0,
    },
    {
        label: 'a driver whose first candidates mostly fail, then matches both before and after the switch to full lists',
        where: { dr: { eq: 1 }, flt: { eq: 1 } },
        test: (r) => r.dr === 1 && r.flt === 1,
    },
    {
        label: 'nothing matches',
        where: { cls: { eq: 0 }, tag: { eq: 'no such tag' } },
        test: () => false,
    },
    { label: 'a value that is in no feature', where: { cls: { eq: 99 }, flag: { eq: true } }, test: () => false },
];

const expectedIds = (test: (r: Row) => boolean) => rows.flatMap((r, i) => (test(r) ? [offsetOf(i)] : []));
const ids = (fs: IGeoJsonFeature[]) => fs.map((f) => f.id as number);

async function run(options: { where: Where; limit?: number; sidecar?: Uint8Array | RangeClient }) {
    let truncated: boolean | undefined;
    const got: IGeoJsonFeature[] = [];
    for await (const f of deserialize(ds.data, {
        sidecar: ds.sidecar,
        ...options,
        truncatedFn: (t) => {
            truncated = t;
        },
    })) {
        got.push(f);
    }
    return { got, truncated };
}

describe('several conditions with a limit', () => {
    afterEach(() => vi.restoreAllMocks());

    it('has the test data it needs', () => {
        const count = (test: (r: Row) => boolean) => rows.filter(test).length;
        expect(count((r) => r.cls === 0)).toBeGreaterThan(13_000);
        expect(count((r) => r.tag === 'mid')).toBeGreaterThan(2_000);
        expect(count((r) => r.tag === 'rare')).toBeLessThan(40);
        expect(count((r) => r.tag === 'mid' && r.cls === 0)).toBe(0);
        // Every case that expects matches has some, and the ones that are cut have more than the limit.
        const nonEmpty = cases.filter((c) => count(c.test) > 0);
        expect(nonEmpty.length).toBeGreaterThanOrEqual(cases.length - 4);
    });

    for (const c of cases) {
        it(`${c.label}: the first matches in file order, and the truncated flag, at every limit`, async () => {
            const all = expectedIds(c.test);
            const reversed = Object.fromEntries(Object.entries(c.where).reverse()) as Where;
            for (const limit of new Set([
                1,
                5,
                100,
                Math.max(all.length - 1, 1),
                Math.max(all.length, 1),
                all.length + 1,
                INF,
            ])) {
                for (const where of [c.where, reversed]) {
                    const r = await run({ where, limit });
                    const label = `${c.label} limit ${limit}${where === reversed ? ' (reversed)' : ''}`;
                    expect(ids(r.got), label).toEqual(all.slice(0, limit));
                    expect(r.truncated, label).toBe(all.length > limit);
                }
            }
        }, 60_000);
    }

    it('uses the default limit of 100', async () => {
        const c = cases[0];
        const all = expectedIds(c.test);
        expect(all.length).toBeGreaterThan(100);
        const r = await run({ where: c.where });
        expect(ids(r.got)).toEqual(all.slice(0, 100));
        expect(r.truncated).toBe(true);
    });

    describe('what is read from the index', () => {
        class Counting implements RangeClient {
            bytes = 0;
            requests = 0;
            constructor(private data: Uint8Array) {}
            async getRange(begin: number, length: number): Promise<ArrayBuffer> {
                this.requests++;
                const out = this.data.slice(begin, begin + length);
                this.bytes += out.length;
                return out.buffer as ArrayBuffer;
            }
        }
        const indexBytes = async (where: Where, limit: number, plan: boolean) => {
            const client = new Counting(ds.sidecar);
            const sc = await SidecarReader.open(client, ds.columns);
            await evaluateWhere(sc, normalizeWhere(where), limit, plan);
            return client.bytes;
        };

        it('reads far less than all the lists when the conditions are common', async () => {
            const where = { cls: { eq: 0 }, flag: { eq: true } };
            const before = await indexBytes(where, 100, false);
            const after = await indexBytes(where, 100, true);
            // Both lists are tens of KB in full; 101 offsets of one of them are a few hundred bytes.
            expect(before).toBeGreaterThan(15_000);
            expect(after).toBeLessThan(before / 5);
        });

        it('reads a list in full only if that costs less than the candidates it removes', async () => {
            // One candidate costs about 32 KiB of index, so a list of more than that is not worth
            // reading to check one feature. All 50,000 features have a = 0, a list of about 50 KB.
            const big = buildDataset(
                [
                    { name: 'a', type: ColumnType.Int, index: 'btree' },
                    { name: 'id', type: ColumnType.Int, index: 'btree' },
                ],
                Array.from({ length: 50_000 }, (_, i) => ({ a: 0, id: i })),
            );
            const bytesOf = async (where: Where, plan: boolean) => {
                const client = new Counting(big.sidecar);
                const sc = await SidecarReader.open(client, big.columns);
                await evaluateWhere(sc, normalizeWhere(where), 100, plan);
                return client.bytes;
            };
            const one = { id: { eq: 5 }, a: { eq: 0 } };
            expect(await bytesOf(one, false)).toBeGreaterThan(40_000);
            expect(await bytesOf(one, true)).toBeLessThan((await bytesOf(one, false)) / 3);
            const got: number[] = [];
            for await (const f of deserialize(big.data, { sidecar: big.sidecar, where: one, limit: 100 })) {
                got.push(f.properties?.id as number);
            }
            expect(got).toEqual([5]);
            // A shorter list is read: the 20 KB list of class 0 costs less than the one candidate.
            const short = { id: { eq: 5 }, cls: { eq: 0 } };
            const r1 = await run({ where: short, limit: 100 });
            expect(ids(r1.got)).toEqual(expectedIds((row) => row.id === 5 && row.cls === 0));

            const some = { tag: { eq: 'rare' }, cls: { eq: 0 } };
            const r = await run({ where: some, limit: 100 });
            expect(ids(r.got)).toEqual(expectedIds((row) => row.tag === 'rare' && row.cls === 0));
            expect(await indexBytes(some, 100, true)).toBeLessThanOrEqual(await indexBytes(some, 100, false));
        });

        it('does not use the plan without a limit, or with a single condition', async () => {
            const where = { cls: { eq: 0 }, flag: { eq: true } };
            const full = await indexBytes(where, INF, true);
            expect(full).toBe(await indexBytes(where, INF, false));
            const single = { cls: { eq: 0 } };
            expect(await indexBytes(single, 100, true)).toBe(await indexBytes(single, 100, false));
        });

        it('reads about as many features as the matches need when the conditions agree', async () => {
            const spy = vi.spyOn(ArrayReader.prototype, 'selectOffsets');
            const r = await run({ where: { cls: { eq: 0 }, flag: { eq: true } }, limit: 100 });
            expect(r.got).toHaveLength(100);
            const read = spy.mock.calls.reduce((n, [offsets]) => n + offsets.length, 0);
            // Half of the features pass the second condition: 101 matches need about 200 reads.
            expect(read).toBeLessThan(700);
        });

        it('starts from the shortest list', async () => {
            // Every feature has a = 0, and 6% of them have b = 1, a list over the small limit. Starting
            // from the list of b, all candidates match; starting from a, only one in 16 does.
            const rowsAB = Array.from({ length: 20_000 }, (_, i) => ({ a: 0, b: i % 16 === 0 ? 1 : 0 }));
            const dsAB = buildDataset(
                [
                    { name: 'a', type: ColumnType.Int, index: 'btree' },
                    { name: 'b', type: ColumnType.Int, index: 'btree' },
                ],
                rowsAB,
            );
            const spy = vi.spyOn(ArrayReader.prototype, 'selectOffsets');
            let n = 0;
            for await (const _ of deserialize(dsAB.data, {
                sidecar: dsAB.sidecar,
                where: { a: { eq: 0 }, b: { eq: 1 } },
                limit: 100,
            }))
                n++;
            expect(n).toBe(100);
            const read = spy.mock.calls.reduce((total, [offsets]) => total + offsets.length, 0);
            expect(read).toBeLessThanOrEqual(101 + 202);
        });

        it('reads a bounded number of features when the conditions never meet, then reads the lists', async () => {
            const spy = vi.spyOn(ArrayReader.prototype, 'selectOffsets');
            const r = await run({ where: { tag: { eq: 'mid' }, cls: { eq: 0 } }, limit: 100 });
            expect(r.got).toEqual([]);
            expect(r.truncated).toBe(false);
            const mid = rows.filter((row) => row.tag === 'mid').length;
            const read = spy.mock.calls.reduce((n, [offsets]) => n + offsets.length, 0);
            // 4 * (limit + 1) candidates are checked before the lists are read in full.
            expect(read).toBeGreaterThan(0);
            expect(read).toBeLessThanOrEqual(4 * 101);
            expect(read).toBeLessThan(mid);
        });
    });

    describe('over HTTP', () => {
        it('reads few features of the data file for a broad query', async () => {
            const dir = mkdtempSync(join(tmpdir(), 'fgx-plan-'));
            writeFileSync(join(dir, 'big.fgb'), ds.data);
            writeFileSync(join(dir, 'big.fgb.fgx'), ds.sidecar);
            const serve = sirv(dir, { dev: true, single: false });
            const requests: string[] = [];
            const server = createServer((req, res) => {
                requests.push(`${req.url} ${req.headers.range}`);
                serve(req, res);
            });
            await new Promise<void>((resolve) => server.listen(0, resolve));
            const url = `http://localhost:${(server.address() as AddressInfo).port}/big.fgb`;
            try {
                const bytes = (filter: (u: string) => boolean) =>
                    requests
                        .filter((r) => filter(r.split(' ')[0]))
                        .map((r) => r.split('bytes=')[1]?.split('-').map(Number))
                        .reduce((n, range) => (range ? n + range[1] - range[0] + 1 : n), 0);
                const where = { cls: { eq: 0 }, flag: { eq: true } };
                const query = async (limit: number) => {
                    requests.length = 0;
                    const got: IGeoJsonFeature[] = [];
                    for await (const f of deserialize(url, { where, limit })) got.push(f);
                    return {
                        n: got.length,
                        data: bytes((u) => !u.endsWith('.fgx')),
                        index: bytes((u) => u.endsWith('.fgx')),
                    };
                };
                const cut = await query(100);
                const all = await query(INF);
                expect(cut.n).toBe(100);
                expect(all.n).toBe(expectedIds((r) => r.cls === 0 && r.flag === true).length);
                expect(cut.data).toBeLessThan(all.data / 10);
                expect(cut.index).toBeLessThan(all.index / 5);
            } finally {
                await new Promise<void>((resolve) => server.close(() => resolve()));
                rmSync(dir, { recursive: true, force: true });
            }
        }, 60_000);
    });

    describe('the check on a feature', () => {
        it('compares 8 bit, unsigned and 64 bit values exactly, as the index does', async () => {
            const data = new Uint8Array(readFileSync('test/data/alldatatypes.fgb'));
            const reader = ArrayReader.open(data);
            const sc = await SidecarReader.open(
                new Uint8Array(readFileSync('test/data/alldatatypes.fgb.fgx')),
                reader.header.columns ?? [],
            );
            const feature = reader.selectOffsets([0]);
            const f = (await feature.next()).value?.feature;
            if (!f) throw new Error('no feature');
            const yes = (where: Where) => featureCheck(sc, normalizeWhere(where))(f, reader.header);
            expect(yes({ byte: { eq: -1 }, ubyte: { eq: 255 }, ulong: { eq: 18446744073709551615n } })).toBe(true);
            // 2^64 - 2 and 2^64 - 1 are the same Number, so only an exact comparison tells them apart.
            expect(yes({ ulong: { eq: 18446744073709551614n } })).toBe(false);
            expect(yes({ ulong: { gt: 18446744073709551614n } })).toBe(true);
            expect(yes({ long: { lt: 0n } })).toBe(true);
            expect(yes({ long: { gte: 0n } })).toBe(false);
            expect(yes({ ubyte: { gte: 250, lt: 255 } })).toBe(false);
            expect(yes({ ubyte: { gte: 250, lte: 255 } })).toBe(true);
            expect(yes({ bool: { eq: true }, short: { eq: -1 }, ushort: { eq: 65535 } })).toBe(true);
            expect(yes({ float: { eq: 0 }, double: { eq: -0 } })).toBe(true);
            expect(yes({ datetime: { eq: '2020-02-29T14:34:56+02:00' } })).toBe(true);
            expect(yes({ datetime: { gt: '2020-02-29T12:34:56Z' } })).toBe(false);
            expect(yes({ string: { contains: 'x' } })).toBe(true);
            expect(yes({ string: { contains: 'x', caseSensitive: true } })).toBe(false);
            expect(yes({ string: { eq: 'X' } })).toBe(true);
        });
    });
});
