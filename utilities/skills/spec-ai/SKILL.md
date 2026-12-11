---
name: spec-ai
description: >-
  Route Spec-AI work: local config, A2A serve and messaging, unattended
  multi-phase coding, or the browser monitor. Use when the user mentions
  spec-ai, A2A, otel monitor, or orchestrating coding via spec-ai.
---

# Spec-AI

Pick the smallest leaf and read it next. Do not load every leaf.

| Intent | Load |
|--------|------|
| TOML / profiles / approval / graph flags / tool limits | `spec-ai-config` |
| `a2a serve`, headers, SendMessage / GetTask, smoke | `spec-ai-a2a` |
| Phased unattended rewrite/implement loop | `spec-ai-a2a-coding` |
| Browser live view of agent OTel / behavior captures | `spec-ai-monitor` |

For human oversight during A2A orchestration, also load `spec-ai-monitor`.

If the binary must be patched for unattended A2A, stay on the leaf that names
the symptom — do not dump patch history in the router.
