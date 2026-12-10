import { ArrayReader } from '../array-reader.js';
import type { Feature } from '../flat-geobuf/feature.js';
import type { DeserializeContext } from '../generic/deserialize.js';
import type { IFeature } from '../generic/feature.js';
import { ATTRIBUTE_HIT_OPTIONS, type FeatureHit, HttpReader } from '../http-reader.js';
import type { Rect } from '../packedrtree.js';
import { SidecarError } from './codec.js';
import { DEFAULT_LIMIT, SidecarReader } from './reader.js';
import { candidateChunks, evaluateWhere, normalizeWhere } from './where.js';

interface FeatureReader {
    header: HttpReader['header'];
    searchBbox(rect: Rect): Promise<FeatureHit[]>;
    selectOffsets: HttpReader['selectOffsets'];
    readHits: HttpReader['readHits'];
}

async function openSidecar(
    ctx: DeserializeContext,
    defaultSource: string | undefined,
    header: Promise<HttpReader['header']>,
) {
    const source = ctx.sidecar ?? defaultSource;
    if (source === undefined) {
        throw new Error('The "sidecar" option is required: there is no URL to derive the sidecar location from');
    }
    try {
        return await SidecarReader.open(
            source,
            header.then((h) => h.columns),
            ctx.nocache ?? false,
            ctx.headers ?? {},
            ctx.signal,
        );
    } catch (e) {
        if (e instanceof SidecarError) throw e;
        const where = typeof source === 'string' ? ` ${source}` : '';
        const reason = e instanceof Error ? e.message : String(e);
        throw new Error(`Could not read the index sidecar${where}: ${reason}. Create it, or pass options.sidecar.`, {
            cause: e,
        });
    }
}

/**
 * Read the features that satisfy `ctx.where`, using the index sidecar. Only the index pages and
 * the matching features are fetched. With `ctx.rect` the features must also be inside the
 * rectangle, which needs a spatial index in the data file.
 *
 * The `id` of each feature is its byte offset in the feature section. The order of the features
 * is not defined: features of different requests can be intermixed.
 */
export async function* deserializeWhere(input: Uint8Array | string, ctx: DeserializeContext): AsyncGenerator<IFeature> {
    const { rect, fromFeature, headerMetaFn, nocache = false, headers = {} } = ctx;
    const conds = normalizeWhere(ctx.where as NonNullable<typeof ctx.where>);
    const limit = ctx.limit ?? DEFAULT_LIMIT;
    if (limit !== Number.POSITIVE_INFINITY && !(Number.isInteger(limit) && limit >= 1)) {
        throw new Error(`The "limit" option must be a positive integer or Infinity, not ${String(limit)}`);
    }

    let reader: FeatureReader;
    let sidecar: SidecarReader;
    if (input instanceof Uint8Array) {
        const ar = ArrayReader.open(input);
        reader = ar;
        sidecar = await openSidecar(ctx, undefined, Promise.resolve(ar.header));
    } else if (ctx.seekableZstd) {
        const { SeekableZstdReader } = await import('../seekable-zstd.js');
        const source = await SeekableZstdReader.open(input, nocache, headers, undefined, ctx.signal);
        const hr = await HttpReader.openSource(source, nocache, headers, rect !== undefined);
        reader = hr;
        sidecar = await openSidecar(ctx, undefined, Promise.resolve(hr.header));
    } else {
        // The data file header and the sidecar directory are fetched together.
        const opening = HttpReader.open(input, nocache, headers, ctx.signal, rect !== undefined);
        const [hr, sc] = await Promise.all([
            opening,
            openSidecar(
                ctx,
                `${input}.fgx`,
                opening.then((r) => r.header),
            ),
        ]);
        reader = hr;
        sidecar = sc;
    }
    if (headerMetaFn) headerMetaFn(reader.header);

    // The index questions and the spatial search are independent. The limit goes to the index only
    // when nothing else narrows the result afterwards.
    const [evaluated, bboxHits] = await Promise.all([
        evaluateWhere(sidecar, conds, rect ? Number.POSITIVE_INFINITY : limit, !rect),
        rect ? reader.searchBbox(rect) : undefined,
    ]);
    const { offsets, check } = evaluated;

    // The hits to read, ascending by offset, and how to read some of them.
    const header = reader.header;
    let hits: FeatureHit[] | undefined;
    let read: (chunk: FeatureHit[]) => AsyncGenerator<{ id: number; feature: Feature }>;
    if (bboxHits) {
        // Keep the spatial hits that the attribute index also found; they carry feature lengths.
        const wanted = offsets ? new Set(offsets) : undefined;
        hits = bboxHits
            .filter(([offset]) => !wanted || wanted.has(offset))
            .sort((a, b) => a[0] - b[0])
            .map(([offset, , length]): FeatureHit => [offset, offset, length]);
        read = (chunk) => reader.readHits(chunk, ATTRIBUTE_HIT_OPTIONS);
    } else if (evaluated.served) {
        read = (chunk) => reader.selectOffsets(chunk.map((h) => h[0]));
    } else {
        throw new Error(
            'The "where" conditions cannot use the index: a "contains" pattern needs at least 3 characters, ' +
                'or another condition or "rect" to narrow the features first',
        );
    }

    if (limit === Number.POSITIVE_INFINITY) {
        const all = hits ?? (offsets as number[]).map((offset): FeatureHit => [offset, offset, null]);
        for await (const { id, feature } of read(all)) {
            if (check(feature, header)) yield fromFeature(id, feature, header);
        }
        ctx.truncatedFn?.(false);
        return;
    }

    // With a limit, read the hits in file order in growing parts until there are more matches than
    // the limit, so that the first `limit` matches are the same however the requests interleave.
    // The parts come from the index lazily: a part that is never asked for is never read. If the
    // index was cut at `limit + 1` offsets, all of them match, so that alone makes the result
    // truncated.
    const parts: AsyncIterable<FeatureHit[]> = hits
        ? slices(hits, limit + 1)
        : mapChunks(candidateChunks(evaluated, limit + 1));
    const matches: { id: number; feature: Feature }[] = [];
    for await (const part of parts) {
        const found: { id: number; feature: Feature }[] = [];
        for await (const f of read(part)) if (check(f.feature, header)) found.push(f);
        found.sort((a, b) => a.id - b.id);
        matches.push(...found);
        if (matches.length > limit) break;
    }
    for (const { id, feature } of matches.slice(0, limit)) yield fromFeature(id, feature, header);
    ctx.truncatedFn?.(matches.length > limit);
}

async function* slices(hits: FeatureHit[], first: number): AsyncGenerator<FeatureHit[]> {
    for (let at = 0, size = first; at < hits.length; at += size, size *= 2) yield hits.slice(at, at + size);
}

async function* mapChunks(chunks: AsyncGenerator<number[]>): AsyncGenerator<FeatureHit[]> {
    for await (const offsets of chunks) yield offsets.map((offset): FeatureHit => [offset, offset, null]);
}
