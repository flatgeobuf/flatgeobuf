import { Repeater } from '@repeaterjs/repeater';
import * as flatbuffers from 'flatbuffers';

import Config from './config.js';
import { HEADER_MAX_BUFFER_SIZE, magicbytes, SIZE_PREFIX_LEN } from './constants.js';
import { Feature } from './flat-geobuf/feature.js';
import type { HeaderMeta } from './header-meta.js';
import { fromByteBuffer } from './header-meta.js';
import { calcTreeSize, DEFAULT_NODE_SIZE, NODE_ITEM_BYTE_LEN, type Rect, streamSearch } from './packedrtree.js';

export interface FeatureWithId {
    id: number;
    feature: Feature;
}

/**
 * A feature found by a search: its offset in the feature section, its index, and its length in
 * bytes or null if it is not known (the last feature of an indexed file, or any feature found
 * through an attribute index).
 */
export type FeatureHit = [offset: number, index: number, length: number | null];

/** Length assumed for a feature of unknown length, so one request usually reads a whole feature. */
const ESTIMATED_FEATURE_LENGTH = 2048;
/** Requests for features found through an attribute index are not larger than this. */
const MAX_BATCH_SPAN = 4 * 1024 * 1024;
/**
 * Features found through an attribute index are read with one request if they are closer together
 * than this. They are scattered over the file, so a larger gap would read mostly unwanted bytes.
 */
const ATTRIBUTE_HIT_GAP = 8 * 1024;
/** Requests for features found through an attribute index that are in flight at once. */
const MAX_CONCURRENT_BATCHES = 8;

export interface ReadHitsOptions {
    /** Length to assume for a hit of unknown length. The default, 4, reads only the size prefix. */
    unknownLength?: number;
    /** Do not merge features into a request larger than this many bytes. */
    maxBatchSpan?: number;
    /** Merge features that are at most this many bytes apart. Default: `Config.extraRequestThreshold()`. */
    maxGap?: number;
    /** Requests in flight at once. */
    maxConcurrent?: number;
}

/** How to read features found through an attribute index. */
export const ATTRIBUTE_HIT_OPTIONS: ReadHitsOptions = {
    unknownLength: ESTIMATED_FEATURE_LENGTH,
    maxBatchSpan: MAX_BATCH_SPAN,
    maxGap: ATTRIBUTE_HIT_GAP,
    maxConcurrent: MAX_CONCURRENT_BATCHES,
};

export interface RangeClient {
    /** requiredLength excludes optional prefetch bytes at the end of the requested range. */
    getRange(begin: number, length: number, purpose: string, requiredLength?: number): Promise<ArrayBuffer>;
}

export class HttpReader {
    private headerClient: BufferedHttpRangeClient;
    public header: HeaderMeta;
    private headerLength: number;
    private indexLength: number;
    private nocache: boolean;
    private headers: HeadersInit;

    constructor(
        headerClient: BufferedHttpRangeClient,
        header: HeaderMeta,
        headerLength: number,
        indexLength: number,
        nocache: boolean,
        headers: HeadersInit = {},
    ) {
        this.headerClient = headerClient;
        this.header = header;
        this.headerLength = headerLength;
        this.indexLength = indexLength;
        this.nocache = nocache;
        this.headers = headers;
    }

    // Fetch the header, preparing the reader to read Feature data.
    //
    // and potentially some opportunistic fetching of the index.
    static async open(
        url: string,
        nocache: boolean,
        headers: HeadersInit = {},
        signal?: AbortSignal,
        requireIndex = true,
    ): Promise<HttpReader> {
        return HttpReader.openSource(
            new HttpRangeClient(url, nocache, headers, signal),
            nocache,
            headers,
            requireIndex,
        );
    }

    /**
     * @param requireIndex Fail unless the file has a spatial index. Pass false to read features by
     *   offset (for example with an attribute index sidecar); then the top of the spatial index is
     *   not prefetched and `selectBbox` fails for a file without a spatial index.
     */
    static async openSource(
        rangeClient: RangeClient,
        nocache = false,
        headers: HeadersInit = {},
        requireIndex = true,
    ): Promise<HttpReader> {
        // In reality, the header is probably less than half this size, but
        // better to overshoot and fetch an extra kb rather than have to issue
        // a second request.
        const assumedHeaderLength = 2024;

        const headerClient = new BufferedHttpRangeClient(rangeClient, nocache, headers);

        // Immediately following the header is the optional spatial index, we deliberately fetch
        // a small part of that to skip subsequent requests.
        const assumedIndexLength = (() => {
            // The actual branching factor will be in the header, but since we
            // don't have the header yet, we just guess. The consequence of
            // getting this wrong isn't terminal, it only means we may be
            // fetching slightly more than we need or that we need to make an
            // extra request later.
            const assumedBranchingFactor = DEFAULT_NODE_SIZE;

            // NOTE: each layer is exponentially larger
            const prefetchedLayers = 3;

            let result = 0;
            let i: number;
            for (i = 0; i < prefetchedLayers; i++) {
                const layer_width = assumedBranchingFactor ** i * NODE_ITEM_BYTE_LEN;
                result += layer_width;
            }
            return result;
        })();

        // Without a required spatial index the top of it is not worth fetching.
        const prefetchIndexLength = requireIndex ? assumedIndexLength : 0;
        const minReqLength = assumedHeaderLength + prefetchIndexLength;
        console.debug(
            `fetching header. minReqLength: ${minReqLength} (assumedHeaderLength: ${assumedHeaderLength}, assumedIndexLength: ${prefetchIndexLength})`,
        );

        {
            const bytes = new Uint8Array(await headerClient.getRange(0, 8, minReqLength, 'header'));
            if (!bytes.subarray(0, 3).every((v, i) => magicbytes[i] === v)) {
                console.error(`bytes: ${bytes} != ${magicbytes}`);
                throw new Error('Not a FlatGeobuf file');
            }
            console.debug('magic bytes look good');
        }

        let headerLength: number;
        {
            const bytes = await headerClient.getRange(8, 4, minReqLength, 'header');
            headerLength = new DataView(bytes).getUint32(0, true);
            if (headerLength > HEADER_MAX_BUFFER_SIZE || headerLength < 8) {
                // minimum size check avoids panic in FlatBuffers header decoding
                throw new Error('Invalid header size');
            }
            console.debug(`headerLength: ${headerLength}`);
        }

        // A header larger than assumed needs another request; keep prefetching the top of the index with it.
        const bytes = await headerClient.getRange(
            magicbytes.length,
            SIZE_PREFIX_LEN + headerLength,
            SIZE_PREFIX_LEN + headerLength + prefetchIndexLength,
            'header',
        );
        const bb = new flatbuffers.ByteBuffer(new Uint8Array(bytes));
        const header = fromByteBuffer(bb);

        if (requireIndex && header.indexNodeSize === 0) {
            throw new Error('No index found, cannot read features filtered by bbox');
        }

        // Features follow the header directly in a file without a spatial index. When the index is
        // required, an indexed file always gets its size computed, as before.
        const indexLength =
            header.indexNodeSize > 0 && (requireIndex || header.featuresCount > 0)
                ? calcTreeSize(header.featuresCount, header.indexNodeSize)
                : 0;

        console.debug('completed: opening http reader');
        return new HttpReader(headerClient, header, headerLength, indexLength, nocache, headers);
    }

    /**
     * Search the spatial index: the features inside `rect`, without reading them.
     * Hits are in the order of the index.
     */
    async searchBbox(rect: Rect): Promise<FeatureHit[]> {
        if (this.header.indexNodeSize === 0) throw new Error('No index found, cannot read features filtered by bbox');

        // Read R-Tree index and build filter for features within bbox
        const lengthBeforeTree = this.lengthBeforeTree();

        const bufferedClient = this.headerClient;
        const readNode = async (offsetIntoTree: number, size: number): Promise<ArrayBuffer> => {
            const minReqLength = 0;
            return bufferedClient.getRange(lengthBeforeTree + offsetIntoTree, size, minReqLength, 'index');
        };

        const hits: FeatureHit[] = [];
        for await (const [featureOffset, featureIdx, featureLength] of streamSearch(
            this.header.featuresCount,
            this.header.indexNodeSize,
            rect,
            readNode,
        )) {
            hits.push([featureOffset, featureIdx, featureLength]);
        }
        this.headerClient.logUsage('header+index');
        return hits;
    }

    async *selectBbox(rect: Rect): AsyncGenerator<FeatureWithId, void, unknown> {
        yield* this.readHits(await this.searchBbox(rect));
    }

    /**
     * Read the features at the given offsets (relative to the start of the feature section), for
     * example found through an attribute index sidecar. Works without a spatial index.
     *
     * The `id` of a feature found this way is its offset: its position among the features is not
     * known without reading the spatial index. At most {@link MAX_CONCURRENT_BATCHES} requests are
     * in flight and no request is larger than {@link MAX_BATCH_SPAN}, except for a single feature.
     */
    async *selectOffsets(offsets: readonly number[]): AsyncGenerator<FeatureWithId, void, unknown> {
        const sorted = [...new Set(offsets)].sort((a, b) => a - b);
        const hits: FeatureHit[] = sorted.map((offset) => [offset, offset, null]);
        yield* this.readHits(hits, ATTRIBUTE_HIT_OPTIONS);
    }

    /**
     * Read features found by a search. Hits must be in ascending offset order. Neighbouring
     * features are read with one request. Features are yielded as they arrive, so the results of
     * different requests may be intermixed.
     */
    async *readHits(hits: readonly FeatureHit[], options: ReadHitsOptions = {}): AsyncGenerator<FeatureWithId> {
        // For a hit without a length: the last feature of an indexed file (whose length cannot be
        // derived from its neighbour in the index) or any hit of an attribute index.
        //
        // We could *guess* the size for the final feature, but we'd risk overshooting the
        // length, which will cause some webservers to return HTTP 416: Unsatisfiable range.
        // So by default we fetch only the final features byte length, stored in the first 4 bytes.
        const { unknownLength = 4, maxBatchSpan = Number.POSITIVE_INFINITY } = options;
        const maxGap = options.maxGap ?? Config.global.extraRequestThreshold();
        const maxConcurrent = options.maxConcurrent ?? Number.POSITIVE_INFINITY;

        const batches: [number, number, number][][] = [];
        let currentBatch: [number, number, number][] = [];
        for (const [featureOffset, featureIdx, hitLength] of hits) {
            const featureLength = hitLength || unknownLength;

            if (currentBatch.length === 0) {
                currentBatch.push([featureOffset, featureLength, featureIdx]);
                continue;
            }

            const prevFeature = currentBatch[currentBatch.length - 1];
            const gap = featureOffset - (prevFeature[0] + prevFeature[1]);
            const span = featureOffset + featureLength - currentBatch[0][0];
            if (gap > maxGap || span > maxBatchSpan) {
                console.debug(`Pushing new feature batch, since gap ${gap} was too large`);
                batches.push(currentBatch);
                currentBatch = [];
            }

            currentBatch.push([featureOffset, featureLength, featureIdx]);
        }
        if (currentBatch.length > 0) {
            batches.push(currentBatch);
        }

        // Fetch the batches concurrently, yielding features as they become available, meaning the
        // results may be intermixed.
        const estimated = unknownLength !== 4;
        const readers = batches.map((batch) => this.readFeatureBatchOrRetry(batch, estimated));
        for (let i = 0; i < readers.length; i += maxConcurrent) {
            yield* Repeater.merge(readers.slice(i, i + maxConcurrent));
        }
    }

    /**
     * Like `readFeatureBatch`, but if the request fails before the first feature, as a strict server
     * can when an estimated length reaches past the end of the file, retry with only the length of
     * the last feature.
     */
    private async *readFeatureBatchOrRetry(
        batch: [number, number, number][],
        estimated: boolean,
    ): AsyncGenerator<FeatureWithId, void, unknown> {
        let yielded = 0;
        try {
            for await (const f of this.readFeatureBatch(batch, this.nocache)) {
                yielded++;
                yield f;
            }
        } catch (e) {
            if (!estimated || yielded > 0) throw e;
            const safe = batch.map((b, i): [number, number, number] => (i === batch.length - 1 ? [b[0], 4, b[2]] : b));
            yield* this.readFeatureBatch(safe, this.nocache);
        }
    }

    lengthBeforeTree(): number {
        // FGB Layout is: [magicbytes (fixed), headerLength (i32), header (variable), Tree (variable), Features (variable)]
        return magicbytes.length + SIZE_PREFIX_LEN + this.headerLength;
    }

    lengthBeforeFeatures(): number {
        return this.lengthBeforeTree() + this.indexLength;
    }

    buildFeatureClient(nocache: boolean): BufferedHttpRangeClient {
        return new BufferedHttpRangeClient(this.headerClient.httpClient, nocache, this.headers);
    }

    /**
     * Fetch a batch of features in a single request, yielding each Feature
     *
     * `batch`: [offset, length] of features in the batch
     */
    async *readFeatureBatch(
        batch: [number, number, number][],
        nocache: boolean,
    ): AsyncGenerator<FeatureWithId, void, unknown> {
        const [firstFeatureOffset] = batch[0];
        const [lastFeatureOffset, lastFeatureLength] = batch[batch.length - 1];

        const batchStart = firstFeatureOffset;
        const batchEnd = lastFeatureOffset + lastFeatureLength;
        const batchSize = batchEnd - batchStart;

        // A new feature client is needed for each batch to own the underlying buffer as features are yielded.
        const featureClient = this.buildFeatureClient(nocache);

        let minFeatureReqLength = batchSize;
        for (const [featureOffset, , featureIdx] of batch) {
            const feature = await this.readFeature(featureClient, featureOffset, minFeatureReqLength);
            yield { id: featureIdx, feature };
            // Only set minFeatureReqLength for the first request.
            //
            // This should only affect a batch that contains the final feature, otherwise
            // we've calculated `batchSize` to get all the data we need for the batch.
            // For the very final feature in a dataset, we don't know it's length, so we
            // will end up executing an extra request for that batch.
            minFeatureReqLength = 0;
        }
        featureClient.logUsage('feature');
    }

    async readFeature(
        featureClient: BufferedHttpRangeClient,
        featureOffset: number,
        minFeatureReqLength: number,
    ): Promise<Feature> {
        const offset = featureOffset + this.lengthBeforeFeatures();

        let featureLength: number;
        {
            const bytes = await featureClient.getRange(offset, 4, minFeatureReqLength, 'feature length');
            featureLength = new DataView(bytes).getUint32(0, true);
        }

        const byteBuffer = await featureClient.getRange(offset + 4, featureLength, minFeatureReqLength, 'feature data');
        const bytes = new Uint8Array(byteBuffer);
        const bytesAligned = new Uint8Array(featureLength + SIZE_PREFIX_LEN);
        bytesAligned.set(bytes, SIZE_PREFIX_LEN);
        const bb = new flatbuffers.ByteBuffer(bytesAligned);
        return Feature.getSizePrefixedRootAsFeature(bb);
    }
}

class BufferedHttpRangeClient {
    httpClient: RangeClient;
    bytesEverUsed = 0;
    bytesEverFetched = 0;

    private buffer: ArrayBuffer = new ArrayBuffer(0);

    // Byte offset of `buffer` with respect to the beginning of the file being
    // buffered
    private head = 0;

    constructor(source: string | RangeClient, nocache: boolean, headers: HeadersInit = {}) {
        if (typeof source === 'string') {
            this.httpClient = new HttpRangeClient(source, nocache, headers);
        } else if ('getRange' in source) {
            this.httpClient = source;
        } else {
            throw new Error('Unknown source');
        }
    }

    async getRange(start: number, length: number, minReqLength: number, purpose: string): Promise<ArrayBuffer> {
        this.bytesEverUsed += length;

        const start_i = start - this.head;
        const end_i = start_i + length;
        if (start_i >= 0 && end_i <= this.buffer.byteLength) {
            return this.buffer.slice(start_i, end_i);
        }

        const lengthToFetch = Math.max(length, minReqLength);

        this.bytesEverFetched += lengthToFetch;
        console.debug(`requesting for new Range: ${start}-${start + lengthToFetch - 1}`);
        this.buffer = await this.httpClient.getRange(start, lengthToFetch, purpose, length);
        this.head = start;

        return this.buffer.slice(0, length);
    }

    logUsage(purpose: string): void {
        const category = purpose.split(' ')[0];
        const used = this.bytesEverUsed;
        const requested = this.bytesEverFetched;
        const efficiency = ((100.0 * used) / requested).toFixed(2);

        console.debug(`${category} bytes used/requested: ${used} / ${requested} = ${efficiency}%`);
    }
}

export class HttpRangeClient {
    url: string;
    nocache: boolean;
    headers: HeadersInit;
    requestsEverMade = 0;
    bytesEverRequested = 0;

    constructor(
        url: string,
        nocache: boolean,
        headers: HeadersInit = {},
        private readonly signal?: AbortSignal,
    ) {
        this.url = url;
        this.nocache = nocache;
        this.headers = headers;
    }

    async getRange(begin: number, length: number, purpose: string, requiredLength = length): Promise<ArrayBuffer> {
        this.requestsEverMade += 1;
        this.bytesEverRequested += length;

        const range = `bytes=${begin}-${begin + length - 1}`;
        console.debug(
            `request: #${this.requestsEverMade}, purpose: ${purpose}), bytes: (this_request: ${length}, ever: ${this.bytesEverRequested}), Range: ${range}`,
        );

        // TODO: better parallelize requests on Chrome
        //
        // Safari and Firefox have no issue performing Range requests
        // for a resource in parallel, but Chrome will stall a
        // subsequent request to the resource until it's received the
        // response headers of the prior request. So, it still allows
        // some limited parallelization, but it's not ideal.
        //
        // This is seemingly an artifact of how Chrome manages caching
        // and it might differ between platforms. We could work around it
        // by setting the request header:
        //
        //      'Cache-Control': 'no-cache, no-store'
        //
        // This allows requests to be fully parallelized in Chrome, but
        // then Chrome won't cache the response, so it seems not a
        // great trade-off.
        //
        // Another work around would be to make each Range request for
        // a separate URL by appending something like
        // `?cache_buster=<range>` to the URL, but then Chrome will
        // require an additional CORS preflight OPTIONS requests per
        // Range, which is also not a great trade-off.
        //
        // See:
        // https://bugs.chromium.org/p/chromium/issues/detail?id=969828&q=concurrent%20range%20requests&can=2
        // https://stackoverflow.com/questions/27513994/chrome-stalls-when-making-multiple-requests-to-same-resource
        const headers = new Headers(this.headers);
        headers.set('Range', range);
        if (this.nocache) headers.set('Cache-Control', 'no-cache, no-store');

        const response = await fetch(this.url, { headers, signal: this.signal });
        // Some servers reject the entire range if the prefetched tail extends past EOF.
        if (response.status === 416 && requiredLength > 0 && requiredLength < length) {
            await response.body?.cancel();
            return this.getRange(begin, requiredLength, purpose);
        }
        if (!response.ok) throw new Error(`HTTP request failed: ${response.status} ${response.statusText}`);
        const arrayBuffer = await response.arrayBuffer();
        return arrayBuffer;
    }
}
