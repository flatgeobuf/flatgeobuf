import { readFileSync } from 'node:fs';
import { createServer, type Server } from 'node:http';
import type { AddressInfo } from 'node:net';
import sirv from 'sirv';
import { afterAll, beforeAll, describe, expect, it, vi } from 'vitest';
import type { DeserializeOptions } from '../generic/deserialize.js';
import { deserialize as genericDeserialize } from '../generic.js';
import type { IGeoJsonFeature } from '../geojson/feature.js';
import { fromFeature } from '../geojson/feature.js';
import { deserialize } from '../geojson.js';
import { caseFold } from './codec.js';
import { scanFeatures } from './test-utils.js';
import { normalizeWhere, type Where } from './where.js';

const bytes = (name: string) => new Uint8Array(readFileSync(`test/data/${name}`));
const collect = async (it: AsyncGenerator<IGeoJsonFeature>) => {
    const out: IGeoJsonFeature[] = [];
    for await (const f of it) out.push(f);
    return out;
};
const names = (fs: IGeoJsonFeature[]) => fs.map((f) => f.properties?.name as string).sort();

const countries = scanFeatures(bytes('countries.fgb'));
const us = scanFeatures(bytes('UScounties.fgb'));
const allNames = countries.features.map((f) => f.properties.name as string);

describe('where', () => {
    let server: Server;
    let port: number;
    const requests: string[] = [];

    beforeAll(async () => {
        const serve = sirv('.', { dev: true, single: false });
        server = createServer((req, res) => {
            requests.push(`${req.url} ${req.headers.range}`);
            serve(req, res);
        });
        await new Promise<void>((resolve) =>
            server.listen(0, () => {
                port = (server.address() as AddressInfo).port;
                resolve();
            }),
        );
    });
    afterAll(() => new Promise<void>((resolve) => server?.close(() => resolve())));

    const url = (name: string) => `http://localhost:${port}/test/data/${name}`;

    describe('over HTTP', () => {
        it('reads one feature with a lookup using three requests', async () => {
            requests.length = 0;
            const got = await collect(deserialize(url('countries.fgb'), { where: { id: { eq: 'FRA' } } }));
            expect(got.map((f) => f.properties?.name)).toEqual(['France']);
            // The data file header, the sidecar (together), then the feature itself.
            expect(requests).toHaveLength(3);
            expect(requests.filter((r) => r.includes('.fgx'))).toEqual(['/test/data/countries.fgb.fgx bytes=0-4095']);
            expect(requests.filter((r) => !r.includes('.fgx'))[0]).toMatch(/bytes=0-/);
        });

        it('gives every feature its byte offset as id, which a lookup can be checked against', async () => {
            const got = await collect(deserialize(url('countries.fgb'), { where: { id: { eq: 'DEU' } } }));
            const want = countries.features.find((f) => f.properties.id === 'DEU');
            expect(got.map((f) => f.id)).toEqual([want?.offset]);
        });

        it('finds the same features as a scan, for every operator', async () => {
            const cases: [string, Record<string, object>, (n: string) => boolean][] = [
                ['eq', { name: { eq: 'Chad' } }, (n) => n === 'Chad'],
                ['gte/lt', { name: { gte: 'C', lt: 'D' } }, (n) => n >= 'C' && n < 'D'],
                ['gt', { name: { gt: 'Uruguay' } }, (n) => n > 'Uruguay'],
                ['lte', { name: { lte: 'Benin' } }, (n) => n <= 'Benin'],
                ['contains', { name: { contains: 'stan' } }, (n) => n.toLowerCase().includes('stan')],
                ['contains ignores case', { name: { contains: 'STAN' } }, (n) => n.toLowerCase().includes('stan')],
                [
                    'contains, case sensitive',
                    { name: { contains: 'stan', caseSensitive: true } },
                    (n) => n.includes('stan'),
                ],
                [
                    'contains, case sensitive, no match',
                    { name: { contains: 'STAN', caseSensitive: true } },
                    (n) => n.includes('STAN'),
                ],
                ['contains no match', { name: { contains: 'qqqq' } }, () => false],
            ];
            for (const [label, where, test] of cases) {
                const got = await collect(deserialize(url('countries.fgb'), { where }));
                expect(names(got), label).toEqual(allNames.filter(test).sort());
            }
        });

        it('combines conditions on different columns', async () => {
            const both = await collect(
                deserialize(url('countries.fgb'), { where: { id: { gte: 'B', lt: 'D' }, name: { contains: 'an' } } }),
            );
            const want = countries.features
                .filter((f) => (f.properties.id as string) >= 'B' && (f.properties.id as string) < 'D')
                .map((f) => f.properties.name as string)
                .filter((n) => n.toLowerCase().includes('an'))
                .sort();
            expect(want.length).toBeGreaterThan(0);
            expect(names(both)).toEqual(want);
        });

        it('combines a range and a substring on the same column', async () => {
            const got = await collect(
                deserialize(url('countries.fgb'), { where: { name: { gte: 'A', lt: 'M', contains: 'an' } } }),
            ).catch((e: Error) => e);
            // Two operators on one column are one condition, and a range cannot be combined with contains.
            expect(got).toBeInstanceOf(Error);
            expect((got as Error).message).toMatch(/combines/);
        });

        it('narrows a spatial query with an attribute condition', async () => {
            const rect = { minX: 60, minY: 20, maxX: 80, maxY: 40 };
            const spatial = await collect(deserialize(url('countries.fgb'), { rect }));
            const both = await collect(
                deserialize(url('countries.fgb'), { rect, where: { name: { contains: 'stan' } } }),
            );
            expect(spatial.length).toBeGreaterThan(both.length);
            expect(names(both)).toEqual(names(spatial).filter((n) => n.toLowerCase().includes('stan')));
            const byId = await collect(deserialize(url('countries.fgb'), { rect, where: { id: { eq: 'PAK' } } }));
            expect(names(byId)).toEqual(['Pakistan']);
            // The feature is outside the rectangle: the intersection is empty.
            const outside = await collect(deserialize(url('countries.fgb'), { rect, where: { id: { eq: 'FRA' } } }));
            expect(outside).toEqual([]);
        });

        it('uses a spatial index only when asked to', async () => {
            // poly00.fgb has a spatial index but the query does not need it.
            requests.length = 0;
            const got = await collect(deserialize(url('poly00.fgb'), { where: { EAS_ID: { gt: 170 } } }));
            expect(got.map((f) => f.properties?.EAS_ID).sort()).toEqual([171, 172, 173, 179]);
            // No request touches the spatial index: the data file is read at the header and the features.
            expect(requests.filter((r) => !r.includes('.fgx')).length).toBeLessThanOrEqual(2);
        });

        it('rejects an empty where', async () => {
            await expect(collect(deserialize(url('countries.fgb'), { where: {} }))).rejects.toThrow(/no conditions/);
        });

        it('follows an explicit sidecar location and sends the headers', async () => {
            const seen: (string | undefined)[] = [];
            const server2 = createServer((req, res) => {
                seen.push(req.headers['x-test'] as string | undefined);
                req.url = `/test/data/${req.url?.split('/').pop()}`;
                sirv('.', { dev: true, single: false })(req, res);
            });
            await new Promise<void>((r) => server2.listen(0, r));
            const p2 = (server2.address() as AddressInfo).port;
            const got = await collect(
                deserialize(url('countries.fgb'), {
                    where: { id: { eq: 'FRA' } },
                    sidecar: `http://localhost:${p2}/other.fgx`.replace('other.fgx', 'countries.fgb.fgx'),
                    headers: { 'x-test': 'yes' },
                }),
            );
            expect(got).toHaveLength(1);
            expect(seen.length).toBeGreaterThan(0);
            expect(seen.every((h) => h === 'yes')).toBe(true);
            await new Promise<void>((r) => server2.close(() => r()));
        });

        it('says what is wrong when the sidecar is missing', async () => {
            await expect(
                collect(deserialize(url('countries_nocrs.fgb'), { where: { id: { eq: 'FRA' } } })),
            ).rejects.toThrow(/Could not read the index sidecar .*countries_nocrs\.fgb\.fgx.*options\.sidecar/);
        });

        it('does not read the whole file for a selective query', async () => {
            requests.length = 0;
            await collect(deserialize(url('UScounties.fgb'), { where: { FIPS: { eq: '48201' } } }));
            const dataRanges = requests
                .filter((r) => !r.includes('.fgx'))
                .map((r) => r.split('bytes=')[1].split('-').map(Number));
            const total = dataRanges.reduce((a, [s, e]) => a + (e - s + 1), 0);
            expect(total).toBeLessThan(100_000);
            expect(requests.length).toBeLessThanOrEqual(5);
        });

        it('reads the last feature of the file without asking beyond its end', async () => {
            const last = countries.features[countries.features.length - 1];
            const got = await collect(
                deserialize(url('countries.fgb'), { where: { id: { eq: last.properties.id as string } } }),
            );
            expect(got.map((f) => f.id)).toEqual([last.offset]);
        });
    });

    describe('from memory', () => {
        it('needs the sidecar to be given', async () => {
            await expect(
                collect(deserialize(bytes('countries.fgb'), { where: { id: { eq: 'FRA' } } })),
            ).rejects.toThrow(/"sidecar" option is required/);
        });

        it('reads from bytes with a sidecar from bytes', async () => {
            const got = await collect(
                deserialize(bytes('countries.fgb'), {
                    where: { name: { contains: 'land' } },
                    sidecar: bytes('countries.fgb.fgx'),
                }),
            );
            expect(names(got)).toEqual(allNames.filter((n) => n.toLowerCase().includes('land')).sort());
        });

        it('matches the file after a scan, for many UScounties queries', async () => {
            const sidecar = bytes('UScounties.fgb.fgx');
            const data = bytes('UScounties.fgb');
            for (const state of ['TX', 'ME', 'AK', 'ZZ']) {
                const got = await collect(
                    deserialize(data, { where: { STATE: { eq: state } }, sidecar, limit: Number.POSITIVE_INFINITY }),
                );
                const want = us.features.filter((f) => f.properties.STATE === state);
                expect(got.map((f) => f.id).sort((a, b) => Number(a) - Number(b))).toEqual(want.map((f) => f.offset));
            }
            const got = await collect(
                deserialize(data, { where: { NAME: { contains: 'wash' }, STATE: { eq: 'OH' } }, sidecar }),
            );
            expect(got.map((f) => f.properties?.NAME).sort()).toEqual(
                us.features
                    .filter(
                        (f) => f.properties.STATE === 'OH' && caseFold(f.properties.NAME as string).includes('wash'),
                    )
                    .map((f) => f.properties.NAME as string)
                    .sort(),
            );
        });

        it('works through the generic API with any feature factory', async () => {
            const out: unknown[] = [];
            for await (const f of genericDeserialize(bytes('countries.fgb'), {
                where: { id: { eq: 'ITA' } },
                sidecar: bytes('countries.fgb.fgx'),
                fromFeature,
            })) {
                out.push(f);
            }
            expect(out).toHaveLength(1);
        });

        it('refuses a stream', () => {
            const stream = new ReadableStream();
            expect(() => genericDeserialize(stream, { where: { id: { eq: 'a' } }, fromFeature })).toThrow(
                /not a stream/,
            );
        });
    });

    describe('a short pattern', () => {
        const sidecar = bytes('countries.fgb.fgx');
        const data = bytes('countries.fgb');

        it('is checked on the features another condition selected', async () => {
            const got = await collect(
                deserialize(data, { where: { id: { gte: 'A', lt: 'C' }, name: { contains: 'an' } }, sidecar }),
            );
            const want = countries.features
                .filter((f) => (f.properties.id as string) < 'C')
                .map((f) => f.properties.name as string)
                .filter((n) => n.toLowerCase().includes('an'));
            expect(names(got)).toEqual(want.sort());
            const two = await collect(
                deserialize(data, { where: { id: { eq: 'FRA' }, name: { contains: 'xy' } }, sidecar }),
            );
            expect(two).toEqual([]);
        });

        it('cannot be used alone', async () => {
            await expect(collect(deserialize(data, { where: { name: { contains: 'an' } }, sidecar }))).rejects.toThrow(
                /at least 3 characters/,
            );
        });

        it('can be used with a rectangle', async () => {
            const got = await collect(
                deserialize(data, {
                    where: { name: { contains: 'an' } },
                    rect: { minX: 60, minY: 20, maxX: 80, maxY: 40 },
                    sidecar,
                }),
            );
            expect(got.length).toBeGreaterThan(0);
            expect(got.every((f) => String(f.properties?.name).toLowerCase().includes('an'))).toBe(true);
        });
    });
});

describe('validation of where', () => {
    const ok = (w: object) => normalizeWhere(w as never);
    const bad = (w: unknown, re: RegExp) => expect(() => normalizeWhere(w as never)).toThrow(re);

    it('accepts the documented forms', () => {
        expect(ok({ a: { eq: 1 } })).toEqual([{ column: 'a', eq: 1 }]);
        expect(ok({ a: { eq: 0 } })[0].eq).toBe(0);
        expect(ok({ a: { eq: false } })[0].eq).toBe(false);
        expect(ok({ a: { eq: '' } })[0].eq).toBe('');
        expect(ok({ a: { gte: 1, lt: 5 }, b: { contains: 'xyz' } })).toHaveLength(2);
    });

    it('rejects anything it does not understand instead of ignoring it', () => {
        bad(null, /expected an object/);
        bad([], /expected an object/);
        bad('a', /expected an object/);
        bad({}, /no conditions/);
        bad({ a: null }, /must be an object/);
        bad({ a: 5 }, /must be an object/);
        bad({ a: {} }, /needs one of/);
        bad({ a: { equals: 1 } }, /unknown operator "equals"/);
        bad({ a: { eq: 1, gt: 0 } }, /combines/);
        bad({ a: { contains: 'abc', gt: 'a' } }, /combines/);
        bad({ a: { gt: 1, gte: 1 } }, /both gt and gte/);
        bad({ a: { lt: 1, lte: 1 } }, /both lt and lte/);
        bad({ a: { contains: 5 } }, /needs a string/);
        bad({ a: { eq: 1, caseSensitive: true } }, /only applies to contains/);
        bad({ a: { contains: 'abc', caseSensitive: 'yes' } }, /must be a boolean/);
    });
});

describe('cancellation', () => {
    it('passes the signal to the requests for the data file and the sidecar', async () => {
        const seen: (AbortSignal | null | undefined)[] = [];
        const controller = new AbortController();
        const spy = vi.spyOn(globalThis, 'fetch').mockImplementation((_url, options) => {
            seen.push(options?.signal);
            return new Promise<Response>((_resolve, reject) => {
                options?.signal?.addEventListener('abort', () => reject(options.signal?.reason), { once: true });
            });
        });
        try {
            const first = deserialize('https://example.org/a.fgb', {
                where: { id: { eq: 'FRA' } },
                signal: controller.signal,
            }).next();
            await vi.waitFor(() => expect(seen.length).toBe(2));
            expect(seen.every((s) => s === controller.signal)).toBe(true);
            controller.abort(new Error('moved'));
            await expect(first).rejects.toBe(controller.signal.reason);
        } finally {
            spy.mockRestore();
        }
    });

    it('stops between features', async () => {
        const controller = new AbortController();
        const it = deserialize(bytes('countries.fgb'), {
            where: { name: { gte: 'A' } },
            sidecar: bytes('countries.fgb.fgx'),
            signal: controller.signal,
        });
        expect((await it.next()).done).toBe(false);
        controller.abort();
        await expect(it.next()).rejects.toBe(controller.signal.reason);
    });
});

describe('limit', () => {
    const sidecar = bytes('UScounties.fgb.fgx');
    const data = bytes('UScounties.fgb');
    const tx = us.features.filter((f) => f.properties.STATE === 'TX').map((f) => f.offset);
    const run = async (options: Partial<DeserializeOptions>) => {
        let truncated: boolean | undefined;
        let calls = 0;
        const got = await collect(
            deserialize(data, {
                sidecar,
                ...options,
                truncatedFn: (t) => {
                    truncated = t;
                    calls++;
                },
            } as DeserializeOptions),
        );
        return { got, truncated, calls, ids: got.map((f) => f.id as number) };
    };

    it('stops at 100 features by default and says so', async () => {
        expect(tx.length).toBeGreaterThan(200);
        const r = await run({ where: { STATE: { eq: 'TX' } } });
        expect(r.ids).toEqual(tx.slice(0, 100));
        expect(r.truncated).toBe(true);
        expect(r.calls).toBe(1);
    });

    it('is exact at the boundary: a result of exactly `limit` is not truncated', async () => {
        const n = tx.length;
        for (const [limit, count, truncated] of [
            [n, n, false],
            [n + 1, n, false],
            [n - 1, n - 1, true],
            [1, 1, true],
            [Number.POSITIVE_INFINITY, n, false],
        ] as const) {
            const r = await run({ where: { STATE: { eq: 'TX' } }, limit });
            expect(r.ids, `limit ${limit}`).toEqual(tx.slice(0, count));
            expect(r.truncated, `limit ${limit}`).toBe(truncated);
        }
        const none = await run({ where: { STATE: { eq: 'ZZ' } } });
        expect([none.ids, none.truncated]).toEqual([[], false]);
    });

    it('returns the first matches in file order for every kind of condition', async () => {
        const scan = (test: (p: Record<string, unknown>) => boolean) =>
            us.features.filter((f) => test(f.properties)).map((f) => f.offset);
        const cases: [string, Where, number[]][] = [
            [
                'short substring with a state',
                { STATE: { eq: 'TX' }, NAME: { contains: 'an' } },
                scan((p) => p.STATE === 'TX' && caseFold(String(p.NAME)).includes('an')),
            ],
            ['substring', { NAME: { contains: 'wash' } }, scan((p) => caseFold(String(p.NAME)).includes('wash'))],
            [
                '3 character substring',
                { NAME: { contains: 'WAS' } },
                scan((p) => caseFold(String(p.NAME)).includes('was')),
            ],
            [
                'case sensitive substring',
                { NAME: { contains: 'Was', caseSensitive: true } },
                scan((p) => String(p.NAME).includes('Was')),
            ],
            [
                'two conditions',
                { STATE: { eq: 'OH' }, FIPS: { gte: '39050' } },
                scan((p) => p.STATE === 'OH' && String(p.FIPS) >= '39050'),
            ],
        ];
        // A lone range reads the index only up to the smallest values: a cut result holds `limit` of
        // the `limit + 1` matches with the smallest values, in file order. FIPS is unique, so its
        // order is total.
        const fips = (f: { properties: Record<string, unknown> }) => String(f.properties.FIPS);
        const inRange = us.features.filter((f) => fips(f) >= '30' && fips(f) < '50');
        expect(inRange.length).toBeGreaterThan(500);
        const byValue = [...inRange].sort((a, b) => (fips(a) < fips(b) ? -1 : 1)).map((f) => f.offset);
        for (const limit of [1, 7, 100, inRange.length - 1, inRange.length, inRange.length + 1]) {
            const r = await run({ where: { FIPS: { gte: '30', lt: '50' } }, limit });
            const label = `range limit ${limit}`;
            expect(r.ids.length, label).toBe(Math.min(limit, inRange.length));
            expect(r.ids, label).toEqual([...r.ids].sort((a, b) => a - b));
            expect(r.truncated, label).toBe(inRange.length > limit);
            const pool = new Set(byValue.slice(0, limit + 1));
            expect(
                r.ids.every((o) => pool.has(o)),
                label,
            ).toBe(true);
        }
        for (const [label, where, all] of cases) {
            expect(all.length, label).toBeGreaterThan(5);
            for (const limit of [1, 5, all.length - 1, all.length, all.length + 1]) {
                const r = await run({ where, limit });
                expect(r.ids, `${label} limit ${limit}`).toEqual(all.slice(0, limit));
                expect(r.truncated, `${label} limit ${limit}`).toBe(all.length > limit);
            }
        }
    });

    it('applies the limit after the spatial filter', async () => {
        const rect = { minX: -106.88, minY: 36.75, maxX: -101.11, maxY: 41.24 };
        const inside = new Set((await collect(deserialize(data, { rect }))).map((f) => String(f.properties?.FIPS)));
        expect(inside.size).toBe(86);
        // STATE is not given: a short substring that only the rectangle narrows.
        const r = await run({ where: { NAME: { contains: 'an' } }, rect, limit: 10 });
        expect(r.ids.length).toBe(10);
        expect(r.got.every((f) => String(f.properties?.NAME).toLowerCase().includes('an'))).toBe(true);
        expect(r.truncated).toBe(true);
        const every = await run({ where: { NAME: { contains: 'an' } }, rect, limit: 1000 });
        expect(r.ids).toEqual(every.ids.slice(0, 10));
        expect(every.truncated).toBe(false);
        expect(every.got.every((f) => inside.has(String(f.properties?.FIPS)))).toBe(true);
        expect(r.got.every((f) => inside.has(String(f.properties?.FIPS)))).toBe(true);
    });

    it('does not call truncatedFn when the consumer stops early or the query fails', async () => {
        const seen: boolean[] = [];
        const it = deserialize(data, { where: { STATE: { eq: 'TX' } }, sidecar, truncatedFn: (t) => seen.push(t) });
        await it.next();
        await it.return(undefined);
        expect(seen).toEqual([]);
        await expect(
            collect(deserialize(data, { where: { NOPE: { eq: 1 } }, sidecar, truncatedFn: (t) => seen.push(t) })),
        ).rejects.toThrow();
        expect(seen).toEqual([]);
    });

    it('rejects a limit that is not a positive integer or Infinity', async () => {
        for (const limit of [0, -1, 1.5, Number.NaN, '5' as unknown as number]) {
            await expect(run({ where: { STATE: { eq: 'TX' } }, limit }), String(limit)).rejects.toThrow(
                /positive integer/,
            );
        }
        expect(() => genericDeserialize(data, { limit: 5, fromFeature })).toThrow(/only apply together with "where"/);
        expect(() => genericDeserialize(data, { truncatedFn: () => {}, fromFeature })).toThrow(/only apply/);
    });

    it('reads fewer features over HTTP when the limit is small', async () => {
        const serve = sirv('.', { dev: true, single: false });
        const requests: string[] = [];
        const server = createServer((req, res) => {
            requests.push(`${req.url} ${req.headers.range}`);
            serve(req, res);
        });
        await new Promise<void>((r) => server.listen(0, r));
        const url = `http://localhost:${(server.address() as AddressInfo).port}/test/data/UScounties.fgb`;
        const dataBytes = async (options: Partial<DeserializeOptions>) => {
            requests.length = 0;
            const got = await collect(
                deserialize(url, { where: { NAME: { contains: 'son' } }, ...options } as DeserializeOptions),
            );
            const total = requests
                .filter((r) => !r.includes('.fgx'))
                .map((r) => r.split('bytes=')[1].split('-').map(Number))
                .reduce((a, [s, e]) => a + (e - s + 1), 0);
            return { total, n: got.length };
        };
        const sons = us.features.filter((f) => String(f.properties.NAME).toLowerCase().includes('son')).length;
        expect(sons).toBeGreaterThan(150);
        const small = await dataBytes({ limit: 5 });
        const dflt = await dataBytes({});
        const all = await dataBytes({ limit: Number.POSITIVE_INFINITY });
        await new Promise<void>((r) => server.close(() => r()));
        expect(small.n).toBe(5);
        expect(dflt.n).toBe(100);
        expect(all.n).toBeGreaterThan(100);
        expect(small.total).toBeLessThan(dflt.total);
        expect(dflt.total).toBeLessThan(all.total);
    });
});

describe('with OpenLayers', () => {
    it('reads features that satisfy a where, and still refuses a URL without rect or where', async () => {
        const { deserialize: olDeserialize } = await import('../ol.js');
        const out = [];
        for await (const f of olDeserialize(bytes('countries.fgb'), {
            where: { id: { eq: 'FRA' } },
            sidecar: bytes('countries.fgb.fgx'),
        })) {
            out.push(f);
        }
        expect(out).toHaveLength(1);
        expect(() => olDeserialize('http://localhost:1/x.fgb')).toThrow(/missing rect/);
    });
});

describe('backward compatibility', () => {
    it('leaves the existing options working without a where', async () => {
        const options: DeserializeOptions = { rect: { minX: -106.88, minY: 36.75, maxX: -101.11, maxY: 41.24 } };
        expect((await collect(deserialize(bytes('UScounties.fgb'), options))).length).toBe(86);
        expect((await collect(deserialize(bytes('countries.fgb')))).length).toBe(179);
    });

    it('does not change what an empty or absent where does', async () => {
        const all = await collect(deserialize(bytes('countries.fgb'), { where: undefined }));
        expect(all).toHaveLength(179);
    });
});
