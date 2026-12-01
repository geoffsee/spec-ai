# Supervised agents and background jobs

spec-ai can run local **agent workers** and **background commands** as jobs
owned by the current session. The parent process keeps policy, credentials,
persistence, and model access. A separate guardian process owns every job's
process group. Supported on macOS and Linux only; other platforms reject
managed spawning before launching anything.

```mermaid
flowchart TD
    UI[CLI / TUI] --> Parent[Parent runtime]
    Parent --> DB[Parent DuckDB]
    Parent <-->|framed pipes| Guard[Guardian]
    Guard --> Worker[Agent workers]
    Guard --> Cmd[Command groups]
    Worker -->|model / tool requests| Guard
```

## Crates and entry points

- `spec-ai-supervisor` holds job contracts, the state machine, dependency
  graphs, IPC, workspaces, the guardian, and `LocalJobBackend`. It depends on
  no other spec-ai crate.
- `spec-ai-core::jobs` holds the parent authority broker (`JobRuntime`), the
  job tools, and the worker bootstrap.
- The `spec-ai` and `spec-ai-tui-app` binaries dispatch the internal
  `__spec-ai-guardian` and `__spec-ai-worker` roles before config loading,
  telemetry, terminal setup, or database creation.

## Tools

Parent agents get these tools; workers never do:

| Tool | Purpose |
|---|---|
| `spawn_agent` | Start an LLM worker with a profile, task, explicit context, input manifest, narrowed tools, and limits |
| `start_process` | Start a command (`shell: true` for shell syntax) |
| `submit_job_graph` | Submit a dependency network atomically (`after` edges with `succeeded`/`completed` conditions); unknown keys and cycles reject the whole graph |
| `list_jobs`, `get_job` | Inspect state, activity, usage, results, artifacts |
| `read_job_output` | Page through bounded stdout/stderr with an opaque cursor |
| `wait_job` | Wait for terminal state; a wait timeout does not cancel |
| `cancel_job` | Idempotent cancellation with process-group cleanup |
| `apply_job_artifact` | Copy one manifested artifact into the working tree after approval and a destination digest check |

Submissions are keyed by the model's tool-call identity. A retry with the same
identity and payload returns the existing job; a different payload fails.
Every operation is checked against the owning session.

## Authority and budgets

- Workers receive a sanitized profile, an allowlisted environment, and only the
  supplied context. They use an in-memory database and never open the parent's.
- Model calls and tool calls are proxied to the parent. The effective tool
  scope is the intersection of parent profile, child profile, requested scope,
  and current policy, re-checked on every request. Version one supports
  `echo`, `calculator`, `file_read`, `file_write`, `file_extract`,
  `generate_code`, and (with `allow_shell`) `shell`/`bash`. Child file
  paths are resolved inside the child's workspace. Child shell commands run as
  managed jobs in that workspace but are **not filesystem-confined**.
- Ask-mode approvals go to the parent frontend, labelled with the job ID.
  Disconnects, timeouts, cancellation, and stale decisions deny.
- `spawn_agent` reserves a child budget (model calls, tool calls, tokens,
  prompt bytes) from the parent run. Each model call is charged a worst-case
  estimate up front and reconciled with reported usage; the reservation is
  folded into parent usage when the job ends.

## Workspaces and artifacts

Each agent gets a private directory under `<database dir>/.spec-ai-jobs`.
Inputs listed in the manifest are copied from the current working tree,
including uncommitted changes. VCS metadata, build output, and credential-like
files are skipped; naming them explicitly needs `sensitive: true` and a human
decision. Results are never copied back automatically.

## Lifecycle

States: `queued`, `starting`, `running`, `succeeded`, `failed`,
`cancelling`, `cancelled`, `timed_out`, `rejected`, `interrupted`,
`skipped` (dependency not satisfied). Terminal states are final. Jobs are not
resubmitted automatically.

- `start_process` and `spawn_agent` briefly wait for launch. An immediate launch
  failure is returned as a tool failure with diagnostic details.
- Later failures (`failed`, `timed_out`, `interrupted`, or `skipped`) reach the
  main agent once, before its next model call. In the TUI, a failure after a
  turn ends also starts a visible follow-up turn asking the agent to diagnose
  and fix the cause. At most three consecutive automatic follow-ups run before
  another user message is required. Cancellation does not trigger recovery.
- Process environment values are literal, not shell-expanded. For example,
  `env.PATH = "$HOME/.bun/bin:$PATH"` does not expand either variable. Use an
  absolute executable path or a concrete PATH value.

- Switching or starting a session cancels the previous session's live jobs.
- One-shot runs and `spec-ai run` wait for session jobs and exit non-zero if a
  required job did not succeed. REPL and TUI exit cancel and clean up first.
- If the parent dies, the guardian sees its lifeline close and stops every job.
  On restart, jobs left live are marked `interrupted`.
- Not covered: processes that deliberately leave their process group
  (`setsid`, daemons), simultaneous guardian loss, and host failure. This is
  lifecycle supervision, not a sandbox.

## Frontends

`/jobs`, `/job <id>`, `/job-output <id>`, and `/cancel-job <id>` work in
the REPL and TUI. In the TUI they also work while a turn is running, and a jobs
panel shows live status.

The contracts are transport-neutral, so a future remote (for example A2A)
adapter can map them. No remote endpoint exists today.
