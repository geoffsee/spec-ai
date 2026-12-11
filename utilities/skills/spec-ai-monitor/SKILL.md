---
name: spec-ai-monitor
description: >-
  Run the Spec-AI browser monitor (Topcoat) against spec-ai-otel-relay for live
  traces, tools/policy, metrics, logs, and .behavior.json comparisons. Use when
  a human should watch agent behavior while another process orchestrates
  (e.g. A2A coding), or when debugging OTel/relay visibility.
---

# Spec-AI monitor

Browser feedback plane for a running agent. Pair with orchestration
(`spec-ai-a2a-coding`): human watches `:41537` while tasks hit A2A.

## Pipeline

1. Enable Spec-AI telemetry + otel-relay sidecar (ingest `tcp://127.0.0.1:47110`,
   publish `tcp://127.0.0.1:47111` — see job TOML `[telemetry]` / optional
   `[sidecars.otel-relay]` via `spec-ai-config`).
2. Relay must be publishing (sidecar or standalone `spec-ai-otel-relay`).
3. Monitor subscribes to that PUB endpoint and serves HTTP.

```bash
cargo run -p spec-ai-monitor
# http://127.0.0.1:41537
# SUB default: tcp://127.0.0.1:47111  (OTEL_RELAY_ENDPOINT / --endpoint)
```

Optional: `--capture-dir` / `BEHAVIOR_CAPTURE_DIR` to auto-load `.behavior.json`.

## What to open

| URL | Role |
|-----|------|
| `GET /` | Live dashboard (SSE `/stream` refreshes HTML) |
| `GET /health` | Relay connected + heartbeat |
| `GET /events` | JSON `ViewerEvent` SSE |
| `POST /action/*` | Pause/resume, clear, service filter, select trace, behavior upload/pin/tick |
| `GET /action/behavior/export?tick=&expected=` | Download `regression.fixture.json` |

Dashboard shows relay badge, trace waterfall, tool/policy-oriented spans, metrics,
logs, and behavior baseline vs candidate when captures are present.

## Orchestration checklist

Before/while A2A phases:

1. Telemetry + relay on for the coding `spec-ai` process
2. `spec-ai-monitor` up; `/health` shows connected (not “waiting for relay”)
3. Tell the user the browser URL — they own visual oversight
4. On silent/stuck phases, read monitor traces (e.g. `agent.tool.request`) before
   only trusting GetTask text

Do not treat the monitor as the task API; GetTask/Cancel stay on `spec-ai-a2a`.
