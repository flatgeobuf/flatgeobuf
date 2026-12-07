import type { HeaderMetaFn } from '../generic';
import type { RangeClient } from '../http-reader.js';
import type { Where } from '../index-sidecar/where.js';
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
    /**
     * Only read the features that satisfy these conditions, using an index sidecar (`<file>.fgx`,
     * see doc/index-sidecar.md) so that only the matching features are fetched. A list means all
     * conditions. Can be combined with `rect`.
     *
     * Needs a byte array or URL input, not a stream. For a byte array or a seekable Zstandard
     * input `sidecar` is required. The `id` of each feature is then its byte offset in the
     * feature section of the file, and the order of the features is not defined.
     */
    where?: Where;
    /**
     * With `where`: the most features to return, 100 by default; `Infinity` for no limit. If more
     * features match, only `limit` of them are returned and `truncatedFn` is told. A query that
     * matches very many features, such as a short substring, would otherwise read most of the
     * file. Without `where` this option is an error.
     *
     * Features are returned in file order (by offset). When the result is cut it holds the first
     * matches in file order, with one exception: if the only condition is a range (`gt`, `gte`,
     * `lt` or `lte`), the index is read only as far as the smallest column values, and the result
     * holds `limit` of the `limit + 1` matches with the smallest values. Which of them is not
     * specified.
     */
    limit?: number;
    /**
     * With `where`: called once, when the query has finished, with `true` if more than `limit`
     * features matched (so the result is incomplete) and `false` otherwise. Not called if the
     * consumer stops early or the query fails.
     */
    truncatedFn?: (truncated: boolean) => void;
    /**
     * Where to read the index sidecar from: a URL, the bytes, or a range client. Defaults to the
     * input URL with `.fgx` appended.
     */
    sidecar?: string | Uint8Array | RangeClient;
}
