import { DEFAULT_NODE_SIZE, generateLevelBounds, NODE_ITEM_BYTE_LEN, type Rect } from '../packedrtree.js';
import type { IParsedGeometry } from './geometry.js';

function emptyBounds(): Rect {
    return {
        minX: Number.POSITIVE_INFINITY,
        minY: Number.POSITIVE_INFINITY,
        maxX: Number.NEGATIVE_INFINITY,
        maxY: Number.NEGATIVE_INFINITY,
    };
}

function extend(bounds: Rect, other: Rect) {
    bounds.minX = Math.min(bounds.minX, other.minX);
    bounds.minY = Math.min(bounds.minY, other.minY);
    bounds.maxX = Math.max(bounds.maxX, other.maxX);
    bounds.maxY = Math.max(bounds.maxY, other.maxY);
}

function extendGeometry(bounds: Rect, geometry: IParsedGeometry) {
    if (geometry.parts) {
        for (const part of geometry.parts) extendGeometry(bounds, part);
    } else if (geometry.xy) {
        for (let i = 0; i < geometry.xy.length; i += 2) {
            const x = geometry.xy[i];
            const y = geometry.xy[i + 1];
            bounds.minX = Math.min(bounds.minX, x);
            bounds.minY = Math.min(bounds.minY, y);
            bounds.maxX = Math.max(bounds.maxX, x);
            bounds.maxY = Math.max(bounds.maxY, y);
        }
    }
}

export function geometryBounds(geometry: IParsedGeometry): Rect {
    const bounds = emptyBounds();
    extendGeometry(bounds, geometry);
    if (![bounds.minX, bounds.minY, bounds.maxX, bounds.maxY].every(Number.isFinite)) {
        throw new Error('A spatial index requires a finite XY extent for every feature');
    }
    return bounds;
}

// Follow the Hilbert curve through successive quadrants of the 16-bit grid.
function hilbert(x: number, y: number): number {
    let value = 0;
    for (let size = 32768; size > 0; size >>= 1) {
        const rx = (x & size) === 0 ? 0 : 1;
        const ry = (y & size) === 0 ? 0 : 1;
        value += size * size * ((3 * rx) ^ ry);
        if (ry === 0) {
            if (rx === 1) {
                x = 65535 - x;
                y = 65535 - y;
            }
            [x, y] = [y, x];
        }
    }
    return value;
}

function gridCoordinate(min: number, max: number, start: number, end: number): number {
    if (start === end) return 0;
    // Halving first also works for data spanning the full finite double range.
    const span = end - start;
    const midpoint = min / 2 + max / 2;
    const fraction = Number.isFinite(span)
        ? (midpoint - start) / span
        : (midpoint / 2 - start / 2) / (end / 2 - start / 2);
    return Math.max(0, Math.min(65535, Math.floor(65535 * fraction)));
}

function writeNode(view: DataView, index: number, bounds: Rect, offset: number) {
    const start = index * NODE_ITEM_BYTE_LEN;
    view.setFloat64(start, bounds.minX, true);
    view.setFloat64(start + 8, bounds.minY, true);
    view.setFloat64(start + 16, bounds.maxX, true);
    view.setFloat64(start + 24, bounds.maxY, true);
    view.setBigUint64(start + 32, BigInt(offset), true);
}

export function buildSpatialIndex(buffers: Uint8Array[], bounds: Rect[]) {
    const extent = emptyBounds();
    for (const box of bounds) extend(extent, box);
    const items = bounds.map((box, i) => ({
        box,
        buffer: buffers[i],
        key: hilbert(
            gridCoordinate(box.minX, box.maxX, extent.minX, extent.maxX),
            gridCoordinate(box.minY, box.maxY, extent.minY, extent.maxY),
        ),
    }));
    items.sort((a, b) => b.key - a.key);

    const levels = generateLevelBounds(items.length, DEFAULT_NODE_SIZE);
    const bytes = new Uint8Array(levels[0][1] * NODE_ITEM_BYTE_LEN);
    const view = new DataView(bytes.buffer);
    let offset = 0;
    let children = items.map(({ box, buffer }, i) => {
        writeNode(view, levels[0][0] + i, box, offset);
        offset += buffer.length;
        return box;
    });
    for (let level = 1; level < levels.length; level++) {
        const parents: Rect[] = [];
        for (let i = 0; i < children.length; i += DEFAULT_NODE_SIZE) {
            const box = emptyBounds();
            for (let j = i; j < Math.min(i + DEFAULT_NODE_SIZE, children.length); j++) extend(box, children[j]);
            writeNode(view, levels[level][0] + parents.length, box, levels[level - 1][0] + i);
            parents.push(box);
        }
        children = parents;
    }
    return { bytes, extent, buffers: items.map((item) => item.buffer) };
}
