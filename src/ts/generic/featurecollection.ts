import * as flatbuffers from 'flatbuffers';
import slice from 'slice-source';
import { ArrayReader } from '../array-reader.js';
import type { ColumnMeta } from '../column-meta.js';
import { HEADER_MAX_BUFFER_SIZE, magicbytes, SIZE_PREFIX_LEN } from '../constants.js';
import { Column } from '../flat-geobuf/column.js';
import { ColumnType } from '../flat-geobuf/column-type.js';
import { Crs } from '../flat-geobuf/crs.js';
import { Feature } from '../flat-geobuf/feature.js';
import { Header } from '../flat-geobuf/header.js';
import type { HeaderMeta } from '../header-meta.js';
import { fromByteBuffer } from '../header-meta.js';
import { HttpRangeClient, HttpReader } from '../http-reader.js';
import { calcTreeSize } from '../packedrtree.js';
import type { DeserializeContext } from './deserialize.js';
import { buildFeature, type IFeature, type IProperties } from './feature.js';
import { parseGeometry } from './geometry.js';
import { inferGeometryType } from './header.js';

export type FromFeatureFn = (id: number, feature: Feature, header: HeaderMeta) => IFeature;
type ReadFn = (size: number, purpose: string) => Promise<ArrayBuffer | Uint8Array>;

const browserWasmUrl = (() => {
    if (typeof document === 'undefined') return undefined;
    const scriptSrc = document.currentScript?.getAttribute('src');
    return scriptSrc ? new URL('zstd.wasm', new URL(scriptSrc, document.baseURI)).href : undefined;
})();

/**
 * Serialize generic features to FlatGeobuf
 * @param features
 */
export function serialize(features: IFeature[]): Uint8Array {
    const headerMeta = introspectHeaderMeta(features);
    const header = buildHeader(headerMeta);
    const featureBuffers: Uint8Array[] = features.map((f) => {
        if (!f.getGeometry) throw new Error('Missing getGeometry implementation');
        if (!f.getProperties) throw new Error('Missing getProperties implementation');
        return buildFeature(parseGeometry(f.getGeometry(), headerMeta.geometryType), f.getProperties(), headerMeta);
    });
    const featuresLength = featureBuffers.map((f) => f.length).reduce((a, b) => a + b);
    const uint8 = new Uint8Array(magicbytes.length + header.length + featuresLength);
    uint8.set(header, magicbytes.length);
    let offset = magicbytes.length + header.length;
    for (const feature of featureBuffers) {
        uint8.set(feature, offset);
        offset += feature.length;
    }
    uint8.set(magicbytes);
    return uint8;
}

export async function* deserialize(input: Uint8Array, ctx: DeserializeContext): AsyncGenerator<IFeature> {
    const { fromFeature, rect, headerMetaFn } = ctx;
    const bytes = input;
    if (!bytes.subarray(0, 3).every((v, i) => magicbytes[i] === v)) throw new Error('Not a FlatGeobuf file');

    if (rect) {
        const reader = ArrayReader.open(bytes);
        for await (const feature of reader.selectBbox(rect))
            yield fromFeature(feature.id, feature.feature, reader.header);
        return;
    }

    const bb = new flatbuffers.ByteBuffer(bytes);
    const headerLength = bb.readUint32(magicbytes.length);
    bb.setPosition(magicbytes.length);

    const headerMeta = fromByteBuffer(bb);
    if (headerMetaFn) headerMetaFn(headerMeta);

    let offset = magicbytes.length + SIZE_PREFIX_LEN + headerLength;

    const { indexNodeSize, featuresCount } = headerMeta;
    if (indexNodeSize > 0) offset += calcTreeSize(featuresCount, indexNodeSize);

    let id = 0;
    while (offset < bb.capacity()) {
        const featureLength = bb.readUint32(offset);
        let featureBuffer = bb;
        if ((bytes.byteOffset + offset) % 8 === 0) {
            bb.setPosition(offset);
        } else {
            // Not every writer pads the header to 8 bytes. Coordinates can only be read from an aligned copy then.
            const featureBytes = bytes.subarray(offset, offset + SIZE_PREFIX_LEN + featureLength);
            featureBuffer = new flatbuffers.ByteBuffer(new Uint8Array(featureBytes));
        }
        const feature = Feature.getSizePrefixedRootAsFeature(featureBuffer);
        yield fromFeature(id++, feature, headerMeta);
        offset += SIZE_PREFIX_LEN + featureLength;
    }
}

export async function* deserializeStream(input: ReadableStream, ctx: DeserializeContext): AsyncGenerator<IFeature> {
    const signal = ctx.signal;
    signal?.throwIfAborted();
    const streamReader = input.getReader();
    const reader = slice(streamReader);
    const cancel = () => {
        // A stream may reject cancellation. The consumer receives the signal's reason.
        void streamReader.cancel(signal?.reason).catch(() => {});
    };
    signal?.addEventListener('abort', cancel, { once: true });
    try {
        yield* readStreamFeatures(async (size) => {
            const bytes = await reader.slice(size);
            signal?.throwIfAborted();
            return bytes;
        }, ctx);
    } finally {
        signal?.removeEventListener('abort', cancel);
        streamReader.releaseLock();
    }
}

async function* readStreamFeatures(read: ReadFn, ctx: DeserializeContext): AsyncGenerator<IFeature> {
    const { fromFeature, headerMetaFn } = ctx;

    let bytes = new Uint8Array(await read(8, 'magic bytes'));
    if (!bytes.subarray(0, 3).every((v, i) => magicbytes[i] === v)) throw new Error('Not a FlatGeobuf file');
    const headerLengthBytes = new Uint8Array(await read(4, 'header length'));
    let bb = new flatbuffers.ByteBuffer(headerLengthBytes);
    const headerLength = bb.readUint32(0);
    const headerDataBytes = new Uint8Array(await read(headerLength, 'header data'));
    bytes = new Uint8Array(headerLengthBytes.length + headerDataBytes.length);
    bytes.set(headerLengthBytes);
    bytes.set(headerDataBytes, headerLengthBytes.length);
    bb = new flatbuffers.ByteBuffer(bytes);

    const headerMeta = fromByteBuffer(bb);
    if (headerMetaFn) headerMetaFn(headerMeta);

    const { indexNodeSize, featuresCount } = headerMeta;
    if (indexNodeSize > 0) {
        const treeSize = calcTreeSize(featuresCount, indexNodeSize);
        await read(treeSize, 'entire index, w/o rect');
    }
    let feature: IFeature | undefined;
    let id = 0;
    while ((feature = await readFeature(read, headerMeta, fromFeature, id++))) yield feature;
}

export async function* deserializeFiltered(input: string, ctx: DeserializeContext): AsyncGenerator<IFeature> {
    const { rect, fromFeature, headerMetaFn, nocache = false, headers = {} } = ctx;
    const url = input;
    if (!rect) throw new Error('The "rect" option is required');
    const reader = await HttpReader.open(url, nocache, headers, ctx.signal);
    console.debug('opened reader');
    if (headerMetaFn) headerMetaFn(reader.header);
    for await (const feature of reader.selectBbox(rect)) yield fromFeature(feature.id, feature.feature, reader.header);
}

export async function* deserializeSeekableZstdSource(
    input: Uint8Array | string,
    ctx: DeserializeContext,
): AsyncGenerator<IFeature> {
    const { rect, fromFeature, headerMetaFn, nocache = false, headers = {} } = ctx;
    const { SeekableZstdReader } = await import('../seekable-zstd.js');
    const source = await SeekableZstdReader.open(input, nocache, headers, browserWasmUrl, ctx.signal);
    if (rect) {
        const reader = await HttpReader.openSource(source, nocache, headers);
        if (headerMetaFn) headerMetaFn(reader.header);
        for await (const feature of reader.selectBbox(rect)) {
            yield fromFeature(feature.id, feature.feature, reader.header);
        }
        return;
    }
    yield* deserializeStream(source.stream(), ctx);
}

async function readFeature(
    read: ReadFn,
    headerMeta: HeaderMeta,
    fromFeature: FromFeatureFn,
    id: number,
): Promise<IFeature | undefined> {
    let bytes = new Uint8Array(await read(4, 'feature length'));
    if (bytes.byteLength === 0) return;
    let bb = new flatbuffers.ByteBuffer(bytes);
    const featureLength = bb.readUint32(0);
    bytes = new Uint8Array(await read(featureLength, 'feature data'));
    const bytesAligned = new Uint8Array(featureLength + 4);
    bytesAligned.set(bytes, 4);
    bb = new flatbuffers.ByteBuffer(bytesAligned);
    const feature = Feature.getSizePrefixedRootAsFeature(bb);
    return fromFeature(id, feature, headerMeta);
}

function buildColumn(builder: flatbuffers.Builder, column: ColumnMeta): number {
    const nameOffset = builder.createString(column.name);
    Column.startColumn(builder);
    Column.addName(builder, nameOffset);
    Column.addType(builder, column.type);
    return Column.endColumn(builder);
}

export function buildHeader(header: HeaderMeta, crsCode = 0): Uint8Array {
    const builder = new flatbuffers.Builder();

    let columnOffsets = 0;
    if (header.columns)
        columnOffsets = Header.createColumnsVector(
            builder,
            header.columns.map((c) => buildColumn(builder, c)),
        );

    const nameOffset = builder.createString('L1');

    let crsOffset: flatbuffers.Offset | undefined;
    if (crsCode) {
        Crs.startCrs(builder);
        Crs.addCode(builder, crsCode);
        crsOffset = Crs.endCrs(builder);
    }
    Header.startHeader(builder);
    if (crsOffset) Header.addCrs(builder, crsOffset);
    Header.addFeaturesCount(builder, BigInt(header.featuresCount));
    Header.addGeometryType(builder, header.geometryType);
    Header.addIndexNodeSize(builder, 0);
    if (columnOffsets) Header.addColumns(builder, columnOffsets);
    Header.addName(builder, nameOffset);
    const offset = Header.endHeader(builder);
    builder.finishSizePrefixed(offset);

    return builder.asUint8Array() as Uint8Array;
}

export async function readMetadata(url: string, nocache = false, headers: HeadersInit = {}): Promise<HeaderMeta> {
    // Most headers fit in the first request. The header's length follows the magic
    // bytes, so a larger one needs exactly one more request.
    const assumedHeaderLength = 2024;

    const httpClient = new HttpRangeClient(url, nocache, headers);
    const prefixLength = magicbytes.length + SIZE_PREFIX_LEN;
    let bytes = new Uint8Array(await httpClient.getRange(0, assumedHeaderLength, 'read metadata', prefixLength));
    if (!bytes.subarray(0, 3).every((v, i) => magicbytes[i] === v)) throw new Error('Not a FlatGeobuf file');

    const headerLength = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength).getUint32(
        magicbytes.length,
        true,
    );
    if (headerLength > HEADER_MAX_BUFFER_SIZE || headerLength < 8) throw new Error('Invalid header size');

    const headerEnd = prefixLength + headerLength;
    if (bytes.byteLength < headerEnd) {
        bytes = new Uint8Array(await httpClient.getRange(0, headerEnd, 'read metadata'));
    }

    const bb = new flatbuffers.ByteBuffer(bytes);
    bb.setPosition(magicbytes.length);
    return fromByteBuffer(bb);
}

function valueToType(value: IProperties[string]): ColumnType {
    if (typeof value === 'boolean') return ColumnType.Bool;
    if (typeof value === 'number') return ColumnType.Double;
    if (typeof value === 'string') return ColumnType.String;
    if (value instanceof Uint8Array) return ColumnType.Binary;
    if (typeof value === 'object') return ColumnType.Json;
    throw new Error(`Unknown type (value '${value}')`);
}

/**
 * Maps the properties of all features to columns. Any feature can lack a property or have null as its value,
 * so a single feature is not enough to know the columns and their types.
 */
export function mapColumns(featureProperties: (IProperties | null | undefined)[]): ColumnMeta[] | null {
    let types: Map<string, ColumnType | undefined> | undefined;
    for (const properties of featureProperties) {
        if (!properties) continue;
        types ??= new Map();
        for (const k of Object.keys(properties)) {
            const value = properties[k];
            const type = types.get(k);
            if (value === null || value === undefined) {
                if (type === undefined) types.set(k, undefined);
                continue;
            }
            const valueType = valueToType(value);
            if (type === undefined) types.set(k, valueType);
            else if (type !== valueType) types.set(k, mixedType(k, type, valueType));
        }
    }
    if (!types) return null;
    return Array.from(types, ([k, type]) => mapColumn(k, type ?? ColumnType.String));
}

// Values of different types are kept as they are in a JSON column, which is not possible for binary values
function mixedType(k: string, a: ColumnType, b: ColumnType): ColumnType {
    if (a === ColumnType.Binary || b === ColumnType.Binary)
        throw new Error(`Property '${k}' has both binary and other values`);
    return ColumnType.Json;
}

function mapColumn(name: string, type: ColumnType): ColumnMeta {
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

function introspectHeaderMeta(features: IFeature[]): HeaderMeta {
    const columns = mapColumns(
        features.map((f) => {
            const { geometry: _, ...properties } = f.getProperties?.() ?? {};
            return properties;
        }),
    );

    const geometryType = inferGeometryType(features);
    const headerMeta: HeaderMeta = {
        geometryType,
        columns,
        envelope: null,
        featuresCount: features.length,
        indexNodeSize: 0,
        crs: null,
        title: null,
        description: null,
        metadata: null,
    };
    return headerMeta;
}
