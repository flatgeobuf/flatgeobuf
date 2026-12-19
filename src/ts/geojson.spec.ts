import { readFileSync } from 'node:fs';
import type {
    FeatureCollection as GeoJsonFeatureCollection,
    LineString,
    MultiLineString,
    MultiPoint,
    MultiPolygon,
    Point,
    Polygon,
    Position,
} from 'geojson';
import GeometryFactory from 'jsts/org/locationtech/jts/geom/GeometryFactory.js';
import GeoJSONWriter from 'jsts/org/locationtech/jts/io/GeoJSONWriter.js';
import WKTReader from 'jsts/org/locationtech/jts/io/WKTReader.js';
import { describe, expect, it } from 'vitest';
import type { IFeature } from './generic/feature.js';
import { serialize as serializeGeneric } from './generic/featurecollection.js';
import type { IGeoJsonFeature } from './geojson/feature.js';
import { deserialize, serialize } from './geojson.js';
import type { HeaderMeta } from './header-meta.js';
import type { Rect } from './packedrtree.js';
import { arrayToStream, takeAsync } from './streams/utils.js';

function makeXYMFeature(type: string, flatCoordinates: number[], ends?: number[]): IFeature {
    const geometry = {
        getFlatCoordinates: () => flatCoordinates,
        getLayout: () => 'XYM' as const,
        getType: () => type,
        ...(ends ? { getEnds: () => ends } : {}),
    };
    return {
        getGeometry: () => geometry,
        getProperties: () => ({}),
    };
}

function makeFeatureCollection(
    wkt: string,
    properties?: Record<string, string | number | boolean | object | Uint8Array | undefined>,
) {
    return makeFeatureCollectionFromArray([wkt], properties);
}

function makeFeatureCollectionFromArray(
    wkts: string[],
    properties?: Record<string, string | number | boolean | object | Uint8Array | undefined>,
) {
    const reader = new WKTReader(new GeometryFactory());
    const writer = new GeoJSONWriter();
    const geometries = wkts.map((wkt) => writer.write(reader.read(wkt)));
    const features = geometries.map(
        (geometry, index) =>
            ({
                type: 'Feature',
                id: index,
                geometry,
                properties: {},
            }) as IGeoJsonFeature,
    );
    if (properties) for (const f of features) f.properties = properties;
    return {
        type: 'FeatureCollection',
        features,
    } as GeoJsonFeatureCollection;
}

describe('geojson module', () => {
    it('writes an indexed collection that can be filtered by bounding box', async () => {
        const collection = makeFeatureCollectionFromArray(
            Array.from({ length: 289 }, (_, i) => `POINT(${i % 17} ${Math.floor(i / 17)})`),
        );
        collection.features.forEach((f, i) => {
            f.properties = { value: i };
        });
        const bytes = serialize(collection, { spatialIndex: true, crsCode: 4326 });
        let header: HeaderMeta | undefined;
        const all = await takeAsync(
            deserialize(bytes, {
                headerMetaFn: (h) => {
                    header = h;
                },
            }),
        );
        expect(all).toHaveLength(289);
        expect(all[0].properties?.value).toBe(16);
        expect(all[288].properties?.value).toBe(0);
        expect(header?.indexNodeSize).toBe(16);
        expect(header?.crs?.code).toBe(4326);
        expect(Array.from(header?.envelope ?? [])).toEqual([0, 0, 16, 16]);
        const rect = { minX: 15, minY: 15, maxX: 16, maxY: 16 };
        const hits = await takeAsync(deserialize(bytes, { rect }));
        expect(hits.map((f) => f.properties?.value).sort()).toEqual([270, 271, 287, 288]);
        expect(collection.features[0].properties?.value).toBe(0);
    });

    it('indexes the full extent of nested parts and a single-feature tree', async () => {
        const collection = makeFeatureCollection('MULTIPOLYGON (((0 0, 1 0, 0 1, 0 0)), ((8 8, 9 8, 8 9, 8 8)))');
        collection.features[0].geometry = {
            type: 'GeometryCollection',
            geometries: [{ type: 'GeometryCollection', geometries: [collection.features[0].geometry] }],
        };
        const bytes = serialize(collection, { spatialIndex: true });
        const inside = { minX: 9, maxX: 9, minY: 8, maxY: 8 };
        const outside = { minX: 10, maxX: 10, minY: 8, maxY: 8 };
        expect(await takeAsync(deserialize(bytes, { rect: inside }))).toEqual(collection.features);
        expect(await takeAsync(deserialize(bytes, { rect: outside }))).toEqual([]);
    });

    it('keeps numeric CRS calls compatible and handles an empty collection', async () => {
        const collection = makeFeatureCollection('POINT(1 1)');
        expect(serialize(collection, 4326)).toEqual(serialize(collection, { crsCode: 4326 }));
        expect(serialize(collection)).toEqual(serialize(collection, { spatialIndex: false }));
        collection.features = [];
        const empty = serialize(collection, { spatialIndex: true });
        let header: HeaderMeta | undefined;
        expect(
            await takeAsync(
                deserialize(empty, {
                    headerMetaFn: (h) => {
                        header = h;
                    },
                }),
            ),
        ).toEqual([]);
        expect(header?.indexNodeSize).toBe(0);
        expect(header?.envelope).toBeNull();
    });

    it('rejects geometry without a finite extent when indexing', () => {
        const collection = makeFeatureCollection('POINT(1 1)');
        collection.features[0].geometry = { type: 'LineString', coordinates: [] };
        expect(() => serialize(collection, { spatialIndex: true })).toThrow('finite XY extent');
        collection.features[0].geometry = { type: 'Point', coordinates: [1, Number.NaN] };
        expect(() => serialize(collection, { spatialIndex: true })).toThrow('finite XY extent');
    });

    describe('Geometry roundtrips', () => {
        it('Point', async () => {
            const expected = makeFeatureCollection('POINT(1.2 -2.1)');
            const s = serialize(expected);
            const actual = await takeAsync<IGeoJsonFeature>(deserialize(s));
            expect(actual).to.deep.equal(expected.features);
        });

        it('Point 3D', async () => {
            const expected = makeFeatureCollection('POINT Z(1.2 -2.1 10)');
            const s = serialize(expected);
            const actual = await takeAsync<IGeoJsonFeature>(deserialize(s));
            expect(actual).to.deep.equal(expected.features);
        });

        it('XYM geometries from FlatGeobuf', async () => {
            const features: IFeature[] = [
                makeXYMFeature('Point', [117, 36.6, 10.5]),
                makeXYMFeature('LineString', [117, 36.6, 10.5, 118, 37.6, 11.5]),
                makeXYMFeature(
                    'Polygon',
                    [
                        117, 36.6, 10.5, 118, 36.6, 11.5, 118, 37.6, 12.5, 117, 36.6, 10.5, 117.2, 36.8, 20.5, 117.5,
                        36.8, 21.5, 117.2, 36.8, 20.5,
                    ],
                    [12, 21],
                ),
            ];
            const actual = await takeAsync<IGeoJsonFeature>(deserialize(serializeGeneric(features)));

            expect(actual.map((feature) => feature.geometry)).to.deep.equal([
                { type: 'Point', coordinates: [117, 36.6, null, 10.5] },
                {
                    type: 'LineString',
                    coordinates: [
                        [117, 36.6, null, 10.5],
                        [118, 37.6, null, 11.5],
                    ],
                },
                {
                    type: 'Polygon',
                    coordinates: [
                        [
                            [117, 36.6, null, 10.5],
                            [118, 36.6, null, 11.5],
                            [118, 37.6, null, 12.5],
                            [117, 36.6, null, 10.5],
                        ],
                        [
                            [117.2, 36.8, null, 20.5],
                            [117.5, 36.8, null, 21.5],
                            [117.2, 36.8, null, 20.5],
                        ],
                    ],
                },
            ]);
        });

        it('XYZM coordinates', async () => {
            const expected: GeoJsonFeatureCollection = {
                type: 'FeatureCollection',
                features: [
                    {
                        type: 'Feature',
                        id: 0,
                        geometry: {
                            type: 'Point',
                            coordinates: [1.2, -2.1, 5, 12.8],
                        },
                        properties: {},
                    },
                    {
                        type: 'Feature',
                        id: 1,
                        geometry: {
                            type: 'LineString',
                            coordinates: [
                                [1.2, -2.1, 5, 12.8],
                                [2.4, -4.8, 6, 13.8],
                            ],
                        },
                        properties: {},
                    },
                ],
            };
            const actual = await takeAsync<IGeoJsonFeature>(deserialize(serialize(expected)));

            expect(actual).to.deep.equal(expected.features);
        });

        it('Point via stream', async () => {
            const expected = makeFeatureCollection('POINT(1.2 -2.1)');
            const s = serialize(expected);
            const stream = arrayToStream(s);
            const actual = await takeAsync<IGeoJsonFeature>(deserialize(stream));
            expect(actual).to.deep.equal(expected.features);
        });

        it('Points', async () => {
            const expected = makeFeatureCollectionFromArray(['POINT(1.2 -2.1)', 'POINT(2.4 -4.8)']);
            const actual = await takeAsync<IGeoJsonFeature>(deserialize(serialize(expected)));
            expect(actual).to.deep.equal(expected.features);
        });

        it('MultiPoint', async () => {
            const expected = makeFeatureCollection('MULTIPOINT(10 40, 40 30, 20 20, 30 10)');
            const actual = await takeAsync<IGeoJsonFeature>(deserialize(serialize(expected)));
            expect(actual).to.deep.equal(expected.features);
        });

        it('LineString', async () => {
            const expected = makeFeatureCollection('LINESTRING(1.2 -2.1, 2.4 -4.8)');
            const actual = await takeAsync<IGeoJsonFeature>(deserialize(serialize(expected)));
            expect(actual).to.deep.equal(expected.features);
        });

        it('LineString 3D', async () => {
            const expected = makeFeatureCollection('LINESTRING Z(1.2 -2.1 1.1, 2.4 -4.8 1.2)');
            const actual = await takeAsync<IGeoJsonFeature>(deserialize(serialize(expected)));
            expect(actual).to.deep.equal(expected.features);
        });

        it('MultiLineString', async () => {
            const expected = makeFeatureCollection(`MULTILINESTRING((10 10, 20 20, 10 40),
 (40 40, 30 30, 40 20, 30 10), (50 50, 60 60, 50 90))`);
            const actual = await takeAsync<IGeoJsonFeature>(deserialize(serialize(expected)));
            expect(actual).to.deep.equal(expected.features);
        });

        it('MultiLineStringSinglePart', async () => {
            const expected = makeFeatureCollection('MULTILINESTRING((1.2 -2.1, 2.4 -4.8))');
            const actual = await takeAsync<IGeoJsonFeature>(deserialize(serialize(expected)));
            expect(actual).to.deep.equal(expected.features);
        });

        it('Polygon', async () => {
            const expected = makeFeatureCollection('POLYGON ((30 10, 40 40, 20 40, 10 20, 30 10))');
            const actual = await takeAsync<IGeoJsonFeature>(deserialize(serialize(expected)));
            expect(actual).to.deep.equal(expected.features);
        });

        it('Polygon via stream', async () => {
            const expected = makeFeatureCollection('POLYGON ((30 10, 40 40, 20 40, 10 20, 30 10))');
            const s = serialize(expected);
            const stream = arrayToStream(s);
            const actual = await takeAsync<IGeoJsonFeature>(deserialize(stream));
            expect(actual).to.deep.equal(expected.features);
        });

        it('PolygonWithHole', async () => {
            const expected = makeFeatureCollection(`POLYGON ((35 10, 45 45, 15 40, 10 20, 35 10),
 (20 30, 35 35, 30 20, 20 30))`);
            const actual = await takeAsync<IGeoJsonFeature>(deserialize(serialize(expected)));
            expect(actual).to.deep.equal(expected.features);
        });

        it('PolygonWithHole 3D', async () => {
            const expected = makeFeatureCollection(`POLYGON Z((35 10 3, 45 45 4, 15 40 5, 10 20 6, 35 10 7),
 (20 30 3, 35 35 4, 30 20 5, 20 30 6))`);
            const actual = await takeAsync<IGeoJsonFeature>(deserialize(serialize(expected)));
            expect(actual).to.deep.equal(expected.features);
        });

        it('MultiPolygon', async () => {
            const expected = makeFeatureCollection(`MULTIPOLYGON (((30 20, 45 40, 10 40, 30 20)),
 ((15 5, 40 10, 10 20, 5 10, 15 5)))`);
            const actual = await takeAsync<IGeoJsonFeature>(deserialize(serialize(expected)));
            expect(actual).to.deep.equal(expected.features);
        });

        it('MultiPolygonWithHole', async () => {
            const expected = makeFeatureCollection(`MULTIPOLYGON (((40 40, 20 45, 45 30, 40 40)),
 ((20 35, 10 30, 10 10, 30 5, 45 20, 20 35), (30 20, 20 15, 20 25, 30 20)))`);
            const actual = await takeAsync<IGeoJsonFeature>(deserialize(serialize(expected)));
            // NOTE: 28 flat coords, ends = [4, 10, 14], endss = [1, 2]
            expect(actual).to.deep.equal(expected.features);
        });

        it('MultiPolygonSinglePart', async () => {
            const expected = makeFeatureCollection('MULTIPOLYGON (((30 20, 45 40, 10 40, 30 20)))');
            const actual = await takeAsync<IGeoJsonFeature>(deserialize(serialize(expected)));
            expect(actual).to.deep.equal(expected.features);
        });

        it('MultiPolygonSinglePartWithHole', async () => {
            const expected = makeFeatureCollection(`MULTIPOLYGON (((35 10, 45 45, 15 40, 10 20, 35 10),
 (20 30, 35 35, 30 20, 20 30))))`);
            const actual = await takeAsync<IGeoJsonFeature>(deserialize(serialize(expected)));
            // NOTE: 18 flat coords, ends = [5, 9], endss = null
            expect(actual).to.deep.equal(expected.features);
        });

        it('GeometryCollection', async () => {
            const expected = makeFeatureCollection('GEOMETRYCOLLECTION(POINT(4 6),LINESTRING(4 6,7 10))');
            const actual = await takeAsync<IGeoJsonFeature>(deserialize(serialize(expected)));
            expect(actual).to.deep.equal(expected.features);
        });

        it('GeometryCollection 3D', async () => {
            const expected = makeFeatureCollection('GEOMETRYCOLLECTION Z(POINT Z(4 6 3),LINESTRING Z(4 6 4,7 10 5))');
            const actual = await takeAsync<IGeoJsonFeature>(deserialize(serialize(expected)));
            expect(actual).to.deep.equal(expected.features);
        });

        it('Bahamas', async () => {
            const expected: GeoJsonFeatureCollection = {
                type: 'FeatureCollection',
                features: [
                    {
                        type: 'Feature',
                        id: 0,
                        properties: { name: 'The Bahamas' },
                        geometry: {
                            type: 'MultiPolygon',
                            coordinates: [
                                [
                                    [
                                        [-77.53466, 23.75975],
                                        [-77.78, 23.71],
                                        [-78.03405, 24.28615],
                                        [-78.40848, 24.57564],
                                        [-78.19087, 25.2103],
                                        [-77.89, 25.17],
                                        [-77.54, 24.34],
                                        [-77.53466, 23.75975],
                                    ],
                                ],
                                [
                                    [
                                        [-77.82, 26.58],
                                        [-78.91, 26.42],
                                        [-78.98, 26.79],
                                        [-78.51, 26.87],
                                        [-77.85, 26.84],
                                        [-77.82, 26.58],
                                    ],
                                ],
                                [
                                    [
                                        [-77, 26.59],
                                        [-77.17255, 25.87918],
                                        [-77.35641, 26.00735],
                                        [-77.34, 26.53],
                                        [-77.78802, 26.92516],
                                        [-77.79, 27.04],
                                        [-77, 26.59],
                                    ],
                                ],
                            ],
                        },
                    },
                ],
            };
            const actual = await takeAsync<IGeoJsonFeature>(deserialize(serialize(expected)));
            expect(actual).to.deep.equal(expected.features);
        });

        it('Heterogeneous geometries', async () => {
            const expected = makeFeatureCollectionFromArray([
                'POINT(1.2 -2.1)',
                'LINESTRING(1.2 -2.1, 2.4 -4.8)',
                'MULTIPOLYGON (((30 20, 45 40, 10 40, 30 20)))',
            ]);
            const actual = await takeAsync<IGeoJsonFeature>(deserialize(serialize(expected)));
            expect(actual).to.deep.equal(expected.features);
        });

        it('Long feature properties', async () => {
            const expected: GeoJsonFeatureCollection = {
                type: 'FeatureCollection',
                features: [
                    {
                        type: 'Feature',
                        id: 0,
                        properties: {
                            veryLong1: Array(1024 * 10)
                                .fill('X')
                                .join(''),
                            veryLong2: Array(1024 * 10)
                                .fill('Y')
                                .join(''),
                            veryLong3: Array(1024 * 10)
                                .fill('Z')
                                .join(''),
                        },
                        geometry: {
                            type: 'Point',
                            coordinates: [-77.53466, 23.75975],
                        },
                    },
                ],
            };
            const actual = await takeAsync<IGeoJsonFeature>(deserialize(serialize(expected)));
            expect(actual).to.deep.equal(expected.features);
        });
    });

    describe('Attribute roundtrips', () => {
        it('Number', async () => {
            const expected = makeFeatureCollection('POINT(1 1)', {
                test: 1,
            });
            const actual = await takeAsync<IGeoJsonFeature>(deserialize(serialize(expected)));
            expect(actual).to.deep.equal(expected.features);
        });

        it('Number with decimals', async () => {
            const expected = makeFeatureCollection('POINT(1 1)', {
                test: 1.1,
            });
            const actual = await takeAsync<IGeoJsonFeature>(deserialize(serialize(expected)));
            expect(actual).to.deep.equal(expected.features);
        });

        it('NumberTwoAttribs', async () => {
            const expected = makeFeatureCollection('POINT(1 1)', {
                test1: 1,
                test2: 1,
            });
            const actual = await takeAsync<IGeoJsonFeature>(deserialize(serialize(expected)));
            expect(actual).to.deep.equal(expected.features);
        });

        it('NumberWithDecimal', async () => {
            const expected = makeFeatureCollection('POINT(1 1)', {
                test: 1.1,
            });
            const actual = await takeAsync<IGeoJsonFeature>(deserialize(serialize(expected)));
            expect(actual).to.deep.equal(expected.features);
        });

        it('Boolean', async () => {
            const expected = makeFeatureCollection('POINT(1 1)', {
                test: true,
            });
            const actual = await takeAsync<IGeoJsonFeature>(deserialize(serialize(expected)));
            expect(actual).to.deep.equal(expected.features);
        });

        it('String', async () => {
            const expected = makeFeatureCollection('POINT(1 1)', {
                test: 'test',
            });
            const actual = await takeAsync<IGeoJsonFeature>(deserialize(serialize(expected)));
            expect(actual).to.deep.equal(expected.features);
        });

        it('Mixed', async () => {
            const expected = makeFeatureCollection('POINT(1 1)', {
                test1: 1,
                test2: 1.1,
                test3: 'test',
                test4: true,
            });
            const actual = await takeAsync<IGeoJsonFeature>(deserialize(serialize(expected)));
            expect(actual).to.deep.equal(expected.features);
        });

        it('Json Value', async () => {
            const expected = makeFeatureCollection('POINT(1 1)', {
                test: { hello: 'world' },
            });
            const actual = await takeAsync<IGeoJsonFeature>(deserialize(serialize(expected)));
            expect(actual).to.deep.equal(expected.features);
        });

        it('Json Value Array', async () => {
            const expected = makeFeatureCollection('POINT(1 1)', {
                test: [1, 2, 3, 'four'],
            });
            const actual = await takeAsync<IGeoJsonFeature>(deserialize(serialize(expected)));
            expect(actual).to.deep.equal(expected.features);
        });

        it('Json Value Nested', async () => {
            const expected = makeFeatureCollection('POINT(1 1)', {
                test: { hello: 'world', nested: { a: [1, 2, { b: true }] } },
            });
            const actual = await takeAsync<IGeoJsonFeature>(deserialize(serialize(expected)));
            expect(actual).to.deep.equal(expected.features);
        });

        it('Binary', async () => {
            const expected = makeFeatureCollection('POINT(1 1)', {
                test: new Uint8Array([116, 101, 115, 116]),
            });
            const actual = await takeAsync<IGeoJsonFeature>(deserialize(serialize(expected)));
            expect(actual).to.deep.equal(expected.features);
        });
    });

    describe('Prepared buffers tests', () => {
        it('Should parse countries fgb produced from GDAL byte array', async () => {
            const buffer = readFileSync('./test/data/countries.fgb');
            const bytes = new Uint8Array(buffer);
            let headerMeta: HeaderMeta | undefined;
            const features = await takeAsync<IGeoJsonFeature>(
                deserialize(bytes, { headerMetaFn: (header: HeaderMeta) => (headerMeta = header) }),
            );
            expect(headerMeta?.crs?.code).to.eq(4326);
            expect(features.length).to.eq(179);
            for (const f of features) {
                const g = f.geometry as Point | MultiPoint | LineString | MultiLineString | Polygon | MultiPolygon;
                expect((g.coordinates[0] as Position[]).length).to.be.greaterThan(0);
            }
        });

        it('Should parse countries fgb produced from GDAL stream filter', async () => {
            const r: Rect = { minX: 12, minY: 56, maxX: 12, maxY: 56 };
            const features = await takeAsync<IGeoJsonFeature>(
                deserialize('https://flatgeobuf.septima.dk/countries.fgb', { rect: r }),
            );
            expect(features.length).to.eq(3);
            for (const f of features)
                expect(((f.geometry as Polygon).coordinates[0] as Position[]).length).to.be.greaterThan(0);
        });

        it('Should parse countries fgb produced from GDAL stream no filter', async () => {
            const buffer = readFileSync('./test/data/countries.fgb');
            const bytes = new Uint8Array(buffer);
            const stream = arrayToStream(bytes);
            const features = await takeAsync<IGeoJsonFeature>(deserialize(stream));
            expect(features.length).to.eq(179);
            for (const f of features)
                expect(((f.geometry as Polygon).coordinates[0] as Position[]).length).to.be.greaterThan(0);
        });

        it('Should parse UScounties fgb produced from GDAL', async () => {
            const buffer = readFileSync('./test/data/UScounties.fgb');
            const bytes = new Uint8Array(buffer);
            const features = await takeAsync<IGeoJsonFeature>(deserialize(bytes));
            expect(features.length).to.eq(3221);
            for (const f of features) {
                const g = f.geometry as Point | MultiPoint | LineString | MultiLineString | Polygon | MultiPolygon;
                expect((g.coordinates[0] as number[]).length).to.be.greaterThan(0);
            }
        });

        it('Should parse countries fgb without geometries', async () => {
            const buffer = readFileSync('./test/data/countries_nogeo.fgb');
            const bytes = new Uint8Array(buffer);
            const features = await takeAsync<IGeoJsonFeature>(deserialize(bytes));
            expect(features.length).to.eq(179);
            for (const f of features) expect(f.geometry).toBeNull();
            expect(features[0].properties).toEqual({ id: 'ATA', name: 'Antarctica' });
        });

        it('Should parse heterogeneous fgb produced from Rust impl', async () => {
            const buffer = readFileSync('./test/data/heterogeneous.fgb');
            const bytes = new Uint8Array(buffer);
            const features = await takeAsync<IGeoJsonFeature>(deserialize(bytes));
            const expected = {
                type: 'FeatureCollection',
                features: [
                    {
                        type: 'Feature',
                        id: 0,
                        properties: {},
                        geometry: { type: 'Point', coordinates: [1.2, -2.1] },
                    },
                    {
                        type: 'Feature',
                        id: 1,
                        properties: {},
                        geometry: {
                            type: 'LineString',
                            coordinates: [
                                [1.2, -2.1],
                                [2.4, -4.8],
                            ],
                        },
                    },
                    {
                        type: 'Feature',
                        id: 2,
                        properties: {},
                        geometry: {
                            type: 'MultiPolygon',
                            coordinates: [
                                [
                                    [
                                        [30, 20],
                                        [45, 40],
                                        [10, 40],
                                        [30, 20],
                                    ],
                                ],
                            ],
                        },
                    },
                ],
            };
            expect(features).to.deep.equal(expected.features);
        });
    });

    describe('Spatial filter', () => {
        it('Should filter by rect when using byte array', async () => {
            const buffer = readFileSync('./test/data/UScounties.fgb');
            const bytes = new Uint8Array(buffer);
            const rect: Rect = {
                minX: -106.88,
                minY: 36.75,
                maxX: -101.11,
                maxY: 41.24,
            };
            const features = await takeAsync<IGeoJsonFeature>(deserialize(bytes, { rect }));
            expect(features.length).toBe(86);
            const actual = features.slice(0, 4).map((f) => `${f.properties?.NAME}, ${f.properties?.STATE}`);
            const expected = ['Texas, OK', 'Cimarron, OK', 'Taos, NM', 'Colfax, NM'];
            expect(actual).toEqual(expected);
        });

        it('Should filter overlapping multipoly as expected', async () => {
            const buffer = readFileSync('./test/data/mp_overlapping.fgb');
            const bytes = new Uint8Array(buffer);
            const rect: Rect = {
                minX: 14.9,
                minY: 55.1,
                maxX: 14.9,
                maxY: 55.1,
            };
            const features = await takeAsync<IGeoJsonFeature>(deserialize(bytes, { rect }));
            expect(features.length).toBe(2);
        });

        it.each(['topp_states.fgb', 'empty.fgb'])(
            'Should reject by rect filtering of unindexed dataset %s',
            async (file) => {
                const bytes = new Uint8Array(readFileSync(`./test/data/${file}`));
                const rect: Rect = { minX: 0, minY: 0, maxX: 1, maxY: 1 };
                await expect(takeAsync<IGeoJsonFeature>(deserialize(bytes, { rect }))).rejects.toThrow(
                    'No index found, cannot read features filtered by bbox',
                );
            },
        );
    });
});
