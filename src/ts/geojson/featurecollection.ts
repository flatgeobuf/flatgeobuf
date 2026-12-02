import type { FeatureCollection as GeoJsonFeatureCollection } from 'geojson';
import type { ColumnMeta } from '../column-meta.js';

import type { DeserializeOptions } from '../generic/deserialize.js';
import type { IFeature, IProperties } from '../generic/feature.js';
import {
    deserialize as genericDeserialize,
    deserializeFiltered as genericDeserializeFiltered,
    deserializeStream as genericDeserializeStream,
    mapColumn,
    type SerializeOptions,
    serializeFeatures,
} from '../generic/featurecollection.js';
import { inferGeometryType } from '../generic/header.js';
import type { HeaderMeta } from '../header-meta.js';
import { fromFeature } from './feature.js';
import { parseGC, parseGeometry } from './geometry.js';

export function serialize(
    featurecollection: GeoJsonFeatureCollection,
    options?: number | SerializeOptions,
): Uint8Array {
    const header = introspectHeaderMeta(featurecollection);
    const settings = typeof options === 'number' ? { crsCode: options } : options;
    return serializeFeatures(featurecollection.features, header, settings, (f) => {
        if (!f.geometry) throw new Error('Cannot serialize a feature without geometry');
        const geometry = f.geometry.type === 'GeometryCollection' ? parseGC(f.geometry) : parseGeometry(f.geometry);
        return [geometry, f.properties as IProperties];
    });
}

export async function* deserialize(input: Uint8Array, options?: DeserializeOptions): AsyncGenerator<IFeature> {
    yield* genericDeserialize(input, { ...options, fromFeature });
}

export function deserializeStream(input: ReadableStream, options?: DeserializeOptions): AsyncGenerator<IFeature> {
    return genericDeserializeStream(input, { ...options, fromFeature });
}

export function deserializeFiltered(input: string, options?: DeserializeOptions): AsyncGenerator<IFeature> {
    return genericDeserializeFiltered(input, { ...options, fromFeature });
}

function introspectHeaderMeta(featurecollection: GeoJsonFeatureCollection): HeaderMeta {
    const feature = featurecollection.features[0];
    const properties = feature?.properties;

    let columns: ColumnMeta[] | null = null;
    if (properties) columns = Object.keys(properties).map((k) => mapColumn(properties, k));

    const geometryType = inferGeometryType(featurecollection.features);
    const headerMeta: HeaderMeta = {
        geometryType,
        columns,
        envelope: null,
        featuresCount: featurecollection.features.length,
        indexNodeSize: 0,
        crs: null,
        title: null,
        description: null,
        metadata: null,
    };

    return headerMeta;
}
