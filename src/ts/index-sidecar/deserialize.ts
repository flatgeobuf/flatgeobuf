import { ArrayReader } from '../array-reader.js';
import type { DeserializeContext } from '../generic/deserialize.js';
import type { IFeature } from '../generic/feature.js';
import { ATTRIBUTE_HIT_OPTIONS, type FeatureHit, HttpReader } from '../http-reader.js';
import type { Rect } from '../packedrtree.js';
import { SidecarError } from './codec.js';
import { SidecarReader } from './reader.js';
import { evaluateWhere, normalizeWhere, passes } from './where.js';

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

    // The index questions and the spatial search are independent.
    const [evaluated, bboxHits] = await Promise.all([
        evaluateWhere(sidecar, conds),
        rect ? reader.searchBbox(rect) : undefined,
    ]);
    const { offsets, checks } = evaluated;

    let source: AsyncGenerator<{ id: number; feature: Parameters<typeof passes>[1] }>;
    if (bboxHits) {
        // Keep the spatial hits that the attribute index also found; they carry feature lengths.
        const wanted = offsets ? new Set(offsets) : undefined;
        const hits = bboxHits
            .filter(([offset]) => !wanted || wanted.has(offset))
            .sort((a, b) => a[0] - b[0])
            .map(([offset, , length]): FeatureHit => [offset, offset, length]);
        source = reader.readHits(hits, ATTRIBUTE_HIT_OPTIONS);
    } else if (offsets) {
        source = reader.selectOffsets(offsets);
    } else {
        throw new Error(
            'The "where" conditions cannot use the index: a "contains" pattern needs at least 3 characters, ' +
                'or another condition or "rect" to narrow the features first',
        );
    }
    for await (const { id, feature } of source) {
        if (passes(checks, feature, reader.header)) yield fromFeature(id, feature, reader.header);
    }
}
