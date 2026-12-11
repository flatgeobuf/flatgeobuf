import { statSync } from 'node:fs';
import { createServer, type Server } from 'node:http';
import type { AddressInfo } from 'node:net';
import sirv from 'sirv';
import { afterAll, beforeAll, describe, expect, it } from 'vitest';
import { readMetadata } from './generic/featurecollection';
import { fromFeature, type IGeoJsonFeature } from './geojson/feature';
import { HttpRangeClient, HttpReader } from './http-reader';

describe('http reader', () => {
    let server: Server;
    let port: number;

    beforeAll(() => {
        const serve = sirv('.', { dev: true, single: false });
        const smallFileSize = statSync('test/data/mp_overlapping.fgb').size;
        server = createServer((req, res) => {
            if (req.url === '/strict.fgb') {
                const end = Number(req.headers.range?.split('-')[1]);
                if (end >= smallFileSize) {
                    res.writeHead(416).end();
                    return;
                }
                req.url = '/test/data/mp_overlapping.fgb';
            }
            serve(req, res);
        });
        return new Promise<void>((resolve) => {
            server.listen(0, () => {
                port = (server.address() as AddressInfo).port;
                resolve();
            });
        });
    });

    afterAll(() => new Promise<void>((resolve) => server?.close(() => resolve())));

    it.each([
        { file: 'poly00.fgb', descriptionLength: 0 },
        { file: 'large_header.fgb', descriptionLength: 30000 },
    ])('reads the whole header of $file', async ({ file, descriptionLength }) => {
        const header = await readMetadata(`http://localhost:${port}/test/data/${file}`);
        expect(header.featuresCount).toBe(10);
        expect(header.description?.length ?? 0).toBe(descriptionLength);
    });

    it('reads a small indexed file when the server rejects a range past EOF', async () => {
        const url = `http://localhost:${port}/strict.fgb`;
        expect((await readMetadata(url)).featuresCount).toBe(2);
        const reader = await HttpReader.open(url, false);
        const features = [];
        for await (const feature of reader.selectBbox({ minX: -1e9, minY: -1e9, maxX: 1e9, maxY: 1e9 })) {
            features.push(feature.id);
        }
        expect(features.sort()).toEqual([0, 1]);
    });

    it('prefetches the top of the index when the header needs a second request', async () => {
        const client = new HttpRangeClient(`http://localhost:${port}/test/data/large_header.fgb`, false);
        const reader = await HttpReader.openSource(client);
        let features = 0;
        for await (const _ of reader.selectBbox({ minX: -1e9, minY: -1e9, maxX: 1e9, maxY: 1e9 })) features++;
        expect(features).toBe(10);
        // Two requests for the header and index, two for the features.
        expect(client.requestsEverMade).toBe(4);
    });

    it('fetches a subset of data based on bounding box', async () => {
        const testUrl = `http://localhost:${port}/test/data/UScounties.fgb`;
        const rect = {
            minX: -106.88,
            minY: 36.75,
            maxX: -101.11,
            maxY: 41.24,
        };
        const reader = await HttpReader.open(testUrl, false);

        const features: IGeoJsonFeature[] = [];
        for await (const feature of reader.selectBbox(rect)) {
            features.push(fromFeature(feature.id, feature.feature, reader.header));
        }
        expect(features.length).toBe(86);
        const actual = features.map((f) => `${f.properties?.NAME}, ${f.properties?.STATE}`);
        const expected = ['Texas, OK', 'Cimarron, OK', 'Taos, NM', 'Colfax, NM'];
        expect(actual).toEqual(expect.arrayContaining(expected));
    });

    it('can fetch the final feature', async () => {
        const testUrl = `http://localhost:${port}/test/data/countries.fgb`;
        const rect = {
            minX: -61.2,
            minY: -51.85,
            maxX: -60.0,
            maxY: -51.25,
        };
        const reader = await HttpReader.open(testUrl, true);
        expect(179).toBe(reader.header.featuresCount);

        let featureCount = 0;
        // eslint-disable-next-line @typescript-eslint/no-unused-vars
        for await (const _feature of reader.selectBbox(rect)) {
            featureCount++;
        }
        expect(featureCount).toBe(2);
    });
});
