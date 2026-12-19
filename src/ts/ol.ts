import type { Extent } from 'ol/extent.js';
import type Feature from 'ol/Feature.js';
import type { FeatureLike } from 'ol/Feature.js';
import type { FeatureLoader } from 'ol/featureloader.js';
import { all } from 'ol/loadingstrategy.js';
import { transformExtent } from 'ol/proj.js';
import type VectorSource from 'ol/source/Vector.js';
import type { LoadingStrategy } from 'ol/source/Vector.js';
import type VectorTileSource from 'ol/source/VectorTile.js';
import type { LoadFunction } from 'ol/Tile.js';
import type { TileCoord } from 'ol/tilecoord.js';
import type VectorTile from 'ol/VectorTile.js';
import type { DeserializeContext, DeserializeOptions } from './generic/deserialize';
import type { IFeature } from './generic/feature.js';
import { serialize as genericSerialize, type SerializeOptions } from './generic/featurecollection.js';
import { deserialize as genericDeserialize } from './generic.js';
import { getFromFeatureFn } from './ol/feature.js';
import type { Rect } from './packedrtree.js';

/**
 * Serialize OpenLayers Features to FlatGeobuf
 * @param features Features to serialize
 */
export function serialize(features: Feature[], options?: SerializeOptions): Uint8Array {
    return genericSerialize(features as IFeature[], options);
}

export interface OlDeserializeOptions extends DeserializeOptions {
    /** Data projection (source). */
    dataProjection?: string;
    /** Features projection (destination). */
    featureProjection?: string;
    /**
     * Feature class to be used when creating features.
     * If performance is the primary concern and features are not going to be
     * modified, consider using RenderFeature (Circle and GeometryCollection are
     * not supported. As coordinates are flattened, multi geometries and polygons
     * with holes are not well rendered).
     */
    renderFeature?: boolean;
}

/**
 * Deserialize FlatGeobuf into OpenLayers Features
 * @param input Input byte array, stream or URL string
 * @param options Optional deserializer options (rect, dataProjection, featureProjection, etc.)
 */
export function deserialize(
    input: Uint8Array | ReadableStream | string,
    options?: OlDeserializeOptions,
): AsyncGenerator<FeatureLike> {
    const opts = options ?? {};
    const ctx: DeserializeContext = { ...opts, fromFeature: getFromFeatureFn(opts) };
    if (typeof input === 'string' && !options?.rect && !options?.seekableZstd && !options?.where) {
        throw new Error('Invalid input type or missing rect for URL input');
    }
    return genericDeserialize(input, ctx) as AsyncGenerator<FeatureLike>;
}

function extentToRect(extent: Extent, source?: string, destination?: string): Rect {
    const [minX, minY, maxX, maxY] =
        source && destination && source !== destination ? transformExtent(extent, source, destination) : extent;
    const rect = { minX, minY, maxX, maxY };
    return rect;
}

/**
 * Intended to be used with VectorSource and setLoader to set up
 * a single file FlatGeobuf as a source.
 * @param source
 * @param url
 * @param strategy
 * @param clear
 * @param options
 * @returns
 */
export function createLoader(
    source: VectorSource<FeatureLike>,
    url: string,
    strategy: LoadingStrategy = all,
    clear = false,
    options: OlDeserializeOptions = {},
): FeatureLoader<FeatureLike> {
    return async (extent, _resolution, projection, success, failure) => {
        try {
            if (clear) source.clear();
            options.dataProjection ??= 'EPSG:4326';
            options.featureProjection ??= projection.getCode();
            const features: FeatureLike[] = [];
            let it: AsyncGenerator<FeatureLike> | undefined;
            if (strategy === all && !options.seekableZstd) {
                const response = await fetch(url, { headers: options.headers });
                it = deserialize(response.body as ReadableStream, options);
            } else {
                const rect = extentToRect(extent, options.featureProjection, options.dataProjection);
                it = deserialize(url, { ...options, rect });
            }
            for await (const feature of it) {
                features.push(feature);
                source.addFeature(feature);
            }
            success?.(features);
            return features;
        } catch (e) {
            console.error(e);
            failure?.();
            return [];
        }
    };
}

/**
 * Intended to be used with VectorTileSource as pseudo URL to key requests.
 * @param tileCoord
 * @returns
 */
export const tileUrlFunction = (tileCoord: TileCoord): string => JSON.stringify(tileCoord);

/**
 * Intended to be used with VectorTileSource and setTileLoadFunction to set up
 * a single file FlatGeobuf as a source.
 * @param source
 * @param url
 * @param options
 * @returns
 */
export function createTileLoadFunction(source: VectorTileSource, url: string, options: OlDeserializeOptions = {}) {
    const projection = source.getProjection();
    options.dataProjection ??= 'EPSG:4326';
    options.featureProjection ??= projection?.getCode() ?? 'EPSG:3857';
    const tileLoadFunction: LoadFunction = (tile) => {
        const vectorTile = tile as VectorTile<FeatureLike>;
        const loader: FeatureLoader = async (extent): Promise<FeatureLike[]> => {
            const rect = extentToRect(extent, options.featureProjection, options.dataProjection);
            const it = deserialize(url, { ...options, rect });
            const features: FeatureLike[] = [];
            for await (const feature of it) features.push(feature);
            vectorTile.setFeatures(features);
            return features;
        };
        vectorTile.setLoader(loader);
    };
    return tileLoadFunction;
}

export type { SerializeOptions } from './generic/featurecollection.js';
