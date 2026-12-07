import type { Feature } from '../flat-geobuf/feature.js';
import type { IProperties } from '../generic/feature.js';
import { parseProperties } from '../generic/feature.js';
import type { HeaderMeta } from '../header-meta.js';
import { caseFold, caseFoldCodePoints, type KeyValue } from './codec.js';
import type { SidecarReader } from './reader.js';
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

export interface EvaluatedWhere {
    /**
     * Feature offsets that satisfy all conditions an index served, ascending. Undefined if no
     * condition could use an index. If `limit` was given and applied, it holds at most `limit + 1`
     * offsets.
     */
    offsets: number[] | undefined;
    /** Checks to run on each fetched feature, for conditions the index only narrows. */
    checks: ((properties: IProperties) => boolean)[];
}

function containsCheck(c: Condition): (properties: IProperties) => boolean {
    const pattern = c.contains as string;
    if (c.caseSensitive) {
        return (p) => {
            const v = p[c.column];
            return typeof v === 'string' && v.includes(pattern);
        };
    }
    const folded = caseFold(pattern);
    return (p) => {
        const v = p[c.column];
        return typeof v === 'string' && caseFold(v).includes(folded);
    };
}

/**
 * Ask the sidecar about all conditions, together: the requests of different conditions are
 * independent and are issued at the same time.
 *
 * A `contains` pattern of fewer than 3 characters cannot use a trigram index. It is checked on
 * the fetched features instead, which needs another condition, or a rectangle, to narrow them.
 */
export async function evaluateWhere(
    sidecar: SidecarReader,
    conds: Condition[],
    limit: number = Number.POSITIVE_INFINITY,
): Promise<EvaluatedWhere> {
    // The limit can be handed to the index only when one condition decides the result: cutting the
    // sets of several conditions before intersecting them would lose matches. A substring that
    // needs checking cannot be cut either, since some of its candidates are not matches.
    const alone = conds.length === 1;
    const sets = await Promise.all(
        conds.map(async (c) => {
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
    );
    const served = sets.filter((s): s is number[] => s !== undefined);
    let offsets: number[] | undefined;
    if (served.length > 0) {
        served.sort((a, b) => a.length - b.length);
        offsets = served.reduce((acc, s) => intersect(acc, s));
    }
    const checks = conds.filter((c) => conditionKind(c) === 'contains').map(containsCheck);
    return { offsets, checks };
}

/** True if the feature passes every check. */
export function passes(
    checks: ((properties: IProperties) => boolean)[],
    feature: Feature,
    header: HeaderMeta,
): boolean {
    if (checks.length === 0) return true;
    const properties = parseProperties(feature, header.columns);
    return checks.every((check) => check(properties));
}
