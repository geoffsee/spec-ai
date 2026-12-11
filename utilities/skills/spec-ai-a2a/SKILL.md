---
name: spec-ai-a2a
description: >-
  Local Spec-AI A2A 1.0 JSON-RPC: serve, A2A-Version header, Bearer auth,
  SendMessage/GetTask/CancelTask, PONG smoke. Use when starting or calling
  spec-ai a2a serve.
---

# Spec-AI A2A

```sh
spec-ai a2a serve -c ~/.spec-ai/<job>.toml
# POST http://127.0.0.1:8790/a2a
```

Every RPC request:

- `A2A-Version: 1.0` (missing → `-32009 VERSION_NOT_SUPPORTED`)
- `Authorization: Bearer <orch token>`
- `Content-Type: application/json`

Smoke: SendMessage “Reply with exactly: PONG. Do not use tools.” with
`returnImmediately: false` (or wait on GetTask). Expect completed + `PONG`.

Notes:

- One `run_step` per task — multi-step work is multiple SendMessages
- Restart serve after rebuilding the binary (old process keeps old code)
- A2A honors `[approval].mode` (unattended tools work under `allow_all`/`allow`/`auto`; `ask` fails on a closed channel)
- `run_step` errors return `Failed` with an `error` artifact instead of an opaque timeout

Phased coding loop → `spec-ai-a2a-coding`.  
Browser oversight → `spec-ai-monitor`.
