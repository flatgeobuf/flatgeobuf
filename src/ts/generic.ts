import type { DeserializeContext } from './generic/deserialize.js';
import type { IFeature } from './generic/feature.js';
import {
    deserialize as deserializeArray,
    deserializeFiltered,
    deserializeSeekableZstdSource,
    deserializeStream,
    readMetadata as readMetadataUrl,
} from './generic/featurecollection.js';
import type { HeaderMeta } from './header-meta.js';
import { deserializeWhere } from './index-sidecar/deserialize.js';

export { ColumnType } from './flat-geobuf/column-type.js';
export { GeometryType } from './flat-geobuf/geometry-type.js';

/** Callback function for receiving header metadata */
export type HeaderMetaFn = (headerMeta: HeaderMeta) => void;

/**
 * Deserialize FlatGeobuf into generic features.
 * Streams are not supporting spatial or attribute filtering.
 * @param input Input byte array, stream or URL string
 * @param ctx Deserialize context with fromFeature callback
 */
export function deserialize(
    input: Uint8Array | ReadableStream | string,
    ctx: DeserializeContext,
): AsyncGenerator<IFeature> {
    const features = deserializeInput(input, ctx);
    return ctx.signal ? withAbortSignal(features, ctx.signal) : features;
}

async function* withAbortSignal(features: AsyncGenerator<IFeature>, signal: AbortSignal): AsyncGenerator<IFeature> {
    signal.throwIfAborted();
    try {
        for await (const feature of features) {
            signal.throwIfAborted();
            yield feature;
            signal.throwIfAborted();
        }
    } catch (error) {
        // Some browsers discard the abort reason when reading a partial response body.
        signal.throwIfAborted();
        throw error;
    }
}

function deserializeInput(
    input: Uint8Array | ReadableStream | string,
    ctx: DeserializeContext,
): AsyncGenerator<IFeature> {
    if (ctx.where) {
        if (input instanceof ReadableStream) {
            throw new Error('The "where" option needs a byte array or URL input, not a stream');
        }
        return deserializeWhere(input, ctx);
    }
    if (ctx.limit !== undefined || ctx.truncatedFn !== undefined) {
        throw new Error('The "limit" and "truncatedFn" options only apply together with "where"');
    }
    if (ctx.seekableZstd) {
        if (input instanceof ReadableStream) {
            throw new Error('Seekable Zstandard input must be a byte array or URL');
        }
        return deserializeSeekableZstdSource(input, ctx);
    }
    if (input instanceof Uint8Array) return deserializeArray(input, ctx);
    if (input instanceof ReadableStream) return deserializeStream(input, ctx);
    return deserializeFiltered(input, ctx);
}

/**
 * read only Metadata from a remote FlatGeobuf file
 * @param url Input string
 * @param nocache Disable caching
 * @param headers Additional HTTP headers
 */
export function readMetadata(url: string, nocache = false, headers: HeadersInit = {}): Promise<HeaderMeta> {
    //TODO: support reading from typed array or stream
    return readMetadataUrl(url, nocache, headers);
}

export type { DeserializeContext, DeserializeOptions } from './generic/deserialize.js';
export type { IFeature, IProperties } from './generic/feature.js';
export { parseProperties } from './generic/feature.js';
export { type FromFeatureFn, type SerializeOptions, serialize } from './generic/featurecollection.js';
export type { ISimpleGeometry } from './generic/geometry.js';
export type { KeyValue } from './index-sidecar/codec.js';
export { SidecarError } from './index-sidecar/codec.js';
export type {
    RangeBounds,
    SidecarIndexInfo,
    SidecarIndexType,
    SidecarSource,
    SidecarStats,
} from './index-sidecar/reader.js';
export { SidecarReader } from './index-sidecar/reader.js';
export type { Condition, Where } from './index-sidecar/where.js';
