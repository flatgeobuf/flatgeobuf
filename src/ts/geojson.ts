import type { FeatureCollection as GeoJsonFeatureCollection } from 'geojson';
import type { DeserializeOptions } from './generic/deserialize.js';
import type { SerializeOptions } from './generic/featurecollection.js';
import { deserialize as genericDeserialize } from './generic.js';
import { fromFeature, type IGeoJsonFeature } from './geojson/feature.js';

import { serialize as fcSerialize } from './geojson/featurecollection.js';

/**
 * Serialize GeoJSON to FlatGeobuf
 * @param geojson GeoJSON object to serialize
 * @param options Serialization options or a numeric CRS code
 */
export function serialize(geojson: GeoJsonFeatureCollection, options?: number | SerializeOptions): Uint8Array {
    return fcSerialize(geojson, options);
}

/**
 * Deserialize FlatGeobuf into GeoJSON features
 * @param input Input byte array, stream or URL string
 * @param options Optional deserializer options (rect, headerMetaFn, headers, nocache, signal)
 */
export function deserialize(
    input: Uint8Array | ReadableStream | string,
    options?: DeserializeOptions,
): AsyncGenerator<IGeoJsonFeature> {
    return genericDeserialize(input, { ...options, fromFeature }) as AsyncGenerator<IGeoJsonFeature>;
}

export type { SerializeOptions } from './generic/featurecollection.js';
