import { ColumnType } from '../flat-geobuf/column-type.js';
import { CASE_FOLD_RUNS } from './casefold-table.js';

/** Thrown for a malformed or unusable sidecar and for queries that do not fit an index. */
export class SidecarError extends Error {
    constructor(message: string) {
        super(`Index sidecar: ${message}`);
        this.name = 'SidecarError';
    }
}

export function fail(message: string): never {
    throw new SidecarError(message);
}

/** Value to look up in a B-tree index. Which one fits depends on the column type. */
export type KeyValue = number | bigint | boolean | string | Date;

/**
 * Read an unsigned LEB128 varint. Values above 2^53 - 1 cannot be represented exactly and are
 * rejected, which is far beyond any offset or count a file of practical size contains.
 */
export function readVarint(buf: Uint8Array, pos: { p: number }): number {
    let result = 0;
    let shift = 0;
    for (;;) {
        if (pos.p >= buf.length) fail('truncated varint');
        const b = buf[pos.p++];
        // Doubles round monotonically, so a true value of 2^53 or more is never below the limit.
        result += (b & 0x7f) * 2 ** shift;
        if (result > Number.MAX_SAFE_INTEGER) fail('varint exceeds 2^53 - 1');
        if ((b & 0x80) === 0) return result;
        shift += 7;
        if (shift > 63) fail('varint overflows 64 bits');
    }
}

/** How the key bytes of an index are interpreted and ordered. */
export type KeyKind =
    | { kind: 'bool' }
    | { kind: 'signed'; width: 1 | 2 | 4 | 8 }
    | { kind: 'unsigned'; width: 1 | 2 | 4 | 8 }
    | { kind: 'float32' }
    | { kind: 'float64' }
    | { kind: 'utf8' }
    | { kind: 'datetime' }
    /** Key of an index on several columns, in the encoding of {@link compositeComponent}. */
    | { kind: 'composite' };

/** Key kind of a B-tree on a column type, undefined for unsupported types (Json, Binary). */
export function keyKindForColumn(type: ColumnType): KeyKind | undefined {
    switch (type) {
        case ColumnType.Bool:
            return { kind: 'bool' };
        case ColumnType.Byte:
            return { kind: 'signed', width: 1 };
        case ColumnType.Short:
            return { kind: 'signed', width: 2 };
        case ColumnType.Int:
            return { kind: 'signed', width: 4 };
        case ColumnType.Long:
            return { kind: 'signed', width: 8 };
        case ColumnType.UByte:
            return { kind: 'unsigned', width: 1 };
        case ColumnType.UShort:
            return { kind: 'unsigned', width: 2 };
        case ColumnType.UInt:
            return { kind: 'unsigned', width: 4 };
        case ColumnType.ULong:
            return { kind: 'unsigned', width: 8 };
        case ColumnType.Float:
            return { kind: 'float32' };
        case ColumnType.Double:
            return { kind: 'float64' };
        case ColumnType.String:
            return { kind: 'utf8' };
        case ColumnType.DateTime:
            return { kind: 'datetime' };
        default:
            return undefined;
    }
}

export function validKeyLength(k: KeyKind, n: number): boolean {
    switch (k.kind) {
        case 'bool':
            return n === 1;
        case 'signed':
        case 'unsigned':
            return n === k.width;
        case 'float32':
            return n === 4;
        case 'float64':
            return n === 8;
        case 'datetime':
            return n === 12;
        case 'utf8':
        case 'composite':
            return true;
    }
}

function leUnsigned(b: Uint8Array): bigint {
    let v = 0n;
    for (let i = b.length - 1; i >= 0; i--) v = (v << 8n) | BigInt(b[i]);
    return v;
}

function leSigned(b: Uint8Array): bigint {
    return BigInt.asIntN(b.length * 8, leUnsigned(b));
}

function view(b: Uint8Array): DataView {
    return new DataView(b.buffer, b.byteOffset, b.byteLength);
}

function cmpNumber(x: number, y: number): number {
    const xn = Number.isNaN(x);
    const yn = Number.isNaN(y);
    if (xn || yn) return xn && yn ? 0 : xn ? 1 : -1;
    return x < y ? -1 : x > y ? 1 : 0;
}

function cmpBigint(x: bigint, y: bigint): number {
    return x < y ? -1 : x > y ? 1 : 0;
}

/** Unsigned bytewise comparison, which is the code point order of valid UTF-8. */
export function cmpBytes(a: Uint8Array, b: Uint8Array): number {
    const n = Math.min(a.length, b.length);
    for (let i = 0; i < n; i++) if (a[i] !== b[i]) return a[i] < b[i] ? -1 : 1;
    return a.length === b.length ? 0 : a.length < b.length ? -1 : 1;
}

/** Compare two keys of the given kind. Keys must satisfy `validKeyLength`. */
export function cmpKeys(k: KeyKind, a: Uint8Array, b: Uint8Array): number {
    switch (k.kind) {
        case 'bool':
        case 'unsigned':
            return cmpBigint(leUnsigned(a), leUnsigned(b));
        case 'signed':
            return cmpBigint(leSigned(a), leSigned(b));
        case 'float32':
            return cmpNumber(view(a).getFloat32(0, true), view(b).getFloat32(0, true));
        case 'float64':
            return cmpNumber(view(a).getFloat64(0, true), view(b).getFloat64(0, true));
        case 'utf8':
        case 'composite':
            return cmpBytes(a, b);
        case 'datetime': {
            const c = cmpBigint(leSigned(a.subarray(0, 8)), leSigned(b.subarray(0, 8)));
            return c !== 0 ? c : cmpBigint(leUnsigned(a.subarray(8, 12)), leUnsigned(b.subarray(8, 12)));
        }
    }
}

function signedBytes(v: bigint, width: number): Uint8Array {
    const out = new Uint8Array(width);
    let x = BigInt.asUintN(width * 8, v);
    for (let i = 0; i < width; i++) {
        out[i] = Number(x & 0xffn);
        x >>= 8n;
    }
    return out;
}

function toBigint(v: KeyValue): bigint {
    if (typeof v === 'bigint') return v;
    if (typeof v === 'number') {
        if (!Number.isInteger(v)) fail('query value is not an integer');
        return BigInt(v);
    }
    return fail('query value does not match the column type');
}

function intKey(v: KeyValue, width: number, signed: boolean): Uint8Array {
    const x = toBigint(v);
    const bits = BigInt(width * 8);
    const [lo, hi] = signed ? [-(1n << (bits - 1n)), (1n << (bits - 1n)) - 1n] : [0n, (1n << bits) - 1n];
    if (x < lo || x > hi) fail('integer out of range for the column type');
    return signedBytes(x, width);
}

function floatKey(v: KeyValue, width: 4 | 8): Uint8Array {
    if (typeof v !== 'number') return fail('query value does not match the column type');
    const out = new Uint8Array(width);
    const dv = view(out);
    // -0 is stored as +0 and every NaN as the quiet NaN, see the spec.
    let x = Number.isNaN(v) ? Number.NaN : v === 0 ? 0 : v;
    if (width === 4) {
        x = Math.fround(x);
        if (Number.isNaN(x)) dv.setUint32(0, 0x7fc00000, true);
        else dv.setFloat32(0, x === 0 ? 0 : x, true);
    } else if (Number.isNaN(x)) {
        dv.setUint32(0, 0, true);
        dv.setUint32(4, 0x7ff80000, true);
    } else {
        dv.setFloat64(0, x, true);
    }
    return out;
}

function daysFromCivil(y: number, m: number, d: number): number {
    const yy = m <= 2 ? y - 1 : y;
    const era = Math.floor(yy / 400);
    const yoe = yy - era * 400;
    const mp = (m + 9) % 12;
    const doy = Math.floor((153 * mp + 2) / 5) + d - 1;
    const doe = yoe * 365 + Math.floor(yoe / 4) - Math.floor(yoe / 100) + doy;
    return era * 146097 + doe - 719468;
}

function daysInMonth(y: number, m: number): number {
    const leap = (y % 4 === 0 && y % 100 !== 0) || y % 400 === 0;
    if (m === 2) return leap ? 29 : 28;
    return m === 4 || m === 6 || m === 9 || m === 11 ? 30 : 31;
}

const DATETIME = /^(\d{4})-(\d{2})-(\d{2})[T ](\d{2}):(\d{2}):(\d{2})(?:\.(\d+))?(Z|z|[+-]\d{2}(?::?\d{2})?)?$/;

/**
 * Parse `YYYY-MM-DDTHH:MM:SS[.f{1,9}][Z|+HH[:MM]|-HH[:MM]]` into key bytes: i64 seconds since the
 * epoch and u32 nanoseconds, little-endian. A value without a zone is read as UTC.
 */
export function datetimeKey(s: string): Uint8Array {
    const m = DATETIME.exec(s);
    if (!m) return fail(`cannot parse DateTime value ${JSON.stringify(s)}`);
    const [y, mo, d, h, mi, sec] = [m[1], m[2], m[3], m[4], m[5], m[6]].map(Number);
    const frac = m[7] ?? '';
    if (frac.length > 9) return fail('DateTime has more than nanosecond precision');
    const nanos = frac === '' ? 0 : Number(frac.padEnd(9, '0'));
    let off = 0;
    const zone = m[8];
    if (zone && zone !== 'Z' && zone !== 'z') {
        const digits = zone.slice(1).replace(':', '');
        const hh = Number(digits.slice(0, 2));
        const mm = digits.length > 2 ? Number(digits.slice(2)) : 0;
        if (hh > 23 || mm > 59) return fail(`cannot parse DateTime value ${JSON.stringify(s)}`);
        off = (hh * 3600 + mm * 60) * (zone[0] === '-' ? -1 : 1);
    }
    if (mo < 1 || mo > 12 || d < 1 || d > daysInMonth(y, mo) || h > 23 || mi > 59 || sec > 59) {
        return fail(`cannot parse DateTime value ${JSON.stringify(s)}`);
    }
    const secs = daysFromCivil(y, mo, d) * 86400 + h * 3600 + mi * 60 + sec - off;
    const out = new Uint8Array(12);
    const dv = view(out);
    dv.setBigInt64(0, BigInt(secs), true);
    dv.setUint32(8, nanos, true);
    return out;
}

/**
 * Key bytes for the raw bytes of a property value of a feature, derived the way the writer derives
 * the key of the index, so that a value found in a feature compares with a query key exactly as
 * the index would. Integers are stored as their key, little-endian.
 */
export function keyFromRaw(k: KeyKind, raw: Uint8Array): Uint8Array {
    switch (k.kind) {
        case 'bool':
            if (raw.length !== 1) return fail('bad Bool value');
            return new Uint8Array([raw[0] !== 0 ? 1 : 0]);
        case 'signed':
        case 'unsigned':
            if (raw.length !== k.width) return fail('bad integer value length');
            return raw;
        case 'float32':
            if (raw.length !== 4) return fail('bad Float value');
            return floatKey(view(raw).getFloat32(0, true), 4);
        case 'float64':
            if (raw.length !== 8) return fail('bad Double value');
            return floatKey(view(raw).getFloat64(0, true), 8);
        case 'utf8':
            return raw;
        case 'datetime':
            return datetimeKey(new TextDecoder().decode(raw));
        case 'composite':
            return fail('a composite key is built from the keys of its columns');
    }
}

/** A bound of a range as a key, or undefined if there is none. */
export type KeyBound = { key: Uint8Array; inclusive: boolean } | undefined;

/** A bound of a range as a key, or undefined if the query has none. */
export function keyBound(kind: KeyKind, value: KeyValue | undefined, inclusive: boolean): KeyBound {
    return value === undefined ? undefined : { key: keyFromQuery(kind, value), inclusive };
}

/** True if the key is within the bounds. The index and the check on a feature use this same test. */
export function withinBounds(kind: KeyKind, key: Uint8Array, lo: KeyBound, hi: KeyBound): boolean {
    if (lo) {
        const c = cmpKeys(kind, key, lo.key);
        if (c < 0 || (c === 0 && !lo.inclusive)) return false;
    }
    if (hi) {
        const c = cmpKeys(kind, key, hi.key);
        if (c > 0 || (c === 0 && !hi.inclusive)) return false;
    }
    return true;
}

/** Key bytes for a query value, validated against the column's key kind. */
export function keyFromQuery(k: KeyKind, v: KeyValue): Uint8Array {
    switch (k.kind) {
        case 'signed':
            return intKey(v, k.width, true);
        case 'unsigned':
            return intKey(v, k.width, false);
        case 'bool':
            if (typeof v !== 'boolean') return fail('query value does not match the column type');
            return new Uint8Array([v ? 1 : 0]);
        case 'float32':
            return floatKey(v, 4);
        case 'float64':
            return floatKey(v, 8);
        case 'utf8':
            if (typeof v !== 'string') return fail('query value does not match the column type');
            return new TextEncoder().encode(v);
        case 'composite':
            return fail('a composite key is built from the keys of its columns');
        case 'datetime':
            if (v instanceof Date) {
                if (Number.isNaN(v.getTime())) return fail('invalid Date');
                const out = new Uint8Array(12);
                const ms = v.getTime();
                const dv = view(out);
                dv.setBigInt64(0, BigInt(Math.floor(ms / 1000)), true);
                dv.setUint32(8, (((ms % 1000) + 1000) % 1000) * 1_000_000, true);
                return out;
            }
            if (typeof v !== 'string') return fail('query value does not match the column type');
            return datetimeKey(v);
    }
}

/**
 * The byte comparable form of the key of one column, as a component of a composite key (spec
 * section 8.1). `key` is as made by {@link keyFromRaw} or {@link keyFromQuery}. Comparing the
 * results as bytes orders values the way {@link cmpKeys} orders the keys of `kind`, and a component
 * is self delimiting, so a prefix of components is a prefix of bytes.
 */
export function compositeComponent(kind: KeyKind, key: Uint8Array): Uint8Array {
    switch (kind.kind) {
        case 'bool':
            return new Uint8Array([key[0]]);
        case 'unsigned':
            return Uint8Array.from(key).reverse();
        case 'signed': {
            const out = Uint8Array.from(key).reverse();
            out[0] ^= 0x80;
            return out;
        }
        case 'float32': {
            const bits = view(key).getUint32(0, true);
            const out = new Uint8Array(4);
            view(out).setUint32(0, (bits >>> 31 === 1 ? ~bits : bits ^ 0x80000000) >>> 0, false);
            return out;
        }
        case 'float64': {
            const bits = view(key).getBigUint64(0, true);
            const out = new Uint8Array(8);
            view(out).setBigUint64(0, bits >> 63n === 1n ? ~bits & 0xffffffffffffffffn : bits ^ (1n << 63n), false);
            return out;
        }
        case 'utf8': {
            let zeros = 0;
            for (const b of key) if (b === 0) zeros++;
            const out = new Uint8Array(key.length + zeros + 2);
            let at = 0;
            for (const b of key) {
                out[at++] = b;
                if (b === 0) out[at++] = 0xff;
            }
            out[at++] = 0;
            out[at] = 1;
            return out;
        }
        case 'datetime': {
            const out = new Uint8Array(12);
            const dv = view(out);
            dv.setBigUint64(0, BigInt.asUintN(64, view(key).getBigInt64(0, true)) ^ (1n << 63n), false);
            dv.setUint32(8, view(key).getUint32(8, true), false);
            return out;
        }
        case 'composite':
            return fail('a composite key cannot be a component');
    }
}

export function concatBytes(...parts: Uint8Array[]): Uint8Array {
    const out = new Uint8Array(parts.reduce((n, p) => n + p.length, 0));
    let at = 0;
    for (const p of parts) {
        out.set(p, at);
        at += p.length;
    }
    return out;
}

/**
 * The smallest byte string greater than every string that starts with `prefix`, or undefined if
 * there is none (`prefix` is empty or all `0xFF`).
 */
export function prefixSuccessor(prefix: Uint8Array): Uint8Array | undefined {
    let end = prefix.length - 1;
    while (end >= 0 && prefix[end] === 0xff) end--;
    if (end < 0) return undefined;
    const out = prefix.slice(0, end + 1);
    out[end]++;
    return out;
}

/**
 * Bounds on the keys of a composite index for the features whose first components equal `prefix`
 * and, if `range` is given, whose next component is within it. `undefined` if no key can be within
 * them. A bound that is undefined is open.
 *
 * A key stops at the first column without a value, so the key that is exactly `prefix` belongs to a
 * feature without a value for the next column: it is in a prefix scan, and not in a range.
 */
export function compositeBounds(
    prefix: Uint8Array,
    range?: { lower: KeyBound; upper: KeyBound },
): { lo: KeyBound; hi: KeyBound } | undefined {
    const after = (x: Uint8Array): KeyBound => {
        const next = prefixSuccessor(x);
        return next ? { key: next, inclusive: false } : undefined;
    };
    if (!range) return { lo: { key: prefix, inclusive: true }, hi: after(prefix) };
    const { lower, upper } = range;
    let lo: KeyBound;
    if (!lower) {
        // The smallest key that is longer than the prefix.
        lo = { key: concatBytes(prefix, new Uint8Array([0])), inclusive: true };
    } else if (lower.inclusive) {
        lo = { key: concatBytes(prefix, lower.key), inclusive: true };
    } else {
        // Skip the keys that continue after the excluded value, too.
        const next = prefixSuccessor(concatBytes(prefix, lower.key));
        if (!next) return undefined;
        lo = { key: next, inclusive: true };
    }
    let hi: KeyBound;
    if (!upper) hi = after(prefix);
    else if (upper.inclusive) hi = after(concatBytes(prefix, upper.key));
    else hi = { key: concatBytes(prefix, upper.key), inclusive: false };
    return { lo, hi };
}

/** Simple case folding of one code point (Unicode 17.0.0, status C and S). */
export function foldCodePoint(c: number): number {
    let lo = 0;
    let hi = CASE_FOLD_RUNS.length - 1;
    while (lo <= hi) {
        const mid = (lo + hi) >> 1;
        const [first, last, delta, stride] = CASE_FOLD_RUNS[mid];
        if (c < first) hi = mid - 1;
        else if (c > last) lo = mid + 1;
        else return (c - first) % stride === 0 ? c + delta : c;
    }
    return c;
}

/** SimpleCaseFold: Unicode simple case folding, no other normalization. Returns code points. */
export function caseFoldCodePoints(s: string): number[] {
    const out: number[] = [];
    for (const ch of s) out.push(foldCodePoint(ch.codePointAt(0) as number));
    return out;
}

export function caseFold(s: string): string {
    // Not String.fromCodePoint(...all): spreading a long string exceeds the argument limit.
    let out = '';
    for (const ch of s) out += String.fromCodePoint(foldCodePoint(ch.codePointAt(0) as number));
    return out;
}

/** The distinct trigrams (3 consecutive code points) of a pattern after folding, as UTF-8 keys. */
export function trigramKeys(pattern: string): Uint8Array[] {
    const cps = caseFoldCodePoints(pattern);
    const enc = new TextEncoder();
    const seen = new Map<string, Uint8Array>();
    for (let i = 0; i + 3 <= cps.length; i++) {
        const g = String.fromCodePoint(cps[i], cps[i + 1], cps[i + 2]);
        if (!seen.has(g)) seen.set(g, enc.encode(g));
    }
    return [...seen.values()].sort(cmpBytes);
}

export function codePointCount(s: string): number {
    let n = 0;
    for (const _ of s) n++;
    return n;
}
