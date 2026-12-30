import type {
    FeatureCollection as GeoJsonFeatureCollection,
    Geometry as GeoJsonGeometry,
    GeometryCollection,
    LineString,
    MultiLineString,
    MultiPoint,
    MultiPolygon,
    Point,
    Polygon,
} from 'geojson';
import type { ColumnMeta } from '../column-meta.js';

import { magicbytes } from '../constants.js';
import type { DeserializeOptions } from '../generic/deserialize.js';
import { buildFeature, type IFeature, type IProperties } from '../generic/feature.js';
import {
    buildHeader,
    deserialize as genericDeserialize,
    deserializeFiltered as genericDeserializeFiltered,
    deserializeStream as genericDeserializeStream,
    mapColumn,
} from '../generic/featurecollection.js';
import type { IParsedGeometry } from '../generic/geometry.js';
import { inferGeometryType } from '../generic/header.js';
import type { HeaderMeta } from '../header-meta.js';
import { fromFeature } from './feature.js';
import { parseGC, parseGeometry } from './geometry.js';

export function serialize(
    featurecollection: GeoJsonFeatureCollection<GeoJsonGeometry | null>,
    crsCode = 0,
): Uint8Array {
    const headerMeta = introspectHeaderMeta(featurecollection);
    const header = buildHeader(headerMeta, crsCode);
    const features: Uint8Array[] = featurecollection.features.map((f) =>
        buildFeature(f.geometry && parseFeatureGeometry(f.geometry), f.properties as IProperties, headerMeta),
    );
    const featuresLength = features.map((f) => f.length).reduce((a, b) => a + b);
    const uint8 = new Uint8Array(magicbytes.length + header.length + featuresLength);
    uint8.set(header, magicbytes.length);
    let offset = magicbytes.length + header.length;
    for (const feature of features) {
        uint8.set(feature, offset);
        offset += feature.length;
    }
    uint8.set(magicbytes);
    return uint8;
}

function parseFeatureGeometry(geometry: GeoJsonGeometry): IParsedGeometry {
    return geometry.type === 'GeometryCollection'
        ? parseGC(geometry as GeometryCollection)
        : parseGeometry(geometry as Point | MultiPoint | LineString | MultiLineString | Polygon | MultiPolygon);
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

function introspectHeaderMeta(featurecollection: GeoJsonFeatureCollection<GeoJsonGeometry | null>): HeaderMeta {
    const feature = featurecollection.features[0];
    const properties = feature.properties;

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
