// Minimal libzmq SUB binding. Bun's zeromq N-API module currently aborts on
// unsupported libuv calls. All C calls below are synchronous and non-blocking.
import { dlopen, ptr, CString } from 'bun:ffi';
import type { FFIFunction } from 'bun:ffi';

const symbols = {
  zmq_ctx_new: { args: [], returns: 'ptr' },
  zmq_ctx_term: { args: ['ptr'], returns: 'int' },
  zmq_socket: { args: ['ptr', 'int'], returns: 'ptr' },
  zmq_close: { args: ['ptr'], returns: 'int' },
  zmq_connect: { args: ['ptr', 'ptr'], returns: 'int' },
  zmq_setsockopt: { args: ['ptr', 'int', 'ptr', 'usize'], returns: 'int' },
  zmq_getsockopt: { args: ['ptr', 'int', 'ptr', 'ptr'], returns: 'int' },
  zmq_recv: { args: ['ptr', 'ptr', 'usize', 'int'], returns: 'int' },
  zmq_errno: { args: [], returns: 'int' },
  zmq_strerror: { args: ['int'], returns: 'ptr' },
} as const satisfies Record<string, FFIFunction>;

function openLibrary() {
  const paths = process.env.LIBZMQ_PATH ? [process.env.LIBZMQ_PATH]
    : process.platform === 'darwin'
      ? ['/opt/homebrew/lib/libzmq.dylib', '/usr/local/lib/libzmq.dylib', 'libzmq.dylib']
      : process.platform === 'win32' ? ['libzmq.dll'] : ['libzmq.so.5', 'libzmq.so'];
  for (const path of paths) {
    try { return dlopen(path, symbols); } catch {}
  }
  throw new Error('Cannot load libzmq. Install zeromq (macOS) or libzmq5 (Linux), or set LIBZMQ_PATH.');
}

export function subscribe(endpoint: string, onMessage: (topic: string, payload: Buffer) => void, onError: (error: unknown) => void = console.error) {
  const library = openLibrary();
  const z = library.symbols;
  const check = (value: number) => {
    if (value === -1) throw new Error(String(new CString(z.zmq_strerror(z.zmq_errno()))));
    return value;
  };
  const context = z.zmq_ctx_new();
  if (!context) { library.close(); throw new Error('zmq_ctx_new failed'); }
  const socket = z.zmq_socket(context, 2); // ZMQ_SUB
  if (!socket) { z.zmq_ctx_term(context); library.close(); throw new Error('zmq_socket failed'); }
  let timer: ReturnType<typeof setInterval> | undefined;
  let closed = false;
  const close = () => {
    if (closed) return;
    closed = true;
    clearInterval(timer);
    z.zmq_close(socket);
    z.zmq_ctx_term(context);
    library.close();
  };
  try {
    // Buffers stay alive for each synchronous C call; libzmq copies option
    // values and endpoints. No pointer escapes into later JS callbacks.
    const option = (key: number, value: number) => {
      const bytes = new Int32Array([value]);
      check(z.zmq_setsockopt(socket, key, ptr(bytes), bytes.byteLength));
    };
    option(17, 0); // ZMQ_LINGER
    option(24, 1000); // ZMQ_RCVHWM
    const maxSize = new BigInt64Array([8n * 1024n * 1024n]);
    check(z.zmq_setsockopt(socket, 22, ptr(maxSize), maxSize.byteLength)); // ZMQ_MAXMSGSIZE
    for (const topic of ['otlp.', 'sidecar.heartbeat']) {
      const bytes = Buffer.from(topic);
      check(z.zmq_setsockopt(socket, 6, ptr(bytes), bytes.length)); // ZMQ_SUBSCRIBE
    }
    const address = Buffer.from(`${endpoint}\0`);
    check(z.zmq_connect(socket, ptr(address)));
    const buffer = Buffer.alloc(8 * 1024 * 1024);
    const more = new Int32Array(1);
    const size = new BigUint64Array([4n]); // size_t on supported 64-bit Bun hosts
    let frames: Buffer[] = [];
    let invalid = false;
    timer = setInterval(() => {
      try {
        // Limit work per tick, including malformed messages with many frames.
        for (let i = 0; i < 512; i++) {
          const length = z.zmq_recv(socket, ptr(buffer), buffer.length, 1); // ZMQ_DONTWAIT
          if (length === -1) {
            const errno = z.zmq_errno();
            if (errno === 11 || errno === 35) break; // EAGAIN on Linux/macOS
            check(length);
          }
          if (length > buffer.length || frames.length >= 2) invalid = true;
          if (!invalid) frames.push(Buffer.from(buffer.subarray(0, length)));
          size[0] = 4n;
          check(z.zmq_getsockopt(socket, 13, ptr(more), ptr(size))); // ZMQ_RCVMORE
          if (!more[0]) {
            if (!invalid && frames.length === 2) onMessage(frames[0].toString(), frames[1]);
            frames = [];
            invalid = false;
          }
        }
      } catch (error) {
        frames = [];
        invalid = false;
        onError(error);
      }
    }, 20);
    return { close };
  } catch (error) {
    close();
    throw error;
  }
}
