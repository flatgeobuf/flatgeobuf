import { readFileSync } from 'node:fs';
import { describe, expect, it } from 'vitest';
import { ColumnType } from '../flat-geobuf/column-type.js';
import {
    caseFold,
    cmpKeys,
    datetimeKey,
    foldCodePoint,
    keyBound,
    keyFromQuery,
    keyFromRaw,
    keyKindForColumn,
    readVarint,
    SidecarError,
    trigramKeys,
    withinBounds,
} from './codec.js';
import { decodeList, intersect, parseInternal, parseLeaf } from './tree.js';

const text = (b: Uint8Array) => new TextDecoder().decode(b);
const varint = (v: number): number[] => {
    const out: number[] = [];
    let x = v;
    while (x >= 0x80) {
        out.push((x % 0x80) | 0x80);
        x = Math.floor(x / 0x80);
    }
    out.push(x);
    return out;
};
const secs = (s: string) => {
    const k = datetimeKey(s);
    const dv = new DataView(k.buffer);
    return [Number(dv.getBigInt64(0, true)), dv.getUint32(8, true)];
};
const kind = (t: ColumnType) => keyKindForColumn(t) as NonNullable<ReturnType<typeof keyKindForColumn>>;

describe('varint', () => {
    it.each([0, 1, 127, 128, 300, 16383, 16384, 2 ** 32 - 1, 2 ** 32, Number.MAX_SAFE_INTEGER])(
        'round trips %d',
        (v) => {
            const bytes = new Uint8Array(varint(v));
            const pos = { p: 0 };
            expect(readVarint(bytes, pos)).toBe(v);
            expect(pos.p).toBe(bytes.length);
        },
    );

    it('rejects truncated, too large and overlong values', () => {
        expect(() => readVarint(new Uint8Array([0x80]), { p: 0 })).toThrow(SidecarError);
        expect(() => readVarint(new Uint8Array(10).fill(0xff), { p: 0 })).toThrow(SidecarError);
        // 2^53 is the first value that is not safely representable.
        expect(() => readVarint(new Uint8Array(varint(2 ** 53)), { p: 0 })).toThrow(/2\^53/);
        // Eleven continuation bytes.
        expect(() => readVarint(new Uint8Array([...new Array(11).fill(0x80), 0]), { p: 0 })).toThrow(SidecarError);
    });
});

describe('datetime keys', () => {
    it('parses like the Rust implementation', () => {
        expect(secs('1970-01-01T00:00:00Z')).toEqual([0, 0]);
        expect(secs('1970-01-01T00:00:00')).toEqual([0, 0]);
        expect(secs('1970-01-01T01:00:00+01:00')).toEqual([0, 0]);
        expect(secs('1969-12-31T23:59:59.5Z')).toEqual([-1, 500_000_000]);
        expect(secs('2000-03-01 00:00:00.000000001Z')).toEqual([951_868_800, 1]);
        expect(secs('2024-02-29T12:00:00-0530')).toEqual([1_709_227_800, 0]);
    });

    it('rejects values the writer would reject', () => {
        for (const bad of [
            '2023-02-29T00:00:00Z',
            '2023-01-01',
            '2023-01-01T00:00:00.1234567891Z',
            '2023-13-01T00:00:00Z',
            '2023-01-01T24:00:00Z',
            '2023-01-01T00:00:00+24:00',
            '2023-01-01T00:00:00 Z',
            'nonsense',
        ]) {
            expect(() => datetimeKey(bad), bad).toThrow(SidecarError);
        }
    });

    it('accepts a Date and orders by instant, then nanoseconds', () => {
        const k = kind(ColumnType.DateTime);
        const a = keyFromQuery(k, new Date('2020-01-01T00:00:00.250Z'));
        expect(secs('2020-01-01T00:00:00.25Z')).toEqual([Date.parse('2020-01-01T00:00:00Z') / 1000, 250_000_000]);
        expect(cmpKeys(k, a, datetimeKey('2020-01-01T00:00:00.25Z'))).toBe(0);
        expect(cmpKeys(k, a, datetimeKey('2020-01-01T00:00:00.26Z'))).toBe(-1);
        expect(cmpKeys(k, datetimeKey('1969-12-31T23:59:59Z'), datetimeKey('1970-01-01T00:00:00Z'))).toBe(-1);
        expect(() => keyFromQuery(k, new Date(Number.NaN))).toThrow(SidecarError);
    });
});

describe('B-tree keys', () => {
    it('orders signed integers, including 64 bit values beyond 2^53', () => {
        const k2 = kind(ColumnType.Short);
        expect(cmpKeys(k2, keyFromQuery(k2, -2), keyFromQuery(k2, 1))).toBe(-1);
        expect(() => keyFromQuery(k2, 40_000)).toThrow(/out of range/);
        const k8 = kind(ColumnType.Long);
        const big = 2n ** 62n;
        expect(cmpKeys(k8, keyFromQuery(k8, big), keyFromQuery(k8, big + 1n))).toBe(-1);
        expect(cmpKeys(k8, keyFromQuery(k8, -big), keyFromQuery(k8, 5))).toBe(-1);
        expect(() => keyFromQuery(k8, 2n ** 63n)).toThrow(/out of range/);
        expect(() => keyFromQuery(k8, 1.5)).toThrow(/not an integer/);
    });

    it('orders unsigned integers', () => {
        const k1 = kind(ColumnType.UByte);
        expect(cmpKeys(k1, keyFromQuery(k1, 200), keyFromQuery(k1, 3))).toBe(1);
        expect(() => keyFromQuery(k1, 256)).toThrow(/out of range/);
        expect(() => keyFromQuery(k1, -1)).toThrow(/out of range/);
        const k8 = kind(ColumnType.ULong);
        expect(cmpKeys(k8, keyFromQuery(k8, 2n ** 64n - 1n), keyFromQuery(k8, 2n ** 63n))).toBe(1);
    });

    it('normalizes -0 and NaN and puts NaN last', () => {
        for (const t of [ColumnType.Float, ColumnType.Double]) {
            const k = kind(t);
            expect(keyFromQuery(k, -0)).toEqual(keyFromQuery(k, 0));
            expect(keyFromQuery(k, Number.NaN)).toEqual(keyFromQuery(k, Number.NaN));
            expect(cmpKeys(k, keyFromQuery(k, Number.POSITIVE_INFINITY), keyFromQuery(k, Number.NaN))).toBe(-1);
            expect(cmpKeys(k, keyFromQuery(k, Number.NaN), keyFromQuery(k, Number.NaN))).toBe(0);
            expect(cmpKeys(k, keyFromQuery(k, -1.5), keyFromQuery(k, 2))).toBe(-1);
        }
        expect([...keyFromQuery(kind(ColumnType.Double), Number.NaN)]).toEqual([0, 0, 0, 0, 0, 0, 0xf8, 0x7f]);
        expect([...keyFromQuery(kind(ColumnType.Float), Number.NaN)]).toEqual([0, 0, 0xc0, 0x7f]);
        // A Float column compares the value as stored: rounded to 32 bit.
        const f = kind(ColumnType.Float);
        expect(keyFromQuery(f, 0.1)).toEqual(keyFromQuery(f, Math.fround(0.1)));
    });

    it('orders strings bytewise and rejects values of another type', () => {
        const k = kind(ColumnType.String);
        expect(cmpKeys(k, keyFromQuery(k, 'a'), keyFromQuery(k, 'ab'))).toBe(-1);
        // U+FF5E (3 bytes) sorts after U+1F600 (4 bytes) only if compared as UTF-16; bytewise it is before.
        expect(cmpKeys(k, keyFromQuery(k, '\uff5e'), keyFromQuery(k, '\u{1f600}'))).toBe(-1);
        expect(() => keyFromQuery(k, 5)).toThrow(/does not match/);
        expect(() => keyFromQuery(kind(ColumnType.Bool), 1)).toThrow(/does not match/);
        expect(() => keyFromQuery(kind(ColumnType.Int), 'x')).toThrow(/does not match/);
        expect(keyKindForColumn(ColumnType.Json)).toBeUndefined();
        expect(keyKindForColumn(ColumnType.Binary)).toBeUndefined();
    });
});

describe('keys of values found in a feature', () => {
    const le = (width: number, write: (v: DataView) => void) => {
        const b = new Uint8Array(width);
        write(new DataView(b.buffer));
        return b;
    };
    const kind = (t: ColumnType) => keyKindForColumn(t) as NonNullable<ReturnType<typeof keyKindForColumn>>;

    it('gives the key that the index holds for the same value', () => {
        const f64 = (x: number) => le(8, (v) => v.setFloat64(0, x, true));
        const f32 = (x: number) => le(4, (v) => v.setFloat32(0, x, true));
        const nanBits = (hi: number, lo: number) =>
            le(8, (v) => {
                v.setUint32(0, lo, true);
                v.setUint32(4, hi, true);
            });
        const same = (k: ReturnType<typeof kind>, raw: Uint8Array, query: Parameters<typeof keyFromQuery>[1]) =>
            expect(Array.from(keyFromRaw(k, raw)), `${JSON.stringify(k)} ${String(query)}`).toEqual(
                Array.from(keyFromQuery(k, query)),
            );
        const d = kind(ColumnType.Double);
        same(d, f64(-0), 0);
        same(d, f64(-0), -0);
        same(d, f64(1.5), 1.5);
        same(d, f64(Number.NaN), Number.NaN);
        // Other NaN bit patterns are the same key.
        same(d, nanBits(0xfff80000, 1), Number.NaN);
        same(d, nanBits(0x7ff00000, 7), Number.NaN);
        same(d, f64(Number.NEGATIVE_INFINITY), Number.NEGATIVE_INFINITY);
        const fl = kind(ColumnType.Float);
        same(fl, f32(-0), 0);
        same(fl, f32(0.1), 0.1);
        same(fl, f32(Number.NaN), Number.NaN);
        same(
            fl,
            le(4, (v) => v.setUint32(0, 0xffc00001, true)),
            Number.NaN,
        );
        const b = kind(ColumnType.Bool);
        same(b, new Uint8Array([0]), false);
        same(b, new Uint8Array([1]), true);
        // Any non-zero byte is true, as in the writer.
        same(b, new Uint8Array([2]), true);
        same(b, new Uint8Array([255]), true);
        same(
            kind(ColumnType.Int),
            le(4, (v) => v.setInt32(0, -5, true)),
            -5,
        );
        same(kind(ColumnType.UByte), new Uint8Array([255]), 255);
        same(
            kind(ColumnType.Long),
            le(8, (v) => v.setBigInt64(0, -(2n ** 63n), true)),
            -(2n ** 63n),
        );
        same(
            kind(ColumnType.ULong),
            le(8, (v) => v.setBigUint64(0, 2n ** 64n - 1n, true)),
            2n ** 64n - 1n,
        );
        same(kind(ColumnType.String), new TextEncoder().encode('Stra\u00dfe'), 'Stra\u00dfe');
        const dt = (s: string) => new TextEncoder().encode(s);
        same(kind(ColumnType.DateTime), dt('2020-02-29T14:34:56+02:00'), '2020-02-29T12:34:56Z');
        same(kind(ColumnType.DateTime), dt('2020-02-29T12:34:56'), '2020-02-29T12:34:56Z');
    });

    it('rejects a value of the wrong size', () => {
        expect(() => keyFromRaw(kind(ColumnType.Int), new Uint8Array(3))).toThrow(SidecarError);
        expect(() => keyFromRaw(kind(ColumnType.Double), new Uint8Array(4))).toThrow(SidecarError);
        expect(() => keyFromRaw(kind(ColumnType.Float), new Uint8Array(8))).toThrow(SidecarError);
        expect(() => keyFromRaw(kind(ColumnType.Bool), new Uint8Array(2))).toThrow(SidecarError);
        expect(() => keyFromRaw(kind(ColumnType.DateTime), new TextEncoder().encode('not a time'))).toThrow(
            SidecarError,
        );
    });

    it('tests bounds with inclusive and exclusive ends', () => {
        const k = kind(ColumnType.Int);
        const key = (n: number) => keyFromQuery(k, n);
        const within = (n: number, lo: [number, boolean] | undefined, hi: [number, boolean] | undefined) =>
            withinBounds(k, key(n), lo && keyBound(k, lo[0], lo[1]), hi && keyBound(k, hi[0], hi[1]));
        expect(within(5, [5, true], [10, true])).toBe(true);
        expect(within(5, [5, false], [10, true])).toBe(false);
        expect(within(10, [5, true], [10, true])).toBe(true);
        expect(within(10, [5, true], [10, false])).toBe(false);
        expect(within(4, [5, true], undefined)).toBe(false);
        expect(within(11, undefined, [10, true])).toBe(false);
        expect(within(-1000, undefined, undefined)).toBe(true);
        expect(keyBound(k, undefined, true)).toBeUndefined();
    });
});

describe('case folding and trigrams', () => {
    it('folds like the Rust implementation', () => {
        expect(caseFold('Stra\u00dfe \u00c4rger')).toBe('stra\u00dfe \u00e4rger');
        expect(caseFold('\u1e9e')).toBe('\u00df');
        expect(caseFold('\u{10400}')).toBe('\u{10428}');
        // No normalization: composed and decomposed forms stay different.
        expect(caseFold('\u00e9')).not.toBe(caseFold('e\u0301'));
        expect(text(trigramKeys('abab')[0])).toBe('aba');
        expect(trigramKeys('abab').map(text)).toEqual(['aba', 'bab']);
        expect(trigramKeys('ab')).toEqual([]);
        expect(trigramKeys('\u00e4\u00f6\u00fc').map(text)).toEqual(['\u00e4\u00f6\u00fc']);
        // Code points, not UTF-16 units: three emoji are one trigram.
        expect(trigramKeys('\u{1f600}\u{1f601}\u{1f602}').length).toBe(1);
    });

    it('matches the Rust case folding table for every code point', () => {
        const rust = readFileSync('src/rust/src/index_sidecar/casefold_table.rs', 'utf8');
        const expected = new Map<number, number>();
        for (const m of rust.matchAll(/\(0x([0-9A-Fa-f]+), 0x([0-9A-Fa-f]+)\)/g)) {
            expected.set(Number.parseInt(m[1], 16), Number.parseInt(m[2], 16));
        }
        expect(expected.size).toBe(1512);
        for (let c = 0; c <= 0x10ffff; c++) {
            if (c >= 0xd800 && c <= 0xdfff) continue;
            const want = expected.get(c) ?? c;
            if (foldCodePoint(c) !== want) expect(foldCodePoint(c), `U+${c.toString(16)}`).toBe(want);
        }
    });
});

describe('pages and lists', () => {
    const kUtf8 = kind(ColumnType.String);
    const enc = (s: string) => [...new TextEncoder().encode(s)];
    const page = (n: number, body: number[]) => new Uint8Array([n, 0, 0, 0, ...body]);

    it('parses leaf and internal pages', () => {
        const leaf = page(2, [
            ...varint(1),
            ...enc('a'),
            ...varint(1),
            ...varint(77),
            ...varint(2),
            ...enc('bc'),
            ...varint(3),
            ...varint(10),
            ...varint(5),
        ]);
        const e = parseLeaf(leaf, kUtf8, 100);
        expect(e.map((x) => [text(x.key), x.count, x.inline, x.listOffset, x.listLength])).toEqual([
            ['a', 1, 77, undefined, undefined],
            ['bc', 3, undefined, 10, 5],
        ]);
        const internal = page(1, [...varint(1), ...enc('a'), ...varint(4), ...varint(20)]);
        expect(parseInternal(internal, kUtf8, 100).map((c) => [text(c.key), c.offset, c.length])).toEqual([
            ['a', 4, 20],
        ]);
    });

    it('rejects malformed pages', () => {
        const bad: [string, Uint8Array][] = [
            ['empty', new Uint8Array(0)],
            ['zero entries', page(0, [])],
            ['count above the length', page(200, [1])],
            ['trailing byte', page(1, [...varint(1), ...enc('a'), ...varint(1), ...varint(1), 0])],
            ['key past the page', page(1, [...varint(50), ...enc('a')])],
            ['zero count', page(1, [...varint(1), ...enc('a'), ...varint(0)])],
            ['list outside the blob', page(1, [...varint(1), ...enc('a'), ...varint(2), ...varint(99), ...varint(9)])],
        ];
        for (const [name, b] of bad) expect(() => parseLeaf(b, kUtf8, 100), name).toThrow(SidecarError);
        expect(() =>
            parseInternal(page(1, [...varint(1), ...enc('a'), ...varint(99), ...varint(9)]), kUtf8, 100),
        ).toThrow(SidecarError);
        expect(() =>
            parseInternal(page(1, [...varint(1), ...enc('a'), ...varint(0), ...varint(0)]), kUtf8, 100),
        ).toThrow(SidecarError);
        const i32 = kind(ColumnType.Int);
        expect(() => parseLeaf(page(1, [...varint(3), 1, 2, 3, ...varint(1), ...varint(1)]), i32, 100)).toThrow(
            /invalid length/,
        );
    });

    it('decodes posting lists and rejects bad ones', () => {
        expect(decodeList(new Uint8Array([5, 3, 200, 1]), 3)).toEqual([5, 8, 208]);
        expect(() => decodeList(new Uint8Array([5, 0]), 2)).toThrow(/ascending/);
        expect(() => decodeList(new Uint8Array([5, 3]), 3)).toThrow(SidecarError);
        expect(() => decodeList(new Uint8Array([5, 3, 9]), 2)).toThrow(/trailing/);
        expect(() => decodeList(new Uint8Array([5]), 9)).toThrow(/count exceeds/);
    });

    it('intersects ascending lists', () => {
        expect(intersect([1, 3, 5, 9], [2, 3, 9, 10])).toEqual([3, 9]);
        expect(intersect([], [1])).toEqual([]);
    });
});
