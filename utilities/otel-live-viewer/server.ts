import { createServer } from 'node:http';
import { readFile, stat } from 'node:fs/promises';
import { resolve, extname, sep } from 'node:path';
import { parseArgs } from 'node:util';
import type { ServerResponse } from 'node:http';
import type { ViteDevServer } from 'vite';
import { subscribe } from './server/zmq.ts';
import { decode } from './server/decode.ts';
import type { Heartbeat, RelayStatus, ViewerEvent } from './src/types.ts';

const { values } = parseArgs({ options: {
  host: { type: 'string', default: process.env.HOST || '127.0.0.1' },
  port: { type: 'string', default: process.env.PORT || '41537' },
}, allowPositionals: true });
const endpoint = process.env.OTEL_RELAY_ENDPOINT || 'tcp://127.0.0.1:47111';
const clients = new Set<ServerResponse>();
let heartbeat: Heartbeat | null = null;
let lastHeartbeat = 0;
let malformed = 0;
const status = (): { kind: 'status'; data: RelayStatus } => ({
  kind: 'status',
  data: { connected: Date.now() - lastHeartbeat < 6000, endpoint, heartbeat, malformed },
});
function send(client: ServerResponse, event: ViewerEvent) {
  // Slow browser clients are disconnected rather than buffering indefinitely.
  if (client.writableLength > 1024 * 1024) { client.destroy(); clients.delete(client); return; }
  client.write(`data: ${JSON.stringify(event)}\n\n`);
}
function broadcast(event: ViewerEvent) { for (const client of clients) send(client, event); }
const subscriber = subscribe(endpoint, (topic, payload) => {
  try {
    const event = decode(topic, payload);
    if (!event) return;
    if (event.kind === 'heartbeat') {
      heartbeat = event.data;
      lastHeartbeat = Date.now();
      broadcast(status());
    } else broadcast(event);
  } catch { malformed++; }
});
const feed = process.env.BEHAVIOR_CAPTURE_DIR ? (await import('./server/capture-feed.ts')).captureFeed(process.env.BEHAVIOR_CAPTURE_DIR, broadcast) : undefined;
const captureTimer = feed ? setInterval(() => feed.scan().catch(error => console.warn('Capture directory:', error.message)), 1000) : undefined;
const statusTimer = setInterval(() => broadcast(status()), 1000);
const dist = resolve(import.meta.dir, 'dist');
const mime: Record<string, string> = { '.js': 'text/javascript', '.css': 'text/css', '.html': 'text/html', '.svg': 'image/svg+xml', '.png': 'image/png' };
let vite: ViteDevServer | undefined;
const server = createServer(async (req, res) => {
  const path = new URL(req.url || '/', 'http://localhost').pathname;
  if (req.method !== 'GET') { res.writeHead(405).end(); return; }
  if (path === '/events') {
    if (clients.size >= 32) { res.writeHead(503).end('Too many viewers'); return; }
    res.writeHead(200, { 'Content-Type': 'text/event-stream', 'Cache-Control': 'no-cache', 'X-Accel-Buffering': 'no' });
    res.flushHeaders();
    clients.add(res);
    res.on('close', () => clients.delete(res));
    send(res, status());
    const latest = feed?.latest();
    if (latest) send(res, latest);
    return;
  }
  if (path === '/health') {
    res.writeHead(200, { 'Content-Type': 'application/json' }).end(JSON.stringify(status().data));
    return;
  }
  if (vite) { vite.middlewares(req, res); return; }
  try {
    let file = resolve(dist, `.${decodeURIComponent(path)}`);
    if (!file.startsWith(dist + sep)) file = resolve(dist, 'index.html');
    if (!(await stat(file).catch(() => null))?.isFile()) file = resolve(dist, 'index.html');
    res.writeHead(200, { 'Content-Type': mime[extname(file)] || 'application/octet-stream' });
    res.end(await readFile(file));
  } catch { res.writeHead(404).end('Build the viewer first: bun run build'); }
});
if (process.env.NODE_ENV !== 'production') {
  const { createServer: createViteServer } = await import('vite');
  vite = await createViteServer({ server: { middlewareMode: true, hmr: { server } }, appType: 'spa' });
}
server.listen(Number(values.port), values.host, () => {
  console.log(`OTel viewer http://${values.host}:${values.port}, subscribing to ${endpoint}`);
});
async function close() {
  clearInterval(statusTimer);
  clearInterval(captureTimer);
  subscriber.close();
  for (const client of clients) client.end();
  server.close();
  await vite?.close();
}
process.once('SIGINT', close);
process.once('SIGTERM', close);
