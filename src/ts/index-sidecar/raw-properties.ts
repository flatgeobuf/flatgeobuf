import type { ColumnMeta } from '../column-meta.js';
import { ColumnType } from '../flat-geobuf/column-type.js';
import type { Feature } from '../flat-geobuf/feature.js';
import { fail } from './codec.js';

/** Size in bytes of a value of a fixed width column type, or undefined for a length prefixed one. */
function fixedSize(type: ColumnType): number | undefined {
    switch (type) {
        case ColumnType.Byte:
        case ColumnType.UByte:
        case ColumnType.Bool:
            return 1;
        case ColumnType.Short:
        case ColumnType.UShort:
            return 2;
        case ColumnType.Int:
        case ColumnType.UInt:
        case ColumnType.Float:
            return 4;
        case ColumnType.Long:
        case ColumnType.ULong:
        case ColumnType.Double:
            return 8;
        default:
            return undefined;
    }
}

/**
 * The raw bytes of the values of some columns of a feature, by column name, exactly as stored.
 *
 * Unlike `parseProperties` this does not convert: a 64 bit integer is not rounded to a `Number`, so
 * a value can be compared with an index key without losing bits. It walks the properties the way
 * the sidecar writer does, so a feature is read the same way here as when its key was indexed. A
 * column the feature has no value for is not in the result.
 */
export function rawProperties(
    feature: Feature,
    columns: readonly ColumnMeta[] | null | undefined,
    wanted: ReadonlySet<string>,
): Map<string, Uint8Array> {
    const out = new Map<string, Uint8Array>();
    const array = feature.propertiesArray();
    if (!array || !columns) return out;
    const view = new DataView(array.buffer, array.byteOffset, array.byteLength);
    const length = feature.propertiesLength();
    let offset = 0;
    // One trailing byte is tolerated, as in the property reader of the Rust crate and the writer.
    while (offset + 1 < length) {
        const column = columns[view.getUint16(offset, true)];
        offset += 2;
        if (!column) return fail('property column out of range');
        let size = fixedSize(column.type);
        if (size === undefined) {
            if (offset + 4 > length) return fail('truncated property');
            size = view.getUint32(offset, true);
            offset += 4;
        }
        if (offset + size > length) return fail('property runs past the end of the feature');
        if (wanted.has(column.name)) out.set(column.name, array.subarray(offset, offset + size));
        offset += size;
    }
    return out;
}
