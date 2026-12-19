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
import { calcTreeSize, DEFAULT_NODE_SIZE, type Rect } from '../packedrtree.js';
import type { DeserializeContext } from './deserialize.js';
import { buildFeature, type IFeature, type IProperties } from './feature.js';
import { type IParsedGeometry, parseGeometry } from './geometry.js';
import { inferGeometryType } from './header.js';
import { buildSpatialIndex, geometryBounds } from './spatial-index.js';

export type FromFeatureFn = (id: number, feature: Feature, header: HeaderMeta) => IFeature;
type ReadFn = (size: number, purpose: string) => Promise<ArrayBuffer | Uint8Array>;

const browserWasmUrl = (() => {
    if (typeof document === 'undefined') return undefined;
    const scriptSrc = document.currentScript?.getAttribute('src');
    return scriptSrc ? new URL('zstd.wasm', new URL(scriptSrc, document.baseURI)).href : undefined;
})();

export interface SerializeOptions {
    /** Write a packed spatial index and store features in Hilbert order. Defaults to false. */
    spatialIndex?: boolean;
    /** EPSG code to write in the header. */
    crsCode?: number;
}

/** Serialize generic features to FlatGeobuf. */
export function serialize(features: IFeature[], options?: SerializeOptions): Uint8Array {
    const header = introspectHeaderMeta(features);
    return serializeFeatures(features, header, options, (f) => {
        if (!f.getGeometry) throw new Error('Missing getGeometry implementation');
        if (!f.getProperties) throw new Error('Missing getProperties implementation');
        const geometry = f.getGeometry();
        if (!geometry) throw new Error('Cannot serialize a feature without geometry');
        return [parseGeometry(geometry, header.geometryType), f.getProperties()];
    });
}

export function serializeFeatures<T>(
    features: T[],
    headerMeta: HeaderMeta,
    options: SerializeOptions | undefined,
    parse: (feature: T) => [IParsedGeometry, IProperties],
): Uint8Array {
    const bounds: Rect[] | undefined = options?.spatialIndex && features.length > 0 ? [] : undefined;
    let buffers = features.map((feature) => {
        const [geometry, properties] = parse(feature);
        if (bounds) bounds.push(geometryBounds(geometry));
        return buildFeature(geometry, properties, headerMeta);
    });
    let index: Uint8Array | undefined;
    if (bounds) {
        const tree = buildSpatialIndex(buffers, bounds);
        const { minX, minY, maxX, maxY } = tree.extent;
        headerMeta.envelope = new Float64Array([minX, minY, maxX, maxY]);
        headerMeta.indexNodeSize = DEFAULT_NODE_SIZE;
        index = tree.bytes;
        buffers = tree.buffers;
    }
    const header = buildHeader(headerMeta, options?.crsCode);
    let offset = magicbytes.length + header.length + (index?.length ?? 0);
    const bytes = new Uint8Array(offset + buffers.reduce((size, buffer) => size + buffer.length, 0));
    bytes.set(magicbytes);
    bytes.set(header, magicbytes.length);
    if (index) bytes.set(index, magicbytes.length + header.length);
    for (const feature of buffers) {
        bytes.set(feature, offset);
        offset += feature.length;
    }
    return bytes;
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
        bb.setPosition(offset);
        const feature = Feature.getSizePrefixedRootAsFeature(bb);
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
    const envelopeOffset = header.envelope ? Header.createEnvelopeVector(builder, header.envelope) : 0;
    Header.startHeader(builder);
    if (envelopeOffset) Header.addEnvelope(builder, envelopeOffset);
    if (crsOffset) Header.addCrs(builder, crsOffset);
    Header.addFeaturesCount(builder, BigInt(header.featuresCount));
    Header.addGeometryType(builder, header.geometryType);
    Header.addIndexNodeSize(builder, header.indexNodeSize);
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
    if (value === null) return ColumnType.String;
    if (value instanceof Uint8Array) return ColumnType.Binary;
    if (typeof value === 'object') return ColumnType.Json;
    throw new Error(`Unknown type (value '${value}')`);
}

export function mapColumn(properties: IProperties, k: string): ColumnMeta {
    return {
        name: k,
        type: valueToType(properties[k]),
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
    const sampleFeature = features[0];
    const properties = sampleFeature?.getProperties ? sampleFeature.getProperties() : {};

    let columns: ColumnMeta[] | null = null;
    if (properties)
        columns = Object.keys(properties)
            .filter((key) => key !== 'geometry')
            .map((k) => mapColumn(properties, k));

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
