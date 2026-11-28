#!/usr/bin/env node
// Diagnostic only: execute the exact embedded node:http JS and the same cases
// as the QuickJS Rust regression. This is not a DSR or native-runtime test pass.
import { readFileSync } from 'node:fs';
import { createHash } from 'node:crypto';
import { resolve } from 'node:path';

const root = resolve(process.argv[2] || '.');
const catchingEmitter = process.argv.includes('--catching-emitter');
const shim = readFileSync(resolve(root, 'src/http_shim.rs'), 'utf8');
const tests = readFileSync(resolve(root, 'tests/node_http_lifecycle.rs'), 'utf8');
const runtime = readFileSync(resolve(root, 'src/extensions_js.rs'), 'utf8');
function rawConstant(text, name) {
  for (const hashes of ['#', '']) {
    const marker = `const ${name}: &str = r${hashes}"`;
    const start = text.indexOf(marker);
    if (start < 0) continue;
    const from = start + marker.length;
    const end = text.indexOf(`"${hashes};`, from);
    if (end < 0) throw new Error(`Unterminated ${name}`);
    return text.slice(from, end);
  }
  throw new Error(`Missing ${name}`);
}
function stringConstant(text, name) {
  const match = text.match(new RegExp(`const ${name}: &str = "([^"]*)";`));
  if (!match) throw new Error(`Missing ${name}`);
  return match[1];
}
const source = rawConstant(shim, 'NODE_HTTP_JS');
const cases = rawConstant(tests, 'LIFECYCLE_CASES_JS');
// Match the transport and small upload budget used by the Rust regression.
const transportLookup = stringConstant(tests, 'TRANSPORT_LOOKUP');
if (source.split(transportLookup).length !== 2) throw new Error('Transport lookup not found exactly once');
const caseSource = source.replace(transportLookup, stringConstant(tests, 'CASE_TRANSPORT'))
  .replace(stringConstant(tests, 'REQUEST_LIMIT_LOOKUP'), stringConstant(tests, 'CASE_REQUEST_LIMIT'));
globalThis.pi = { http() { throw new Error('Unexpected native hostcall in diagnostic'); } };
const moduleUrl = text => `data:text/javascript;base64,${Buffer.from(text).toString('base64')}`;
// A separate sensitivity check models PiJS's documented catch-and-continue
// EventEmitter behavior. This is not its source or proof of QuickJS execution.
const emitterModel = `
import EventEmitter from 'node:events';
export default class CatchingEmitter extends EventEmitter {
  emit(event, ...args) {
    const listeners = this.rawListeners(event).slice();
    for (const listener of listeners) {
      try { Reflect.apply(listener, this, args); }
      catch (error) { if (event !== 'error') this.emit('error', error); }
    }
    return listeners.length > 0;
  }
}`;
const httpSource = catchingEmitter
  ? caseSource.replace('import EventEmitter from "node:events";', `import EventEmitter from ${JSON.stringify(moduleUrl(emitterModel))};`)
  : caseSource;
if (catchingEmitter && httpSource === caseSource) throw new Error('EventEmitter import not found');
// IncomingMessage uses the PiJS Readable's demand queue. Use that same class
// in the HTTP module and in the caller's instanceof and pipe checks.
const stream = runtime.match(/"node:stream"\.to_string\(\),\s*compressed_js_literal!\(r#"([\s\S]*?)"#\)/);
if (!stream) throw new Error('Embedded node:stream source not found');
const streamUrl = moduleUrl(stream[1].trim());
const http = await import(moduleUrl(httpSource.replace('"node:stream"', JSON.stringify(streamUrl))));
await import(moduleUrl(cases.replace("import('node:stream')", `import(${JSON.stringify(streamUrl)})`)));
globalThis.__pi_base64_decode_native = text => Buffer.from(text, 'base64').toString('latin1');
globalThis.__pi_base64_encode_native = text => Buffer.from(text, 'latin1').toString('base64');
const results = await globalThis.__httpLifecycleCases(http);
console.log(JSON.stringify({
  engine: process.version,
  emitter: catchingEmitter ? 'catch-and-continue model (not native PiJS)' : 'Node.js',
  shimSha256: createHash('sha256').update(source).digest('hex'),
  casesSha256: createHash('sha256').update(cases).digest('hex'),
  passed: results.filter(result => result.passed).length,
  total: results.length,
  results,
}, null, 2));
process.exitCode = results.every(result => result.passed) ? 0 : 1;
