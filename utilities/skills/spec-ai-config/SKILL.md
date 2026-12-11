---
name: spec-ai-config
description: >-
  Spec-AI TOML layout for coding agents: approval, graph flags, tool output
  limits, skills/MCP off, telemetry/relay when monitor feedback is required.
  Use when writing or debugging ~/.spec-ai/*.toml profiles for unattended runs.
---

# Spec-AI config

Use a **dedicated** file under `~/.spec-ai/` for a job; do not overload the
interactive home config.

Top-level tables for unattended coding:

- `[approval]` → `mode = "allow_all"` for unattended tools
- `[safety]` → raise `max_tool_output_bytes` (e.g. `256000`) for cargo/file noise

On the coding agent profile (usually `[agents.default]`):

- `enable_graph`, `auto_graph`, `graph_memory`, `graph_steering` = `false`
  (heuristic auto_tool short-circuits belong to graph mode)
- `fast_reasoning = false` when the main model should own the run
- Disable skills/MCP on focused coding runs

Pass the file with `spec-ai … -c ~/.spec-ai/<job>.toml`.

When a human will watch via `spec-ai-monitor`, set `[telemetry] enabled = true`
(and optionally `[sidecars.otel-relay]` for overrides) in that job TOML. Ports
and monitor URLs live in `spec-ai-monitor`.

For A2A server keys and RPC headers → `spec-ai-a2a`.
