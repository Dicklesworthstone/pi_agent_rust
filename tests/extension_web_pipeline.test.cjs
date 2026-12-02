'use strict';
// Standalone diagnostics: node --test tests/extension_web_pipeline.test.cjs
// Load the actual embedded node:stream and node:stream/promises implementations.
// Node supplies their Buffer/EventEmitter/StringDecoder dependencies and the Web
// streams. These checks do not replace native QuickJS execution or DSR quality.
const assert = require('node:assert/strict');
const { readFileSync } = require('node:fs');
const { join } = require('node:path');
const { test } = require('node:test');
const { setImmediate: turn } = require('node:timers/promises');

const source = readFileSync(join(__dirname, '../src/extensions_js.rs'), 'utf8');

function embeddedModule(name) {
    const marker = '"' + name + '".to_string(),';
    const at = source.indexOf(marker);
    assert.notEqual(at, -1, name + ' module registration must exist');
    assert.equal(source.indexOf(marker, at + marker.length), -1, name + ' registration must be unique');
    const tail = source.slice(at + marker.length);
    const opening = /^\s*compressed_js_literal!\(\s*r(#{0,16})"/.exec(tail);
    assert.ok(opening, name + ' must retain an inspectable embedded JS literal');
    const end = tail.indexOf('"' + opening[1], opening[0].length);
    assert.notEqual(end, -1, name + ' literal must terminate');
    return tail.slice(opening[0].length, end);
}

function moduleUrl(code, name) {
    return 'data:text/javascript;base64,' + Buffer.from(code + '\n//# sourceURL=' + name + '\n').toString('base64');
}

const streamUrl = moduleUrl(embeddedModule('node:stream'), 'pi-embedded-node-stream.mjs');
const promisesSource = embeddedModule('node:stream/promises');
const promisesImport = "from 'node:stream'";
assert.equal(promisesSource.split(promisesImport).length, 2, 'promises must import the tested shim exactly once');
const loaded = Promise.all([
    import(streamUrl),
    // Link only this module's one dependency in memory. No repository source
    // is transformed, and neither pipeline implementation is copied here.
    import(moduleUrl(promisesSource.replace(promisesImport, "from '" + streamUrl + "'"), 'pi-embedded-node-stream-promises.mjs')),
]);

function deferred() {
    let resolve;
    let reject;
    const promise = new Promise((yes, no) => { resolve = yes; reject = no; });
    return { promise, resolve, reject };
}

function readable(values, hooks = {}) {
    let index = 0;
    return new ReadableStream({
        pull(controller) {
            hooks.pull?.();
            if (index < values.length) controller.enqueue(values[index++]);
            else controller.close();
        },
        cancel(reason) { return hooks.cancel?.(reason); },
    }, { highWaterMark: 0 });
}

async function runApi(name, stages) {
    const [streams, promises] = await loaded;
    if (name === 'embedded promises') return streams.promises.pipeline(...stages);
    if (name === 'node:stream/promises') return promises.pipeline(...stages);
    let returned;
    let calls = 0;
    const result = new Promise((resolve, reject) => {
        returned = streams.pipeline(...stages, (error, final) => {
            calls++;
            if (error) reject(error);
            else resolve(final);
        });
    });
    assert.equal(returned, stages.at(-1), 'callback API returns the original final stage');
    const final = await result;
    await turn();
    assert.equal(calls, 1, 'callback completes exactly once');
    return final;
}

for (const name of ['callback', 'embedded promises', 'node:stream/promises']) {
    test(name + ': mixed Node/Web pipelines preserve text and final flush', { timeout: 5000 }, async () => {
        const [streams] = await loaded;
        const seen = [];
        const transform = new TransformStream({
            transform(chunk, controller) {
                assert.equal(typeof chunk, 'string', 'Web writers receive the original string');
                controller.enqueue(chunk.toUpperCase());
            },
            flush(controller) { controller.enqueue('!'); },
        });
        const sink = new streams.Writable({
            write(chunk, _encoding, callback) {
                seen.push(chunk.toString());
                callback();
            },
        });
        const final = await runApi(name, [streams.Readable.from(['a', 'b']), transform, sink]);
        assert.equal(final, sink);
        assert.deepEqual(seen, ['A', 'B', '!']);
        assert.equal(transform.readable.locked, false);
        assert.equal(transform.writable.locked, false);
    });

    test(name + ': Web source and destination retain object and byte-view identity', { timeout: 5000 }, async () => {
        const values = [{ answer: 42 }, new Uint16Array([0x1234]), new DataView(new ArrayBuffer(2)), false, 0, undefined, ''];
        const input = readable(values);
        const seen = [];
        const sink = new WritableStream({ write(chunk) { seen.push(chunk); } });
        assert.equal(await runApi(name, [input, sink]), sink);
        assert.equal(seen.length, values.length);
        for (let index = 0; index < values.length; index++) {
            assert.equal(seen[index], values[index], 'chunk ' + index + ' must not be coerced or copied');
        }
        assert.equal(input.locked, false);
        assert.equal(sink.locked, false);
    });
}

test('Node-only and raw-iterable pipelines keep their existing contracts', { timeout: 5000 }, async () => {
    const [streams] = await loaded;
    for (const input of [streams.Readable.from(['ab', 'cd']), ['ab', 'cd']]) {
        const received = [];
        const sink = new streams.Writable({
            write(chunk, _encoding, callback) { received.push(chunk.toString()); callback(); },
        });
        assert.equal(await streams.promises.pipeline(input, sink), sink);
        assert.deepEqual(received, ['ab', 'cd']);
    }
});

test('Web transforms can be endpoints without acquiring their unused side', { timeout: 5000 }, async () => {
    const [, promises] = await loaded;
    const sourceTransform = new TransformStream();
    const sourceWriter = sourceTransform.writable.getWriter();
    const output = [];
    const sink = new WritableStream({ write(chunk) { output.push(chunk); } });
    const firstRun = promises.pipeline(sourceTransform, sink);
    await sourceWriter.write('upstream-owned');
    await sourceWriter.close();
    await firstRun;
    assert.deepEqual(output, ['upstream-owned']);
    assert.equal(sourceTransform.writable.locked, true, 'external writer ownership remains intact');
    sourceWriter.releaseLock();

    const destinationTransform = new TransformStream();
    const destinationReader = destinationTransform.readable.getReader();
    const collecting = (async () => {
        const values = [];
        for (;;) {
            const next = await destinationReader.read();
            if (next.done) return values;
            values.push(next.value);
        }
    })();
    assert.equal(await promises.pipeline(readable(['downstream-owned']), destinationTransform), destinationTransform);
    assert.deepEqual(await collecting, ['downstream-owned']);
    assert.equal(destinationTransform.readable.locked, true, 'external reader ownership remains intact');
    destinationReader.releaseLock();
    assert.equal(destinationTransform.writable.locked, false);
});

test('a malformed later stage acquires no reader, writer, or iterator', { timeout: 5000 }, async () => {
    const [streams] = await loaded;
    let readers = 0;
    let writers = 0;
    let pulls = 0;
    const input = readable(['unconsumed'], { pull() { pulls++; } });
    const getReader = input.getReader.bind(input);
    input.getReader = (...args) => { readers++; return getReader(...args); };
    const middle = new TransformStream();
    const getWriter = middle.writable.getWriter.bind(middle.writable);
    middle.writable.getWriter = (...args) => { writers++; return getWriter(...args); };
    await assert.rejects(streams.promises.pipeline(input, middle, {}), /stream|writable/i);
    let acquired = 0;
    const iterable = { [Symbol.iterator]() { acquired++; return ['unconsumed'][Symbol.iterator](); } };
    await assert.rejects(streams.promises.pipeline(iterable, middle, {}), /stream|writable/i);
    assert.deepEqual({ readers, writers, pulls, acquired }, { readers: 0, writers: 0, pulls: 0, acquired: 0 });
    assert.equal(input.locked, false);
    assert.equal(middle.readable.locked, false);
    assert.equal(middle.writable.locked, false);
});

test('a locked later writer rejects before acquiring the source', { timeout: 5000 }, async () => {
    const [, promises] = await loaded;
    let readers = 0;
    const input = readable(['unconsumed']);
    const getReader = input.getReader.bind(input);
    input.getReader = (...args) => { readers++; return getReader(...args); };
    const sink = new WritableStream();
    const external = sink.getWriter();
    await assert.rejects(promises.pipeline(input, sink), /lock/i);
    assert.equal(readers, 0);
    assert.equal(input.locked, false);
    assert.equal(sink.locked, true);
    external.releaseLock();
});

test('reusing a Web transform or endpoint rejects before acquiring any port', { timeout: 5000 }, async () => {
    const [, promises] = await loaded;
    const input = readable(['unconsumed']);
    const middle = new TransformStream();
    const sink = new WritableStream();
    await assert.rejects(promises.pipeline(input, middle, middle, sink), /duplicate|reuse|already|same/i);
    await assert.rejects(promises.pipeline(input, { readable: input, writable: sink }, sink), /duplicate|reuse|already|same/i);
    assert.equal(input.locked, false);
    assert.equal(middle.readable.locked, false);
    assert.equal(middle.writable.locked, false);
    assert.equal(sink.locked, false);
});

test('pre-aborted pipelines do not acquire Web ports or a raw iterator', { timeout: 5000 }, async () => {
    const [, promises] = await loaded;
    const controller = new AbortController();
    const reason = new Error('cancelled before admission');
    controller.abort(reason);
    let readers = 0;
    let writers = 0;
    let iterators = 0;
    const input = readable(['unconsumed']);
    const sink = new WritableStream();
    const getReader = input.getReader.bind(input);
    const getWriter = sink.getWriter.bind(sink);
    input.getReader = (...args) => { readers++; return getReader(...args); };
    sink.getWriter = (...args) => { writers++; return getWriter(...args); };
    const iterable = { [Symbol.iterator]() { iterators++; return ['unconsumed'][Symbol.iterator](); } };
    for (const first of [input, iterable]) {
        await assert.rejects(promises.pipeline(first, sink, { signal: controller.signal }), error =>
            error.name === 'AbortError' && error.code === 'ABORT_ERR' && error.cause === reason);
    }
    assert.deepEqual({ readers, writers, iterators }, { readers: 0, writers: 0, iterators: 0 });
    assert.equal(input.locked, false);
    assert.equal(sink.locked, false);
});

test('a blocked Web writer stops an unbounded producer from draining', { timeout: 5000 }, async () => {
    const [, promises] = await loaded;
    const firstWrite = deferred();
    const releaseWrite = deferred();
    let pulls = 0;
    let writes = 0;
    const values = Array.from({ length: 256 }, (_, index) => index);
    const input = readable(values, { pull() { pulls++; } });
    const sink = new WritableStream({
        async write(value) {
            assert.equal(value, writes++);
            if (writes === 1) { firstWrite.resolve(); await releaseWrite.promise; }
        },
    });
    const completion = promises.pipeline(input, sink);
    await firstWrite.promise;
    await turn();
    assert.equal(writes, 1);
    assert.ok(pulls < values.length, 'backpressure must stop producer before full buffering; pulled ' + pulls);
    releaseWrite.resolve();
    await completion;
    assert.equal(writes, values.length);
    assert.equal(input.locked, false);
    assert.equal(sink.locked, false);
});

test('completion waits for asynchronous transform flush and destination close', { timeout: 5000 }, async () => {
    const [, promises] = await loaded;
    const flushing = deferred();
    const flush = deferred();
    const closing = deferred();
    const close = deferred();
    const values = [];
    const transform = new TransformStream({
        transform(value, controller) { controller.enqueue(value); },
        async flush(controller) { flushing.resolve(); await flush.promise; controller.enqueue('tail'); },
    });
    const sink = new WritableStream({
        write(value) { values.push(value); },
        async close() { closing.resolve(); await close.promise; },
    });
    let settled = false;
    const completion = promises.pipeline(readable(['body']), transform, sink).finally(() => { settled = true; });
    await flushing.promise;
    assert.equal(settled, false);
    flush.resolve();
    await closing.promise;
    assert.deepEqual(values, ['body', 'tail']);
    assert.equal(settled, false);
    close.resolve();
    await completion;
    assert.equal(transform.readable.locked, false);
    assert.equal(transform.writable.locked, false);
    assert.equal(sink.locked, false);
});

test('source failure aborts the Web sink and preserves the original failure', { timeout: 5000 }, async () => {
    const [, promises] = await loaded;
    const failure = new Error('source failed after its first chunk');
    let count = 0;
    const input = new ReadableStream({
        pull(controller) {
            if (count++ === 0) controller.enqueue('first');
            else controller.error(failure);
        },
    }, { highWaterMark: 0 });
    const aborts = [];
    const sink = new WritableStream({ abort(reason) { aborts.push(reason); } });
    await assert.rejects(promises.pipeline(input, sink), error => error === failure);
    assert.deepEqual(aborts, [failure]);
    assert.equal(input.locked, false);
    assert.equal(sink.locked, false);
});

test('sink failure cancels an open Web source without replacing the failure', { timeout: 5000 }, async () => {
    const [, promises] = await loaded;
    const failure = new Error('sink refused the first write');
    const cancellations = [];
    const input = new ReadableStream({
        pull(controller) { controller.enqueue('more'); },
        cancel(reason) { cancellations.push(reason); },
    }, { highWaterMark: 0 });
    const sink = new WritableStream({ write() { throw failure; } });
    await assert.rejects(promises.pipeline(input, sink), error => error === failure);
    assert.deepEqual(cancellations, [failure]);
    assert.equal(input.locked, false);
    assert.equal(sink.locked, false);
});

test('null Web chunks fail explicitly instead of ending a successful pipeline', { timeout: 5000 }, async () => {
    const [, promises] = await loaded;
    const values = [];
    const input = readable([null, 'must not silently disappear']);
    const sink = new WritableStream({ write(value) { values.push(value); } });
    await assert.rejects(promises.pipeline(input, sink), /null/i);
    assert.deepEqual(values, []);
    assert.equal(input.locked, false);
    assert.equal(sink.locked, false);
});

test('abort waits for asynchronous source cancellation before releasing locks', { timeout: 5000 }, async () => {
    const [, promises] = await loaded;
    const pulling = deferred();
    const cancelling = deferred();
    const cancel = deferred();
    const controller = new AbortController();
    const reason = new Error('caller stopped waiting');
    let cancelledWith;
    const input = new ReadableStream({
        pull() { pulling.resolve(); return new Promise(() => {}); },
        async cancel(error) { cancelledWith = error; cancelling.resolve(); await cancel.promise; },
    }, { highWaterMark: 0 });
    const sink = new WritableStream();
    let settled = false;
    const completion = promises.pipeline(input, sink, { signal: controller.signal }).finally(() => { settled = true; });
    const rejected = assert.rejects(completion, error => error.name === 'AbortError' && error.cause === reason);
    await pulling.promise;
    controller.abort(reason);
    await cancelling.promise;
    assert.equal(settled, false, 'the pipeline still owns the reader during cancellation');
    assert.equal(input.locked, true);
    assert.equal(cancelledWith.name, 'AbortError');
    cancel.resolve();
    await rejected;
    assert.equal(input.locked, false);
    assert.equal(sink.locked, false);
});

test('late adapter acquisition failure cancels and unlocks an already acquired source', { timeout: 5000 }, async () => {
    const [, promises] = await loaded;
    const failure = new Error('writer acquisition failed');
    const cancellations = [];
    const input = readable(['unconsumed'], { cancel(reason) { cancellations.push(reason); } });
    const sink = new WritableStream();
    sink.getWriter = () => { throw failure; };
    await assert.rejects(promises.pipeline(input, sink), error => error === failure);
    assert.deepEqual(cancellations, [failure]);
    assert.equal(input.locked, false);
    assert.equal(sink.locked, false);
});

for (const [label, value] of [
    ['undefined', undefined],
    ['an object with throwing size getters', Object.defineProperties({ identity: 42 }, {
        byteLength: { get() { throw new Error('byteLength getter must not run'); } },
        length: { get() { throw new Error('length getter must not run'); } },
    })],
]) {
    test('a read completing after pause preserves ' + label, { timeout: 5000 }, async () => {
        const [streams] = await loaded;
        const pulling = deferred();
        const input = new ReadableStream({
            pull(controller) { pulling.resolve(controller); return new Promise(() => {}); },
        }, { highWaterMark: 0 });
        const adapter = streams.Readable.fromWeb(input, { objectMode: true });
        const received = [];
        const sink = new streams.Writable({
            objectMode: true,
            write(chunk, _encoding, callback) { received.push(chunk); callback(); },
        });
        const completion = streams.promises.pipeline(adapter, sink);
        completion.catch(() => {});
        const controller = await pulling.promise;
        adapter.pause();
        controller.enqueue(value);
        controller.close();
        await turn();
        assert.equal(adapter.errored, null, 'paused object values must not be measured or coerced');
        assert.equal(received.length, 0, 'the pending chunk waits for renewed consumer demand');
        adapter.resume();
        await completion;
        assert.equal(received.length, 1);
        assert.equal(received[0], value);
        assert.equal(input.locked, false);
    });
}

test('abort during reader acquisition never acquires the later writer', { timeout: 5000 }, async () => {
    const [, promises] = await loaded;
    const controller = new AbortController();
    const reason = new Error('aborted by source admission');
    const cancellations = [];
    let readers = 0;
    let writers = 0;
    const input = readable(['unconsumed'], { cancel(error) { cancellations.push(error); } });
    const sink = new WritableStream();
    const getReader = input.getReader.bind(input);
    const getWriter = sink.getWriter.bind(sink);
    input.getReader = (...args) => {
        readers++;
        const reader = getReader(...args);
        controller.abort(reason);
        return reader;
    };
    sink.getWriter = (...args) => { writers++; return getWriter(...args); };
    await assert.rejects(promises.pipeline(input, sink, { signal: controller.signal }), error =>
        error.name === 'AbortError' && error.cause === reason);
    assert.equal(readers, 1);
    assert.equal(writers, 0, 'cancelled admission cannot acquire a later Web writer');
    assert.equal(cancellations.length, 1);
    assert.equal(cancellations[0].name, 'AbortError');
    assert.equal(cancellations[0].cause, reason);
    assert.equal(input.locked, false);
    assert.equal(sink.locked, false);
});
