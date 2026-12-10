import { cmpKeys, fail, type KeyKind, readVarint, validKeyLength } from './codec.js';

/** A leaf entry: a key and where its feature offsets are. */
export interface LeafEntry {
    key: Uint8Array;
    count: number;
    /** The feature offset itself if `count` is 1. */
    inline?: number;
    /** Posting list position in the blob, if `count` is above 1. */
    listOffset?: number;
    listLength?: number;
}

export interface ChildEntry {
    key: Uint8Array;
    offset: number;
    length: number;
}

function pageHeader(buf: Uint8Array): number {
    if (buf.length < 4) fail('truncated page');
    const n = new DataView(buf.buffer, buf.byteOffset, 4).getUint32(0, true);
    if (n === 0 || n > buf.length) fail('invalid page entry count');
    return n;
}

function readKey(buf: Uint8Array, pos: { p: number }, kind: KeyKind): Uint8Array {
    const len = readVarint(buf, pos);
    if (pos.p + len > buf.length) fail('key runs past the page');
    const key = buf.subarray(pos.p, pos.p + len);
    if (!validKeyLength(kind, key.length)) fail('key has an invalid length for the column type');
    pos.p += len;
    return key;
}

export function parseInternal(buf: Uint8Array, kind: KeyKind, blobLength: number): ChildEntry[] {
    const n = pageHeader(buf);
    const pos = { p: 4 };
    const out: ChildEntry[] = [];
    for (let i = 0; i < n; i++) {
        const key = readKey(buf, pos, kind);
        const offset = readVarint(buf, pos);
        const length = readVarint(buf, pos);
        if (length === 0 || offset + length > blobLength) fail('child page outside the index blob');
        out.push({ key, offset, length });
    }
    if (pos.p !== buf.length) fail('trailing bytes in page');
    return out;
}

export function parseLeaf(buf: Uint8Array, kind: KeyKind, blobLength: number): LeafEntry[] {
    const n = pageHeader(buf);
    const pos = { p: 4 };
    const out: LeafEntry[] = [];
    for (let i = 0; i < n; i++) {
        const key = readKey(buf, pos, kind);
        const count = readVarint(buf, pos);
        if (count === 0) fail('entry without features');
        if (count === 1) {
            out.push({ key, count, inline: readVarint(buf, pos) });
            continue;
        }
        const listOffset = readVarint(buf, pos);
        const listLength = readVarint(buf, pos);
        if (listOffset + listLength > blobLength) fail('posting list outside the index blob');
        out.push({ key, count, listOffset, listLength });
    }
    if (pos.p !== buf.length) fail('trailing bytes in page');
    return out;
}

/** Feature offsets of a posting list: a varint, then varint differences above zero. */
export function decodeList(buf: Uint8Array, count: number): number[] {
    if (count > buf.length) fail('posting list count exceeds its length');
    const out: number[] = new Array(count);
    const pos = { p: 0 };
    let prev = 0;
    for (let i = 0; i < count; i++) {
        const v = readVarint(buf, pos);
        if (i > 0 && v === 0) fail('posting list is not strictly ascending');
        prev = i === 0 ? v : prev + v;
        if (prev > Number.MAX_SAFE_INTEGER) fail('posting list overflow');
        out[i] = prev;
    }
    if (pos.p !== buf.length) fail('posting list has trailing bytes');
    return out;
}

/** The most bytes a varint of an offset below 2^53 can take. */
export const MAX_OFFSET_VARINT = 8;

/**
 * The first `n` feature offsets of a posting list of `count` offsets, from a buffer that holds at
 * least the bytes of those `n`: see {@link MAX_OFFSET_VARINT}. The rest of the list is not
 * checked. If `n` covers the whole list this is {@link decodeList} and checks all of it.
 */
export function decodeListPrefix(buf: Uint8Array, count: number, n: number): number[] {
    if (n >= count) return decodeList(buf, count);
    const out: number[] = new Array(n);
    const pos = { p: 0 };
    let prev = 0;
    for (let i = 0; i < n; i++) {
        const v = readVarint(buf, pos);
        if (i > 0 && v === 0) fail('posting list is not strictly ascending');
        prev = i === 0 ? v : prev + v;
        if (prev > Number.MAX_SAFE_INTEGER) fail('posting list overflow');
        out[i] = prev;
    }
    return out;
}

/** Index of the last entry whose key is at most `key`, or -1 if every key is above it. */
export function lastLe(entries: { key: Uint8Array }[], kind: KeyKind, key: Uint8Array): number {
    let lo = 0;
    let hi = entries.length;
    while (lo < hi) {
        const mid = (lo + hi) >> 1;
        if (cmpKeys(kind, entries[mid].key, key) <= 0) lo = mid + 1;
        else hi = mid;
    }
    return lo - 1;
}

/** Intersection of two ascending lists. */
export function intersect(a: readonly number[], b: readonly number[]): number[] {
    const out: number[] = [];
    let i = 0;
    let j = 0;
    while (i < a.length && j < b.length) {
        if (a[i] < b[j]) i++;
        else if (a[i] > b[j]) j++;
        else {
            out.push(a[i]);
            i++;
            j++;
        }
    }
    return out;
}
