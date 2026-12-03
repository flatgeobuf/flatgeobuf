import { readFileSync } from 'node:fs';
import { describe, expect, it, vi } from 'vitest';
import { deserialize } from './geojson.js';

const rect = { minX: -180, minY: -90, maxX: 180, maxY: 90 };

describe('deserialize cancellation', () => {
    it('stops before yielding another buffered feature', async () => {
        const file = readFileSync('test/data/countries.fgb');
        const controller = new AbortController();
        const features = deserialize(file, { signal: controller.signal });
        expect((await features.next()).done).toBe(false);
        controller.abort();
        await expect(features.next()).rejects.toBe(controller.signal.reason);
    });

    it('cancels a pending read on a supplied stream', async () => {
        const started = Promise.withResolvers<void>();
        const cancel = vi.fn();
        const stream = new ReadableStream({ pull: () => started.resolve(), cancel }, { highWaterMark: 0 });
        const controller = new AbortController();
        const first = deserialize(stream, { signal: controller.signal }).next();
        await started.promise;
        controller.abort(new Error('map moved'));
        expect(cancel).toHaveBeenCalledWith(controller.signal.reason);
        await expect(first).rejects.toBe(controller.signal.reason);
        expect(stream.locked).toBe(false);
    });

    it('preserves the abort reason when reading a partial response fails', async () => {
        const reading = Promise.withResolvers<void>();
        const bytes = Promise.withResolvers<ArrayBuffer>();
        const response = new Response(null, { status: 206, headers: { 'Content-Range': 'bytes 1-9/10' } });
        vi.spyOn(response, 'arrayBuffer').mockImplementation(() => {
            reading.resolve();
            return bytes.promise;
        });
        const fetch = vi.spyOn(globalThis, 'fetch').mockResolvedValue(response);
        const controller = new AbortController();
        try {
            const first = deserialize('map.fgb.zst', { seekableZstd: true, signal: controller.signal }).next();
            await reading.promise;
            controller.abort(new Error('viewport changed'));
            bytes.reject(new DOMException('The operation was aborted.', 'AbortError'));
            await expect(first).rejects.toBe(controller.signal.reason);
        } finally {
            fetch.mockRestore();
        }
    });

    it.each([false, true])(
        'passes cancellation to the pending HTTP request (seekableZstd=%s)',
        async (seekableZstd) => {
            const started = Promise.withResolvers<AbortSignal | null | undefined>();
            const response = Promise.withResolvers<Response>();
            const fetch = vi.spyOn(globalThis, 'fetch').mockImplementation((_url, options) => {
                started.resolve(options?.signal);
                options?.signal?.addEventListener('abort', () => response.reject(options.signal?.reason), {
                    once: true,
                });
                return response.promise;
            });
            const controller = new AbortController();
            const first = deserialize('https://example.org/map.fgb', {
                rect,
                seekableZstd,
                signal: controller.signal,
            }).next();
            try {
                expect(await started.promise).toBe(controller.signal);
                controller.abort();
                await expect(first).rejects.toBe(controller.signal.reason);
            } finally {
                response.resolve(new Response(null, { status: 503 }));
                await first.catch(() => {});
                fetch.mockRestore();
            }
        },
    );
});
