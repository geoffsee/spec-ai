# OTel Live Viewer

A small TypeScript + Vite + React dashboard, running on Bun, for watching
OpenTelemetry data during execution. Useful for building product features on top of the spec-ai-otel
signals: trace waterfalls, metric counters, and a live log tail.

## Compare a behavior change

From the workspace root, run `cargo run -p spec-ai-neocortex --example behavior -- demo ./behavior-runs`. This executes the sequence-learning scenario twice with the same input sequence, expected classes and seed, switching STDP off for the candidate. The comparison does not assume that switching a mechanism changes a prediction.

Open the two `.behavior.json` files as Baseline and Candidate, or start the viewer with `BEHAVIOR_CAPTURE_DIR=/absolute/path/to/behavior-runs bun run dev` and pin a run. The optional feed reads completed captures (up to 8 MiB) directly in that directory, not per-tick OTLP traffic. The latest capture is resent on connection. Use a trusted directory: inputs are visible to connected viewers.

Select a tick to inspect recorded evidence. Confirm its expected numeric class and export a prefix. `cargo run -p spec-ai-neocortex --example behavior -- check /path/to/regression.fixture.json` reconstructs a fresh cortex, applies the input and reward prefix, and checks the final prediction. A failed expectation exits nonzero. This is a replay check, not a claim that all internal state or external model responses are deterministic.

For agent runs, select a trace to inspect recorded tool requests, approvals, policy checks, executions and turn outcomes. Call associations follow span parents, not timing; an absent span is not evidence that policy denied a request.

## Run with live telemetry

```bash
brew install zeromq pkg-config  # macOS; Linux: apt-get install libzmq5
cd utilities/otel-live-viewer
bun install
bun run dev
```

Open http://localhost:41537.

The Bun process connects a ZeroMQ SUB socket to
`tcp://127.0.0.1:47111`. It never starts spec-ai or the relay.
It decodes OTLP protobuf and serves SSE at `/events` on the same origin as
the React app. `/health` reports the most recent relay heartbeat.

Build the Rust binaries from the repository root:

```bash
cargo build -p spec-ai -p spec-ai-otel-relay --features bundled
```

Enable `[telemetry] enabled = true` in the regular `../../spec-ai.config.toml`,
then run spec-ai normally. Its CLI spawns and owns the Rust relay.
See [sidecar configuration](../../docs/telemetry-sidecar.md) for all settings.

For a relay on a different host:

```bash
OTEL_RELAY_ENDPOINT=tcp://host:47111 bun run dev
```

`HOST` defaults to `127.0.0.1`, `PORT` to `41537`. `--host` and `--port`
override them. `LIBZMQ_PATH` overrides the system libzmq library lookup.
The viewer uses Bun FFI because the `zeromq` N-API package currently
crashes on Bun's [missing libuv functions](https://github.com/oven-sh/bun/issues/18546).

Production: `bun run build && bun run preview`, or build the included
Dockerfile. The compose viewer connects to `tcp://spec-ai:47111`; start a
spec-ai command inside that container to start its relay. The compose
container's idle entrypoint alone produces no telemetry.

Only live messages appear. PUB/SUB has no replay and may miss messages sent
before subscription, including short commands. Pause discards incoming
telemetry but keeps relay status live. Resume receives new messages, not the
paused backlog. Clear resets displayed data. Retention is bounded to 200
traces (1,000 spans each), 80 logs, and 200 metric series.

Metrics show the latest exported point for each service/scope/name/label set.
Histogram and summary rows show count and sum, not an invented rate.
Unrecognized protobuf fields are skipped by the read-only OTLP projection.

The transport is unauthenticated and unencrypted. Keep the relay on loopback
or a trusted private network. The dashboard can contain sensitive telemetry;
do not expose its HTTP port publicly without access controls.

Checks: `bun run typecheck`, `bun test`, and `bun run build`. The build runs
strict TypeScript checking before bundling. Sources, server, configuration,
and tests use TypeScript; the generated browser bundle remains JavaScript.
