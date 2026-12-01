import { test, expect } from 'bun:test';
import protobuf from 'protobufjs';
import { dlopen, ptr } from 'bun:ffi';
import { resolve } from 'node:path';
import { decode } from '../server/decode.ts';
import { subscribe } from '../server/zmq.ts';
import { mergeTraces, mergeMetrics } from '../src/state.ts';

// Independent OTLP wire fixtures: field tags are written explicitly, not
// generated from the decoder's schema, so incorrect projection tags fail.
const nested = (tag: number, child: Uint8Array) => protobuf.Writer.create().uint32(tag).bytes(child).finish();
const text = (tag: number, value: string) => protobuf.Writer.create().uint32(tag).string(value).finish();
const join = (...parts: Uint8Array[]) => Buffer.concat(parts.map(p => Buffer.from(p)));
const resource = nested(10, join(text(10, 'service.name'), nested(18, text(10, 'wire-test'))));
const start = '1700000000000000000';
function fixtures() {
  const span = join(
    nested(10, Buffer.alloc(16, 1)), nested(18, Buffer.alloc(8, 2)), text(42, 'wire.span'),
    protobuf.Writer.create().uint32(57).fixed64(start).uint32(65).fixed64('1700000000010000000').finish(),
    nested(122, protobuf.Writer.create().uint32(24).int32(2).finish()),
  );
  const record = join(
    protobuf.Writer.create().uint32(9).fixed64(start).uint32(16).int32(9).finish(),
    nested(42, text(10, 'wire log')),
  );
  const point = protobuf.Writer.create().uint32(25).fixed64(start)
    .uint32(49).sfixed64('9007199254740993').finish();
  const metric = join(text(10, 'wire.count'), nested(58, nested(10, point)));
  return {
    traces: nested(10, join(nested(10, resource), nested(18, nested(18, span)))),
    logs: nested(10, join(nested(10, resource), nested(18, nested(18, record)))),
    metrics: nested(10, join(nested(10, resource), nested(18, nested(18, metric)))),
  };
}

test('decodes real OTLP field tags, IDs, timestamps, statuses, logs and 64-bit metrics', () => {
  const wire = fixtures();
  const span = decode('otlp.traces', wire.traces).data[0];
  expect(span).toMatchObject({ traceId: '01'.repeat(16), id: '02'.repeat(8), service: 'wire-test', name: 'wire.span', start: 1700000000000, duration: 10, outcome: 'error' });
  expect(decode('otlp.logs', wire.logs).data[0]).toMatchObject({ service: 'wire-test', msg: 'wire log', severity: 9 });
  expect(decode('otlp.metrics', wire.metrics).data[0]).toMatchObject({ service: 'wire-test', name: 'wire.count', kind: 'sum', value: '9007199254740993' });
  expect(decode('otlp.unknown', Buffer.alloc(0))).toBeNull();
  expect(() => decode('otlp.traces', Buffer.from([255]))).toThrow();
});

test('merges partial and duplicate traces across services with bounded retention', () => {
  const span = (traceId: string, id: string, start: number, service = 'a') => ({
    traceId, id, parentId: '', name: 'fixture.span', scope: 'test', start, service,
    duration: 10, outcome: 'unset' as const, attributes: {},
  });
  let traces = mergeTraces([], [span('t', 'child', 20)]);
  traces = mergeTraces(traces, [span('t', 'parent', 0, 'b'), span('t', 'child', 20)]);
  expect(traces[0].spans.map(s => s.id)).toEqual(['parent', 'child']);
  expect(traces[0]).toMatchObject({ start: 0, end: 30, service: 'b' });
  const many = Array.from({ length: 1001 }, (_, i) => span('t', String(i), i));
  expect(mergeTraces([], many)[0].spans).toHaveLength(1000);
  expect(mergeTraces([], Array.from({ length: 201 }, (_, i) => span(String(i), 's', i)))).toHaveLength(200);
  let order = mergeTraces([], [span('oldest', 's', 0), span('newer', 's', 1)]);
  order = mergeTraces(order, [span('newest', 's', 2)]);
  expect(order.map(t => t.id)).toEqual(['newest', 'newer', 'oldest']);
});

test('metric series update latest values without adding cumulative totals', () => {
  expect(mergeMetrics([{ id: 'x', value: 5 }], [{ id: 'x', value: 7 }])).toEqual([{ id: 'x', value: 7 }]);
  expect(mergeMetrics([], Array.from({ length: 201 }, (_, i) => ({ id: String(i), value: i })))).toHaveLength(200);
});

// Test-only PUSH socket; keep all buffers alive until synchronous send returns.
function push(endpoint: string) {
  const path = process.env.LIBZMQ_PATH || (process.platform === 'darwin' ? '/opt/homebrew/lib/libzmq.dylib' : 'libzmq.so.5');
  const library = dlopen(path, {
    zmq_ctx_new: { args: [], returns: 'ptr' }, zmq_ctx_term: { args: ['ptr'], returns: 'int' },
    zmq_socket: { args: ['ptr', 'int'], returns: 'ptr' }, zmq_close: { args: ['ptr'], returns: 'int' },
    zmq_connect: { args: ['ptr', 'ptr'], returns: 'int' },
    zmq_send: { args: ['ptr', 'ptr', 'usize', 'int'], returns: 'int' },
    zmq_setsockopt: { args: ['ptr', 'int', 'ptr', 'usize'], returns: 'int' },
  });
  const z = library.symbols;
  const context = z.zmq_ctx_new();
  const socket = z.zmq_socket(context, 8);
  const linger = new Int32Array([0]);
  expect(z.zmq_setsockopt(socket, 17, ptr(linger), linger.byteLength)).toBe(0);
  const address = Buffer.from(`${endpoint}\0`);
  expect(z.zmq_connect(socket, ptr(address))).toBe(0);
  return {
    send(topic: string, payload: Uint8Array) {
      const bytes = Buffer.from(topic);
      expect(z.zmq_send(socket, ptr(bytes), bytes.length, 3)).toBe(bytes.length);
      expect(z.zmq_send(socket, ptr(payload), payload.length, 1)).toBe(payload.length);
    },
    close() { z.zmq_close(socket); z.zmq_ctx_term(context); library.close(); },
  };
}

test('standalone Bun SUB receives all signals from supervised Rust relay, reconnects after restart', async () => {
  // Ask the OS for unused endpoints, rather than reserving fixed test ports.
  const freeEndpoint = () => {
    const server = Bun.serve({ hostname: '127.0.0.1', port: 0, fetch: () => new Response() });
    const endpoint = `tcp://127.0.0.1:${server.port}`;
    server.stop(true);
    return endpoint;
  };
  const ingest = freeEndpoint();
  const publish = freeEndpoint();
  const binary = process.env.RELAY_BIN || resolve(import.meta.dir, '../../../target/debug/spec-ai-otel-relay');
  const startRelay = () => Bun.spawn([binary, '--ingest', ingest, '--publish', publish, '--heartbeat-ms', '50'], {
    stdin: 'pipe', stdout: 'pipe', stderr: 'ignore', env: { ...process.env, SPEC_AI_SIDECAR: '1' },
  });
  let relay = startRelay();
  const wire = fixtures();
  let resolveHeartbeat: () => void;
  let heartbeat = new Promise<void>(resolve => { resolveHeartbeat = resolve; });
  let resolveSignals: () => void;
  const received = new Set<string>();
  const signals = new Promise<void>(resolve => { resolveSignals = resolve; });
  const subscriber = subscribe(publish, (topic, payload) => {
    const event = decode(topic, payload);
    if (!event) return;
    if (event.kind === 'heartbeat') resolveHeartbeat();
    else if (event.kind === 'traces' || event.kind === 'logs' || event.kind === 'metrics') {
      expect(event.data[0].service).toBe('wire-test');
      received.add(event.kind);
      if (received.size === 3) resolveSignals();
    }
  });
  let producer: ReturnType<typeof push> | null = null;
  try {
    await Promise.race([heartbeat, Bun.sleep(3000).then(() => { throw new Error('no relay heartbeat'); })]);
    producer = push(ingest);
    for (const [signal, payload] of Object.entries(wire)) producer.send(`otlp.${signal}`, payload);
    await Promise.race([signals, Bun.sleep(3000).then(() => { throw new Error('missing signal'); })]);
    expect([...received].sort()).toEqual(['logs', 'metrics', 'traces']);
    producer.close();
    producer = null;
    relay.stdin.end();
    expect(await relay.exited).toBe(0);
    // The same Bun socket must reconnect, with no application restart.
    heartbeat = new Promise<void>(resolve => { resolveHeartbeat = resolve; });
    relay = startRelay();
    await Promise.race([heartbeat, Bun.sleep(3000).then(() => { throw new Error('no heartbeat after restart'); })]);
  } finally {
    producer?.close();
    subscriber.close();
    relay.stdin.end();
    await relay.exited;
  }
}, 10000);
