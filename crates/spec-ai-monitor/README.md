# spec-ai-monitor

Server-rendered Rust + [Topcoat](https://github.com/tokio-rs/topcoat) live monitor for `spec-ai-otel-relay` signals (trace waterfalls, agent tool/policy decisions, metrics, logs) and neocortex `.behavior.json` experiment comparisons.

## Run

```bash
cargo run -p spec-ai-monitor
```

Open `http://127.0.0.1:41537`.

## Configuration

| Flag | Env var | Default | Description |
| --- | --- | --- | --- |
| `--host` | `HOST` | `127.0.0.1` | HTTP bind interface |
| `--port` | `PORT` | `41537` | HTTP listen port |
| `--endpoint` | `OTEL_RELAY_ENDPOINT` | `tcp://127.0.0.1:47111` | ZeroMQ PUB endpoint from `spec-ai-otel-relay` |
| `--capture-dir` | `BEHAVIOR_CAPTURE_DIR` | *(unset)* | Optional directory to watch for `.behavior.json` captures |

## Endpoints

- `GET /` — Server-rendered Topcoat live dashboard
- `GET /stream` — SSE stream of rendered Topcoat HTML dashboard updates (`event: dashboard`)
- `GET /events` — SSE stream of JSON `ViewerEvent` payloads
- `GET /health` — JSON relay connection & heartbeat status
- `POST /action/*` — Interactive controls (pause/resume, clear, service filter, trace selection, behavior capture upload/pin/tick selection)
- `GET /action/behavior/export?tick=<n>&expected=<c>` — Download `regression.fixture.json`
