import * as flatbuffers from 'flatbuffers';
import { HEADER_MAX_BUFFER_SIZE, magicbytes, SIZE_PREFIX_LEN } from './constants.js';
import { Feature } from './flat-geobuf/feature.js';
import type { HeaderMeta } from './header-meta.js';
import { fromByteBuffer } from './header-meta.js';
import type { FeatureHit, FeatureWithId, ReadHitsOptions } from './http-reader.js';
import { calcTreeSize, type Rect, streamSearch } from './packedrtree.js';

export class ArrayReader {
    private bytes: Uint8Array;
    public header: HeaderMeta;
    private headerLength: number;
    private indexLength: number;

    constructor(bytes: Uint8Array, header: HeaderMeta, headerLength: number, indexLength: number) {
        this.bytes = bytes;
        this.header = header;
        this.headerLength = headerLength;
        this.indexLength = indexLength;
    }

    static open(bytes: Uint8Array): ArrayReader {
        if (!bytes.subarray(0, 3).every((v, i) => magicbytes[i] === v)) {
            throw new Error('Not a FlatGeobuf file');
        }

        const headerLength = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength).getUint32(
            magicbytes.length,
            true,
        );
        if (headerLength > HEADER_MAX_BUFFER_SIZE || headerLength < 8) {
            throw new Error('Invalid header size');
        }

        const headerBytes = bytes.subarray(magicbytes.length, magicbytes.length + SIZE_PREFIX_LEN + headerLength);
        const bb = new flatbuffers.ByteBuffer(headerBytes);
        const header = fromByteBuffer(bb);

        const { featuresCount, indexNodeSize } = header;
        // An unindexed dataset stores its features directly after the header, so there is
        // nothing to skip. Guessing a tree size here would misplace the feature section.
        const indexLength = indexNodeSize > 0 ? calcTreeSize(featuresCount, indexNodeSize) : 0;

        return new ArrayReader(bytes, header, headerLength, indexLength);
    }

    /**
     * Read the features at the given offsets (relative to the start of the feature section), for
     * example found through an attribute index sidecar. Works without a spatial index.
     *
     * The `id` of a feature found this way is its offset: its position among the features is not
     * known without reading the spatial index.
     */
    async *selectOffsets(offsets: readonly number[]): AsyncGenerator<FeatureWithId, void, unknown> {
        for (const offset of [...new Set(offsets)].sort((a, b) => a - b)) {
            yield { id: offset, feature: this.readFeature(offset) };
        }
    }

    /** Read features found by a search, in the order given. The options only matter for remote files. */
    async *readHits(hits: readonly FeatureHit[], _options: ReadHitsOptions = {}): AsyncGenerator<FeatureWithId> {
        for (const [offset, id] of hits) yield { id, feature: this.readFeature(offset) };
    }

    async *selectBbox(rect: Rect): AsyncGenerator<FeatureWithId, void, unknown> {
        yield* this.readHits(await this.searchBbox(rect));
    }

    /** Search the spatial index: the features inside `rect`, without reading them. */
    async searchBbox(rect: Rect): Promise<FeatureHit[]> {
        if (this.header.indexNodeSize === 0) throw new Error('No index found, cannot read features filtered by bbox');

        const lengthBeforeTree = this.lengthBeforeTree();

        const readNode = async (offsetIntoTree: number, size: number): Promise<ArrayBuffer> => {
            const start = lengthBeforeTree + offsetIntoTree;
            // Buffer.slice returns a view, so copy explicitly to get an ArrayBuffer holding only this range.
            return new Uint8Array(this.bytes.subarray(start, start + size)).buffer;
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
        return hits;
    }

    private lengthBeforeTree(): number {
        return magicbytes.length + SIZE_PREFIX_LEN + this.headerLength;
    }

    private lengthBeforeFeatures(): number {
        return this.lengthBeforeTree() + this.indexLength;
    }

    /** The feature at `featureOffset` (relative to the start of the feature section). */
    featureAt(featureOffset: number): Feature {
        return this.readFeature(featureOffset);
    }

    private readFeature(featureOffset: number): Feature {
        const offset = featureOffset + this.lengthBeforeFeatures();

        const featureLength = new DataView(this.bytes.buffer, this.bytes.byteOffset, this.bytes.byteLength).getUint32(
            offset,
            true,
        );
        const featureBytes = this.bytes.subarray(offset + 4, offset + 4 + featureLength);

        const bytesAligned = new Uint8Array(featureLength + SIZE_PREFIX_LEN);
        bytesAligned.set(featureBytes, SIZE_PREFIX_LEN);

        const bb = new flatbuffers.ByteBuffer(bytesAligned);
        return Feature.getSizePrefixedRootAsFeature(bb);
    }
}
