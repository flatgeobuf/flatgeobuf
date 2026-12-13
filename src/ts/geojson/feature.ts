import type { Feature as GeoJsonFeature, Geometry as GeoJsonGeometry } from 'geojson';
import type { Feature } from '../flat-geobuf/feature.js';
import { type IFeature, parseProperties } from '../generic/feature.js';
import type { HeaderMeta } from '../header-meta.js';
import { fromGeometry } from './geometry.js';

export interface IGeoJsonFeature extends IFeature, GeoJsonFeature<GeoJsonGeometry | null> {}

export function fromFeature(id: number, feature: Feature, header: HeaderMeta): IGeoJsonFeature {
    const columns = header.columns;
    // geometry is not required by the schema; GeoJSON uses null for a feature without one
    const geometry = feature.geometry();
    const geoJsonfeature: GeoJsonFeature<GeoJsonGeometry | null> = {
        type: 'Feature',
        id,
        geometry: geometry ? fromGeometry(geometry, header.geometryType) : null,
        properties: parseProperties(feature, columns),
    };
    return geoJsonfeature;
}
