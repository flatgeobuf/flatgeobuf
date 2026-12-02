import type { HeaderMetaFn } from '../generic';
import type { Rect } from '../packedrtree';
import type { FromFeatureFn } from './featurecollection.js';

export interface DeserializeContext extends DeserializeOptions {
    fromFeature: FromFeatureFn;
}

export interface DeserializeOptions {
    /** Filter rectangle for spatial queries. */
    rect?: Rect;
    /** The input is wrapped in the standard seekable-Zstandard format. */
    seekableZstd?: boolean;
    /** Callback that will receive header metadata when available. */
    headerMetaFn?: HeaderMetaFn;
    /** Header to request the file from. */
    headers?: HeadersInit;
    /** Stop reading features and cancel pending reads when the signal is aborted. */
    signal?: AbortSignal;
    /** Disable caching of the file. */
    nocache?: boolean;
}
