---
name: spec-ai-a2a-coding
description: >-
  Multi-phase unattended coding via Spec-AI A2A: small phase prompt files,
  SendMessage + GetTask watch, verify-then-queue-next, optional browser
  monitor for human feedback. Use after A2A smoke when driving a rewrite or
  implementation in phases.
---

# A2A coding phases

Requires working serve + PONG (`spec-ai-a2a`) and a coding TOML
(`spec-ai-config`).

## Phase file

Keep phases in the target repo (e.g. `.agents/REWRITE_PHASE_B.md`):

1. Exact repo root; ban `ls -R` / recursive dumps
2. “Already done” bullet list
3. Named paths to read only
4. Few concrete edit steps + verify command
5. “Diff summary only”

Prefer one phase per SendMessage. Broad megaprompts fail more often.

## Loop

1. SendMessage (`returnImmediately: true`) → persist task id
2. Poll GetTask until COMPLETED / FAILED / CANCELED
3. On FAILED: read error artifact; fix config/binary/prompt; resend
4. On COMPLETED: verify in the checkout (`cargo check`, smoke); fix cheap gaps
5. **Queue the next phase** — success is not “stop”

Persist task ids under a durable path (e.g.
`~/.spec-ai/tasks/<job>-a2a.taskid`).

## Human oversight

Start `spec-ai-monitor` (and the OTel relay path) alongside A2A serve so a
person can watch tool/trace activity in the browser while this agent queues
phases. See `spec-ai-monitor`. Orchestrator still drives SendMessage/GetTask;
the monitor is feedback, not control plane.
