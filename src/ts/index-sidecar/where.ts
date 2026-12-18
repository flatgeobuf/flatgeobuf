import type { Feature } from '../flat-geobuf/feature.js';
import type { HeaderMeta } from '../header-meta.js';
import {
    caseFold,
    caseFoldCodePoints,
    cmpKeys,
    type KeyKind,
    type KeyValue,
    keyBound,
    keyFromQuery,
    keyFromRaw,
    withinBounds,
} from './codec.js';
import { rawProperties } from './raw-properties.js';
import type { ListCursor, RangeBounds, SidecarReader } from './reader.js';
import { intersect } from './tree.js';

/**
 * Operators for one column. Give `eq`, or `contains`, or bounds: at most one of `gt` and `gte` and
 * at most one of `lt` and `lte`.
 *
 * - `eq`: the column equals the value (needs a B-tree index on the column)
 * - `gt`, `gte`, `lt`, `lte`: the column is within the bounds (needs a B-tree index)
 * - `contains`: a String column contains the text, ignoring case by Unicode simple case folding
 *   (needs a trigram index)
 */
export interface Operators {
    eq?: KeyValue;
    gt?: KeyValue;
    gte?: KeyValue;
    lt?: KeyValue;
    lte?: KeyValue;
    contains?: string;
    /** With `contains`: do not ignore case. The index narrows the candidates either way. */
    caseSensitive?: boolean;
}

/** Conditions by column name. All of them must hold. */
export type Where = Record<string, Operators>;

/** One column and its operators, after validation. */
export interface Condition extends Operators {
    column: string;
}

const VALUE_OPERATORS = ['eq', 'gt', 'gte', 'lt', 'lte', 'contains'] as const;
const KNOWN = new Set<string>([...VALUE_OPERATORS, 'caseSensitive']);

export type ConditionKind = 'eq' | 'range' | 'contains';

export function conditionKind(c: Condition): ConditionKind {
    const given = VALUE_OPERATORS.filter((op) => c[op] !== undefined);
    if (given.length === 0)
        throw new Error(`where: the condition on ${c.column} needs one of ${VALUE_OPERATORS.join(', ')}`);
    if (c.eq !== undefined || c.contains !== undefined) {
        if (given.length > 1) throw new Error(`where: the condition on ${c.column} combines ${given.join(' and ')}`);
        return c.eq !== undefined ? 'eq' : 'contains';
    }
    if (c.gt !== undefined && c.gte !== undefined) throw new Error(`where: ${c.column} has both gt and gte`);
    if (c.lt !== undefined && c.lte !== undefined) throw new Error(`where: ${c.column} has both lt and lte`);
    return 'range';
}

/**
 * Validate a `where` option. A condition that is not understood is an error, never ignored: a
 * misspelled operator would otherwise select every feature.
 */
export function normalizeWhere(where: Where): Condition[] {
    if (where === null || typeof where !== 'object' || Array.isArray(where)) {
        throw new Error(
            'where: expected an object with a condition for each column, for example { NAME: { eq: "x" } }',
        );
    }
    const entries = Object.entries(where);
    if (entries.length === 0) throw new Error('where: no conditions given');
    return entries.map(([column, ops]) => {
        if (ops === null || typeof ops !== 'object' || Array.isArray(ops)) {
            throw new Error(`where: the condition on ${column} must be an object such as { eq: value }`);
        }
        for (const key of Object.keys(ops)) {
            if (!KNOWN.has(key)) {
                throw new Error(
                    `where: unknown operator ${JSON.stringify(key)} on ${column}, use ${[...KNOWN].join(', ')}`,
                );
            }
        }
        if (ops.caseSensitive !== undefined && typeof ops.caseSensitive !== 'boolean') {
            throw new Error(`where: caseSensitive on ${column} must be a boolean`);
        }
        const cond: Condition = { ...ops, column };
        const kind = conditionKind(cond);
        if (kind === 'contains' && typeof cond.contains !== 'string') {
            throw new Error(`where: contains on ${column} needs a string`);
        }
        if (ops.caseSensitive !== undefined && kind !== 'contains') {
            throw new Error(`where: caseSensitive on ${column} only applies to contains`);
        }
        return cond;
    });
}

/**
 * A pattern of exactly 3 code points has one trigram, and a feature has that trigram if and only if
 * its case folded value contains the case folded pattern. The index then lists the matches
 * themselves, not candidates, unless the comparison is case sensitive, so a limit can be applied
 * to the list.
 */
function isExactTrigram(c: Condition): boolean {
    return !c.caseSensitive && caseFoldCodePoints(c.contains as string).length === 3;
}

/** True if the feature satisfies the conditions that a check was made for. */
export type FeatureCheck = (feature: Feature, header: HeaderMeta) => boolean;

/** One condition as a test of the raw bytes of the column value of a feature. */
interface ColumnTest {
    column: string;
    test: (raw: Uint8Array) => boolean;
}

/**
 * A test of a condition on a value found in a feature. For `eq` and bounds it compares keys, made
 * from the value of the feature the way the writer made the key of the index and compared with the
 * code the index itself uses, so that the test and the index cannot disagree. A feature without a
 * value for the column fails every test, as it is in no index.
 */
function columnTest(sidecar: SidecarReader, c: Condition, covered: ReadonlySet<string>): ColumnTest {
    // A column that only a composite index covers has no index of its own: its key kind comes from
    // the type in the data file header, which is what the index was built from.
    const kindOf = (): KeyKind => {
        if (covered.has(c.column)) {
            const kind = sidecar.columnKind(c.column);
            if (kind) return kind;
        }
        return sidecar.indexKind(c.column);
    };
    switch (conditionKind(c)) {
        case 'eq': {
            const kind = kindOf();
            const want = keyFromQuery(kind, c.eq as KeyValue);
            return { column: c.column, test: (raw) => cmpKeys(kind, keyFromRaw(kind, raw), want) === 0 };
        }
        case 'range': {
            const kind = kindOf();
            const lo = keyBound(kind, c.gte ?? c.gt, c.gte !== undefined);
            const hi = keyBound(kind, c.lte ?? c.lt, c.lte !== undefined);
            return { column: c.column, test: (raw) => withinBounds(kind, keyFromRaw(kind, raw), lo, hi) };
        }
        case 'contains': {
            const pattern = c.contains as string;
            const decoder = new TextDecoder();
            if (c.caseSensitive) return { column: c.column, test: (raw) => decoder.decode(raw).includes(pattern) };
            const folded = caseFold(pattern);
            return { column: c.column, test: (raw) => caseFold(decoder.decode(raw)).includes(folded) };
        }
    }
}

/** A check of all the conditions on a feature, comparing as the index does. */
export function featureCheck(
    sidecar: SidecarReader,
    conds: Condition[],
    covered: ReadonlySet<string> = new Set(),
): FeatureCheck {
    if (conds.length === 0) return () => true;
    const tests = conds.map((c) => columnTest(sidecar, c, covered));
    const columns = new Set(tests.map((t) => t.column));
    return (feature, header) => {
        const raw = rawProperties(feature, header.columns, columns);
        return tests.every((t) => {
            const value = raw.get(t.column);
            return value !== undefined && t.test(value);
        });
    };
}

/**
 * Conditions that a composite B-tree answers together: equality on its first `eq.length` columns
 * and, if `range` is given, a range on the column after them.
 */
interface CompositeUse {
    /** All the columns of the index. */
    index: string[];
    eq: KeyValue[];
    range?: RangeBounds;
    /** Indexes into the conditions that it answers. */
    covered: number[];
}

/**
 * The conditions of a query, split into what composite indexes answer and the rest, which use the
 * indexes of single columns.
 */
interface Query {
    composites: CompositeUse[];
    rest: Condition[];
    /** Columns of the conditions that composite indexes answer. */
    coveredColumns: Set<string>;
}

/** The composite index that answers the most of the conditions `left`, if one is worth using. */
function bestComposite(sidecar: SidecarReader, conds: Condition[], left: number[]): CompositeUse | undefined {
    let best: CompositeUse | undefined;
    for (const index of sidecar.compositeIndexes()) {
        // Equality conditions on the first columns, as many as there are.
        const eq: KeyValue[] = [];
        const covered: number[] = [];
        for (const column of index) {
            const i = left.find((k) => conds[k].column === column && conditionKind(conds[k]) === 'eq');
            if (i === undefined) break;
            eq.push(conds[i].eq as KeyValue);
            covered.push(i);
        }
        // A range on the next column, which can be the first.
        let range: RangeBounds | undefined;
        const next = index[eq.length];
        if (next !== undefined) {
            const i = left.find((k) => conds[k].column === next && conditionKind(conds[k]) === 'range');
            if (i !== undefined) {
                const c = conds[i];
                range = { gt: c.gt, gte: c.gte, lt: c.lt, lte: c.lte };
                covered.push(i);
            }
        }
        if (covered.length === 0) continue;
        // One condition is only worth a composite scan if no single column index serves it.
        if (covered.length === 1 && sidecar.hasBtree(conds[covered[0]].column)) continue;
        if (!best || covered.length > best.covered.length) best = { index, eq, range, covered };
    }
    return best;
}

/**
 * Choose composite indexes greedily: the one that answers the most of the conditions that are left,
 * as long as it answers at least two, or one that has no single column index to use instead. What
 * no composite index answers uses the indexes of single columns.
 */
function queryOf(sidecar: SidecarReader, conds: Condition[]): Query {
    let left = conds.map((_, i) => i);
    const composites: CompositeUse[] = [];
    for (let best = bestComposite(sidecar, conds, left); best; best = bestComposite(sidecar, conds, left)) {
        const used = best.covered;
        left = left.filter((i) => !used.includes(i));
        composites.push(best);
    }
    const coveredColumns = new Set(composites.flatMap((c) => c.covered.map((i) => conds[i].column)));
    return { composites, rest: left.map((i) => conds[i]), coveredColumns };
}

/** Number of lookups: each composite index counts as one. */
function terms(q: Query): number {
    return q.rest.length + q.composites.length;
}

/** One value for every column of the index and no range: a single key, which has a posting list. */
function isPoint(c: CompositeUse): boolean {
    return c.range === undefined && c.eq.length === c.index.length;
}

function scanComposite(sidecar: SidecarReader, c: CompositeUse, limit: number): Promise<number[]> {
    return sidecar.compositeScan(c.index, c.eq, c.range, limit);
}

/**
 * Lists with at most this many offsets (or the limit, if that is more) are read in full: they take
 * a few KB, and the features they can lead to cost more to read than the list.
 */
const SMALL_SET = 1000;
// Measured with the same local server: from 1000 to 100,000 single queries moved from 46% faster to
// 73% slower (a larger value helped the case where conditions never meet, and hurt queries with a
// small first list), and from 100 to 1000 nothing changed, so 1000 stays.
/** Posting lists read together when intersecting. */
const LIST_BATCH = 4;
/**
 * What reading one candidate feature costs, in bytes of index that could be read instead. It
 * decides when to stop checking features of the shortest list and read the lists in full: after as
 * many candidates as the lists cost.
 *
 * Measured against a local server that adds 10 to 150 ms and limits the rate per request, with the
 * 8 requests that run at once, on 5.4M buildings and 0.86M names: only the case where the
 * conditions never meet is sensitive to it, and 32 KiB makes that case 40% faster than 8 KiB, the
 * same from 64 KiB, with no cost to the other queries. At 128 KiB a query with a selective
 * second condition became 2.7 times slower, since it reads the lists too late.
 */
const CANDIDATE_COST_BYTES = 32768;

/**
 * The posting list of one condition, to be read from its start as a prefix, which is the features
 * that come first in the file. Chosen to start from when no condition has a small list.
 */
export interface Driver {
    cursor: ListCursor;
    /** Bytes of the posting lists of all conditions that have one. */
    listBytes: number;
    /** All conditions' lists read in full and intersected: the answer without checking features. */
    full: () => Promise<number[]>;
}

export interface EvaluatedWhere {
    /**
     * Feature offsets to read, ascending: the features that satisfy the conditions an index served,
     * or a superset of them if `check` is needed. Undefined if there is none or if `driver` is set.
     * If `limit` was given and applied, at most `limit + 1` offsets.
     */
    offsets: number[] | undefined;
    /** Read the offsets from the start of this list, as many as are needed, instead of `offsets`. */
    driver?: Driver;
    /** True if an index narrowed the features: `offsets` or `driver` is set. */
    served: boolean;
    /** Check to run on each fetched feature, for conditions the index only narrows. */
    check: FeatureCheck;
}

/**
 * Ask the sidecar about all conditions, together: the requests of different conditions are
 * independent and are issued at the same time.
 *
 * A `contains` pattern of fewer than 3 characters cannot use a trigram index. It is checked on
 * the fetched features instead, which needs another condition, or a rectangle, to narrow them.
 *
 * With `plan` and several conditions the lists are not all read in full, which for a few common
 * values means megabytes of index. The features are the expensive part, so the conditions with
 * small lists are read, intersected, and the others checked on the features that remain. If every
 * list is long the shortest one is read from its start, in growing parts, and the others are
 * checked on the features. See {@link candidateChunks}.
 */
export async function evaluateWhere(
    sidecar: SidecarReader,
    conds: Condition[],
    limit: number = Number.POSITIVE_INFINITY,
    plan = false,
): Promise<EvaluatedWhere> {
    const query = queryOf(sidecar, conds);
    if (plan && terms(query) > 1 && limit !== Number.POSITIVE_INFINITY) {
        const planned = await planWhere(sidecar, conds, query, limit);
        if (planned) return planned;
    }
    // The limit can be handed to the index only when one condition decides the result: cutting the
    // sets of several conditions before intersecting them would lose matches. A substring that
    // needs checking cannot be cut either, since some of its candidates are not matches.
    const alone = terms(query) === 1;
    const composite = query.composites.map((c) => scanComposite(sidecar, c, alone ? limit : Number.POSITIVE_INFINITY));
    const sets = await Promise.all([
        ...composite,
        ...query.rest.map(async (c) => {
            switch (conditionKind(c)) {
                case 'eq':
                    return sidecar.lookup(c.column, c.eq as KeyValue, alone ? limit : Number.POSITIVE_INFINITY);
                case 'range':
                    return sidecar.range(
                        c.column,
                        { gt: c.gt, gte: c.gte, lt: c.lt, lte: c.lte },
                        alone ? limit : Number.POSITIVE_INFINITY,
                    );
                case 'contains':
                    return sidecar.substring(
                        c.column,
                        c.contains as string,
                        alone && isExactTrigram(c) ? limit : Number.POSITIVE_INFINITY,
                    );
            }
        }),
    ]);
    const served = sets.filter((s): s is number[] => s !== undefined);
    let offsets: number[] | undefined;
    if (served.length > 0) {
        served.sort((a, b) => a.length - b.length);
        offsets = served.reduce((acc, s) => intersect(acc, s));
    }
    // Every substring is checked on the fetched features, also an exact trigram: the check costs
    // nothing extra and removes wrong matches if the sidecar does not belong to the data file.
    const check = featureCheck(
        sidecar,
        conds.filter((c) => conditionKind(c) === 'contains'),
        query.coveredColumns,
    );
    return { offsets, served: offsets !== undefined, check };
}

/** The plan for several conditions with a limit, or undefined if no condition has a list to start from. */
async function planWhere(
    sidecar: SidecarReader,
    conds: Condition[],
    query: Query,
    limit: number,
): Promise<EvaluatedWhere | undefined> {
    const small = Math.max(SMALL_SET, limit);
    // A list or a set for each condition that has one. A range has no list to read from the start,
    // since its offsets are ordered by key; it counts if all of it is small. A pattern that is too
    // short and a long range are only checked.
    const composite = query.composites.map(async (c): Promise<{ cursor?: ListCursor; set?: number[] }> => {
        if (isPoint(c)) return { cursor: await sidecar.compositeEqCursor(c.index, c.eq) };
        // Like a range: its offsets are ordered by key, so it counts if all of it is small.
        const set = await scanComposite(sidecar, c, small);
        return set.length <= small ? { set } : {};
    });
    const probes = await Promise.all([
        ...composite,
        ...query.rest.map(async (c): Promise<{ cursor?: ListCursor; set?: number[] }> => {
            switch (conditionKind(c)) {
                case 'eq':
                    return { cursor: await sidecar.eqCursor(c.column, c.eq as KeyValue) };
                case 'contains': {
                    const cursor = await sidecar.trigramCursor(c.column, c.contains as string);
                    return cursor ? { cursor } : {};
                }
                case 'range': {
                    const set = await sidecar.range(c.column, { gt: c.gt, gte: c.gte, lt: c.lt, lte: c.lte }, small);
                    return set.length <= small ? { set } : {};
                }
            }
        }),
    ]);
    const cursors = probes.flatMap((p) => (p.cursor ? [p.cursor] : [])).sort((a, b) => a.count - b.count);
    const sets = probes.flatMap((p) => (p.set ? [p.set] : []));
    if (cursors.length === 0 && sets.length === 0) return undefined;

    // Every condition is checked on the features that are read: that is what makes it right to
    // leave the lists of some of them unread.
    const check = featureCheck(sidecar, conds, query.coveredColumns);
    let base: number[] | undefined;
    if (sets.length > 0) {
        sets.sort((a, b) => a.length - b.length);
        base = sets.reduce((acc, s) => intersect(acc, s));
    }
    let next = 0;
    if (base === undefined && cursors[0] && cursors[0].count <= small) {
        base = await cursors[0].take(cursors[0].count);
        next = 1;
    }
    if (base === undefined) {
        const driver: Driver = {
            cursor: cursors[0],
            listBytes: cursors.reduce((sum, c) => sum + c.listBytes, 0),
            full: async () => (await evaluateWhere(sidecar, conds)).offsets ?? [],
        };
        return { offsets: undefined, driver, served: true, check };
    }
    // Read a further list only if that costs less than the features it can remove.
    while (next < cursors.length && base.length > 0) {
        const batch: ListCursor[] = [];
        while (
            next < cursors.length &&
            batch.length < LIST_BATCH &&
            cursors[next].listBytes <= base.length * CANDIDATE_COST_BYTES
        ) {
            batch.push(cursors[next++]);
        }
        if (batch.length === 0) break;
        for (const list of await Promise.all(batch.map((c) => c.take(c.count)))) base = intersect(base, list);
    }
    return { offsets: base, served: true, check };
}

/**
 * The offsets to read, as successive ascending parts: the first of about `first` offsets, then
 * parts that double the total, until there are no more. The caller stops asking once it has enough
 * matches, and what is never asked for is never read.
 *
 * With a driver only a prefix of its list is read, as far as is asked for. If that is more than
 * about what reading all the lists would cost, which happens when the conditions together match
 * much less than each does, it switches to reading all the lists in full and continues with the
 * offsets after those already seen: the features before them were all checked, so nothing is lost.
 */
/** How many candidates to check before reading the lists in full instead. */
export function candidateBudget(first: number, listBytes: number): number {
    return Math.max(4 * first, Math.floor(listBytes / CANDIDATE_COST_BYTES));
}

export async function* candidateChunks(ev: EvaluatedWhere, first: number): AsyncGenerator<number[]> {
    const { offsets, driver } = ev;
    if (!driver) {
        if (offsets)
            for (let at = 0, size = first; at < offsets.length; at += size, size *= 2)
                yield offsets.slice(at, at + size);
        return;
    }
    const budget = candidateBudget(first, driver.listBytes);
    let done = 0;
    let last = -1;
    let size = first;
    while (done < driver.cursor.count) {
        if (done >= budget) {
            const rest = (await driver.full()).filter((o) => o > last);
            for (let at = 0, n = size; at < rest.length; at += n, n *= 2) yield rest.slice(at, at + n);
            return;
        }
        const wanted = Math.min(size, driver.cursor.count);
        const prefix = await driver.cursor.take(wanted);
        const part = prefix.slice(done);
        if (part.length > 0) {
            yield part;
            last = part[part.length - 1];
        }
        done = prefix.length;
        size *= 2;
        if (prefix.length < wanted) return;
    }
}
