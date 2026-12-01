# Telemetry sidecar and live viewer

The CLI starts `spec-ai-otel-relay` when telemetry is enabled in the normal
application config. The standalone Bun viewer connects to the relay; spec-ai
does not start or depend on the viewer.

```text
spec-ai CLI -- PUSH [topic, OTLP protobuf] --> Rust relay PULL
                                               |
                                              PUB
                                               |
                                      standalone Bun SUB
                                               |
                                       SSE --> React UI
```

## Configuration

Use `--config /path/to/config.toml` or the usual `spec-ai.config.toml`
discovery order (current directory, `~/.spec-ai`, then `CONFIG_PATH`).

```toml
[telemetry]
enabled = true
ingest_endpoint = "tcp://127.0.0.1:47110"
publish_endpoint = "tcp://127.0.0.1:47111"
service_name = "spec-ai-cli"          # optional
sample_ratio = 1.0                   # optional, 0.0 through 1.0
metric_export_interval_ms = 5000

[sidecars.otel-relay]
enabled = true
ready_timeout_ms = 2000
# path = "/usr/local/bin/spec-ai-otel-relay"
# log_file = "/tmp/spec-ai-otel-relay.log"
args = ["--heartbeat-ms", "2000"]
# env = { KEY = "value" }
```

Telemetry defaults to disabled. Existing `OTEL_*` bootstrap still applies
when the TOML ZeroMQ mode is disabled. `OTEL_SDK_DISABLED=true` disables
both modes. Explicit service name and sampling settings override environment
defaults in ZeroMQ mode. The metric interval must be positive.

`[sidecars.otel-relay] enabled = false` suppresses spawning only; the producer
still connects to `ingest_endpoint`, allowing a manually managed relay.
Arguments append to the built-in arguments. Do not override `--ingest` or
`--publish` there; use the telemetry endpoint settings so producer and relay
agree. Binary lookup is explicit path, sibling of spec-ai, then `PATH`.
Build/install both binaries together:

```bash
brew install zeromq pkg-config
# Debian/Ubuntu builder: apt-get install libzmq3-dev pkg-config
cargo build -p spec-ai -p spec-ai-otel-relay --features bundled
```

Linux runtime packages need `libzmq5`; macOS uses Homebrew ZeroMQ.
Docker ships the relay next to the CLI and installs the runtime library.
See [viewer instructions](../utilities/otel-live-viewer/README.md) to run Bun separately.

## Lifecycle and delivery

The parent waits for `SIDECAR_READY <JSON>` on the child's stdout. Child
stderr is discarded unless a log file is configured, keeping the TUI clean.
A readiness failure disables this telemetry initialization with a warning.
If another relay already holds a configured endpoint, exit code 3 tells the
CLI to use the existing relay without owning or stopping it. Multiple CLI
processes can publish, but the process owning the relay must remain alive.
For an independent relay lifetime, start it manually and disable spawning.

The child's stdin is a lifeline. EOF makes the relay stop even if the parent
crashes or calls `process::exit`. Normal CLI completion flushes providers,
closes the shared PUSH transport with 500 ms linger, and stops owned sidecars.
Telemetry is best-effort, not durable: bounded queues drop when full, and
PUB/SUB has no replay. Heartbeats report liveness and relay forwarding counts;
PUB drops for slow subscribers are not observable as delivery acknowledgments.

Frames are exactly `[topic, payload]`. `otlp.traces`, `otlp.metrics`, and
`otlp.logs` carry standard binary OTLP ExportServiceRequest messages.
`sidecar.heartbeat` carries JSON with name, PID, uptime, forwarded, rejected,
and sender drop counters. The viewer marks the relay disconnected after
six seconds without a heartbeat.

Default endpoints are loopback. ZeroMQ has no authentication or encryption
here. Do not expose either endpoint to an untrusted network. The compose PUB
binds `0.0.0.0` only inside its private network, with no host port mapping.

## Reusing the sidecar pattern

`spec-ai-sidecar` is independent of OTel. Future features can use
`SidecarConfig`, `SidecarSpec`, `Sidecar`, and `SidecarSet` for binary lookup,
spawn/readiness, and grouped cleanup. The child uses
`lifeline::Lifeline::watch()` and `lifeline::announce_ready()`.
The optional `zmq` feature provides shared multipart messaging and heartbeat
helpers. A new sidecar supplies its binary, logical name, configuration
table, and payload protocol, not another process supervisor.
