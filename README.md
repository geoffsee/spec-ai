![spec-ai](assets/spec-ai-light.svg)

# Welcome to the spec-ai Project!

spec-ai is a Rust CLI for running AI agents and structured task specifications.
It supports interactive terminal sessions and one-shot commands, with
configurable model providers and tool execution controls.

The project focuses on making agent behavior configurable and observable.
Users can configure policy and approval controls for tool execution, persist
agent state, and enable capabilities such as a knowledge graph, multi-agent
coordination, and an HTTP API.


## Quickstart
```shell
curl -fsSL https://install.spec-ai.cloud | bash -s
```


## Getting Started

You will need the Rust toolchain specified in [`rust-toolchain.toml`](rust-toolchain.toml).
To build and inspect the CLI from a checkout:

```sh
git clone https://github.com/geoffsee/spec-ai.git
cd spec-ai
cargo run -p spec-ai --features bundled -- --help
```

The `bundled` feature builds DuckDB into the CLI. Without it, you need a
compatible system DuckDB installation.

Before starting an agent, configure a supported model provider and its
credentials. For example, create `my-config.toml`:

```toml
[model]
provider = "openai"
model_name = "gpt-5"
api_key_source = "env:OPENAI_API_KEY"
```

Then set the API key and start a session:

```sh
export OPENAI_API_KEY="your-api-key"
cargo run -p spec-ai --features bundled -- --config ./my-config.toml
```

Run a one-shot prompt with:

```sh
cargo run -p spec-ai --features bundled -- --config ./my-config.toml "Summarize this project"
```

Or create `my-task.spec`:

```toml
name = "Project overview"
goal = "Explain the structure of this project"
tasks = ["Summarize the main components"]
deliverables = ["A short project overview"]
```

Then run it:

```sh
cargo run -p spec-ai --features bundled -- --config ./my-config.toml run my-task.spec
```

See [`spec-ai.config.toml`](spec-ai.config.toml) for provider options,
credentials, agent profiles, and other settings.

## Usage, effort and conversation tools

- `/usage [session|project|all]` groups persisted model calls by provider/model.
  Missing provider counts are estimated as UTF-8 bytes / 4 (rounded up).
  `all` includes the current project once and reads other catalog projects
  read-only; locked, unavailable, and pre-usage databases are reported as skipped.
- `/effort low|medium|high|xhigh` persists a session setting; bare `/effort`
  shows it. OpenAI reasoning models receive `reasoning_effort`; other providers
  use an optional `[model].effort_routes` model map or report “no effect”.
  `[model].default_effort` sets the initial default. Effort appears in both frontends.
- `/compact [instructions]` summarizes the complete active context, preserving
  instruction provenance and goal state. It never deletes history or splits
  tool call/result pairs; failed summaries leave context unchanged.
- `/fork [name]` copies conversation context into a new session and switches
  to it. Jobs, checkpoints, and autonomous execution state are not copied.
- `/export <path> [--format markdown|json] [--force]` atomically exports all
  stored messages, marked compaction summaries, tool calls/results, metadata,
  and usage totals. It refuses overwrite without `--force`. Reasoning,
  credential fields, known credential patterns, and secret environment values
  are excluded; review exports before sharing because arbitrary secrets in
  unlabelled prose cannot be reliably identified.
- `/copy` (alias `/copy-last`) copies the last assistant response without a
  model call; `/copy-convo` copies conversation. Native clipboard is tried
  first, then OSC52 according to `[ui].osc52 = "auto" | "always" | "never"`.
  OSC52 is limited to 100 KiB and requires terminal support; use `/export`
  for larger content.

These context commands remain available in read-only plan mode. Export is an
explicit user action, not a model tool.

## MCP servers

MCP supports stdio and Streamable HTTP. Each server needs exactly one of
`command` or `url`; `timeout_secs` defaults to 30 (range 1–3600).

```toml
[mcp]
enabled = true
trust_project_servers = false

[mcp.servers.local]
command = "example-mcp-server"
args = []

[mcp.servers.remote]
url = "https://mcp.example.com/mcp"
headers = { "X-Api-Key" = "env:MCP_API_KEY" }
bearer_token_env = "MCP_TOKEN"
timeout_secs = 30
```

Header and stdio environment values may use `env:NAME`; references are resolved
at connection time. Use environment references for secrets. HTTP redirects are
disabled and URLs must not include credentials, query strings or fragments.
Transport errors redact remote details; child stderr is not forwarded.
Raw rmcp wire diagnostics are suppressed even with trace logging. Known
credential plaintext echoed in results is scrubbed before display/persistence.

Project `.agents/mcp.json` accepts the same server fields under `mcpServers`.
Project servers require `/mcp trust <name>` and a restart unless explicitly
enabled by `trust_project_servers`. Application entries override project names.
Approval fingerprints include URLs and header names, not header values.
`/mcp untrust <name>` revokes approval; restart to disconnect.

- `/mcp` shows configured servers and trust state.
- `/mcp tools [server]`, `/mcp prompts [server]`, `/mcp resources [server]`
  discover all pages, including resource templates.
- `/mcp prompt <server> <name> [k=v...]` fetches untrusted prompt messages.
- `/mcp read <server> <uri>` reads a resource.

Tools use `mcp__<server>__<tool>` names (sanitized, capped at 64 bytes with a hash
when necessary) and never replace built-ins. Connected servers also register
`mcp_list_resources`, `mcp_read_resource`, `mcp_list_prompts` and `mcp_get_prompt`.
All MCP operations, **including resource reads**, are denied in plan mode:
remote implementations are arbitrary code, not guaranteed read-only.

Each request has a timeout. Dropping a call sends a cancellation notification;
remote cancellation is best-effort and does not undo side effects. The next call
after a broken connection makes one reconnect attempt after a short backoff and
rediscovers tools; failed calls are never replayed. Exit closes connections.

Text, images, embedded resources and structured results are persisted with
backward-compatible tool rows. Blocks are limited to 5 MB, results to 20 MB/100
blocks, with omission notes. Binary blocks over 64 KiB move into the project's
content-addressed `blobs/` directory. The TUI shows MIME/size/URI placeholders;
OpenAI and Anthropic receive supported image attachments; other adapters show
an explicit unsupported-image fallback. Anthropic attachment streaming is
buffered through its tool-capable generation path.

## Standing goals and coordination

`/goal <objective> [--budget N]` starts one persistent goal per session.
It plans a checklist, runs bounded turns, and verifies recorded tool results
before marking the objective complete. Claims alone do not count as evidence;
failed verification returns to work with notes.

- `/goal status` shows the checklist, elapsed active time, usage, and notes.
  The TUI also shows a live goal panel; the legacy REPL prints progress lines.
- `/goal pause` stops new work and cancels owned jobs. Ordinary user messages
  pause the goal with reason `user intervention`. Interrupted side effects
  are recorded as uncertain and surfaced on resume, not silently replayed.
- `/goal resume [--budget <new-total>]` explicitly continues a paused goal.
  A higher budget raises the total without resetting prior usage. An exhausted
  goal needs a higher total before it can resume.
- `/goal clear` leaves goal mode but keeps its audit history. A new goal stops
  and replaces the previous controller. Session resume restores working goals
  as Paused and never automatically launches them.

The goal-wide ledger reserves tokens before dispatch, clamps output limits,
and pauses with `budget exhausted` when no allowance remains. Provider-reported
usage and estimated usage are distinguished. Reservations and estimates are
conservative execution controls, **not exact provider billing limits**; prompt
growth, missing usage counts, and interrupted calls can make actual costs differ.

`/coordinate <objective> [--budget N] [--concurrency N]` asks for a JSON task
DAG using configured agents. Cycles and unknown agents are rejected. Ready
tasks run as jobs in scoped workspaces with bounded concurrency and one shared
budget. Results are merged serially through FileService: each file's baseline
hash must still match, so overlapping or intervening edits block the merge
and pause the goal rather than overwrite user work. Inspect and resolve the
conflict before resuming. Failed dependencies block downstream tasks and pause
coordination; completed tasks are not dispatched again. Tool approvals still
go to the user. `/switch` retains its ordinary single-agent behavior.

In `/plan` mode, `/goal` is restricted to read-only tools and `/coordinate`
is refused. Configure defaults with `[goals]`:

```toml
[goals]
default_budget_tokens = 200000
max_turns = 20
coordinate_concurrency = 2
turn_reserve_tokens = 16000
task_timeout_secs = 600
```

## A2A Interoperability

spec-ai implements the [Agent2Agent protocol 1.0.0](https://a2a-protocol.org/v1.0.0/specification/) JSON-RPC binding in the isolated `spec-ai-a2a` crate. Only JSON-RPC is advertised; push notifications and the extended agent card are not, and their methods return `PushNotificationNotSupportedError` (-32003) and `ExtendedAgentCardNotConfiguredError` (-32007).

Serve the configured agent (off unless enabled):

```toml
[a2a.server]
enabled = true
host = "127.0.0.1"          # loopback only
port = 8790
tokens = { alice = "env:SPEC_AI_A2A_ALICE_TOKEN" }   # principal -> credential reference
```

```bash
SPEC_AI_A2A_ALICE_TOKEN=... spec-ai a2a serve
```

- The card is at `/.well-known/agent-card.json`; JSON-RPC is `POST /a2a` with `A2A-Version: 1.0`.
- Every RPC needs `Authorization: Bearer <token>`: a configured token, or a token signed with `[auth] token_secret` when `[auth] enabled = true`. Unauthenticated serving requires `allow_unauthenticated_loopback = true`.
- Tasks belong to the principal that created them; other principals get `TaskNotFoundError`. A repeated `messageId` returns the original task.
- Served tasks run under the agent profile (`agent`, default `default_agent`) in their own session, with ask-mode approvals denied (no one can approve remotely), the `[safety]` limits, a `task_timeout_secs` limit, and usage recorded with purpose `a2a`.
- After a restart, unfinished served tasks become `TASK_STATE_FAILED` and are never replayed.

Call remote agents:

```toml
[a2a.remotes.peer]
url = "https://peer.example.com"     # HTTPS, or HTTP on loopback
auth = "env:SPEC_AI_A2A_PEER_TOKEN"  # sent as Bearer, or in api_key_header
```

- `/a2a agents`, `/a2a card <name>`, `/a2a send <name> <text>`, `/a2a tasks [name]`, `/a2a cancel <name> <task-id>`.
- Remote names may be assigned to `/coordinate` tasks. Only the task instruction is sent. Delegation needs a policy rule allowing action `a2a_delegate` on the remote name, plus approval unless approvals are `allow_all`; the token reservation comes from the goal ledger, and usage is estimated because remotes do not report it.
- Plan mode refuses `/a2a send`, `/a2a cancel`, and remote delegation.
- Saved remote tasks that were not finished are polled with `GetTask` and never resent.

## Agent Client Protocol (ACP)

spec-ai implements the [Agent Client Protocol (ACP) v1](https://agentclientprotocol.com/) over `stdio` in the `spec-ai-acp` crate so code editors and IDEs (such as Zed, JetBrains, and VS Code) can drive local Spec-AI sessions directly over JSON-RPC 2.0.

Start the stdio ACP agent:

```bash
spec-ai acp
spec-ai acp --config ./spec-ai.config.toml --agent default
```

Example Zed editor configuration (`~/.config/zed/settings.json`):

```json
{
  "agent_servers": {
    "spec-ai": {
      "command": "spec-ai",
      "args": ["acp", "--config", "/path/to/spec-ai.config.toml"],
      "env": {
        "OPENAI_API_KEY": "your-api-key"
      }
    }
  }
}
```

- **Protocol surface:** `initialize`, `session/new`, `session/prompt`, `session/cancel`, `session/load` (with historical message replay), `session/resume`, `session/list`, `session/set_title`, and `session/close`.
- **Streaming & tool updates:** model deltas and tool execution progress stream to the editor as `session/update` notifications (`agent_message_chunk`, `tool_call`, `tool_call_update`).
- **Tool approvals:** ask-mode tool calls bridge to the editor's native permission UI via `session/request_permission` (`allow_once`, `allow_always`, `reject_once`, `reject_always`), while `allow`, `allow_all`, `auto`, and `deny` policies are enforced directly without prompting.
- **Stdio isolation:** protocol frames are the only bytes written to `stdout`; diagnostics and tracing are routed to `stderr`.

## Sessions and storage

Sessions are saved per project, using the nearest ancestor with a `.git` entry,
or the current directory if there is none. The default catalog is
`~/.spec-ai/sessions.duckdb`; project databases, job files and blobs live under
the sibling `projects/` directory. `[database].path` configures the catalog, not
a shared conversation database. Different projects can run concurrently.
Only one process can own a project's database at a time.

On exit, the CLI and TUI print the session ID and a resume command:

```sh
spec-ai resume <session-id>
spec-ai --config ./my-config.toml resume <session-id>
spec-ai --mode legacy resume <session-id>
```

Resume finds the saved project from any directory and restores recent history.
Interrupted background jobs are reported, never automatically restarted.
Use `/session list` or `/resume` to list the current project's sessions,
`/session new [id]` to start one, and `/resume <id>` or
`/session switch <id>` to restore one. Sessions in other projects display the
command needed to reopen them.

Old single-file databases are not migrated. To remove unused old Spec-AI
databases, inspect the dry run first, then confirm deletion:

```sh
spec-ai storage reset
spec-ai storage reset --yes
# Include an old custom database:
spec-ai storage reset /absolute/path/old.db
spec-ai storage reset --yes /absolute/path/old.db
```

Reset keeps open databases, non-Spec-AI files, and project-layout storage.
Deleting an old database also removes its WAL and permanently loses its history.

## File edits, undo, diff and review

The built-in `file_read`, `file_write` and `file_edit` tools share safety rules:

- Overwriting or editing an existing file requires a full `file_read` of it in
  the same session, and the file must not have changed since that read.
  Reads with `head`, `tail`, `offset` or `limit` do not count. Creating a new
  file and appending do not need a prior read.
- `file_edit` replaces an exact `old_string` with `new_string`. It fails when
  the text is missing or matches a different number of times than
  `expected_replacements` (default 1); `replace_all` replaces every match.
- Writes stay inside the project root. Paths that leave it through `..` or a
  symbolic link are rejected before any directory is created.
- Replacements go through a temporary file in the same directory, are synced
  to disk and renamed over the original, keeping its permissions. A failed
  write leaves the original file untouched.

Each agent turn that changes files records a checkpoint in the project
database with the content before and after the turn:

- `/diff` shows this session's checkpoints as unified diffs, followed by the
  repository's staged, unstaged and untracked changes. It never stages
  anything; outside a git repository only the checkpoints are shown.
- `/undo` reverts the most recent checkpoint; run it again to step further
  back. `/undo <n>` reverts a specific checkpoint, and `/undo list` (or
  `/checkpoints`) lists them. Files created by a checkpoint are removed.
  Undo first checks that every file still matches what the checkpoint wrote;
  if you edited one since, nothing is restored and the changed files are
  listed.
- `/review` reviews the current changes, `/review <path>` a file or
  directory, and `/review <rev-range>` (for example `HEAD~3..HEAD`) a range of
  commits. The review is a separate agent run limited to read-only tools
  (`file_read`, `file_extract`, `grep`, `rg`, `search`), so it cannot modify
  the project. Its findings are shown as output and are not added to the
  conversation.

Undo only covers changes made through the built-in file tools. Side effects of
`shell`, `bash`, MCP or plugin tools, and job artifacts applied to the
project, are not recorded and cannot be undone.

## Contributing

### Local checks

Install the pinned Rust toolchain and nextest:

```sh
rustup toolchain install
cargo install cargo-nextest --locked
bash scripts/setup-hooks.sh
```

Alternatively, if you use [direnv](https://direnv.net/), run `direnv allow`
to select the tracked hooks through `.envrc`. Hook setup changes only this
clone's `core.hooksPath`; existing files in `.git/hooks` are left untouched.

Pre-commit checks formatting. Pre-push runs these gates in order:

```sh
cargo lint
cargo test-ci
cargo test-doc
```

Use `cargo fmt-check` to check formatting and `cargo fmt --all` to apply it.
`cargo test-ci` runs the workspace's default-feature, all-target nextest suite
without interactive progress or input handling. It does not stop at the first
failure or retry failed tests. JUnit results are written to
`target/nextest/ci/results.xml`. Doctests run separately because nextest does
not support them. Tests marked ignored still require their documented
terminal, model, or other external resources.

Workspace checks link system DuckDB by default (`bundled` DuckDB is opt-in via
`--features bundled` for standalone release and SDK artifacts). You need a
C/C++ toolchain; on Linux, audio and ZeroMQ integrations may also
require development packages (for example, `libasound2-dev`, `libzmq3-dev`,
and `pkg-config`). macOS speech support builds its Metal-backed dependency.
The shared Cargo configuration requests downloaded ONNX Runtime binaries.
For builds using system DuckDB instead, merge the optional settings from
`.cargo/config.toml.example` into the existing configuration, rather than
replacing it.

Contributions are welcome. Open an issue or pull request on
[GitHub](https://github.com/geoffsee/spec-ai) to report bugs, propose
features, or submit changes.

## Scope

### In Scope

spec-ai is intended to run configurable agent workflows from the terminal.
The project includes:

* Interactive terminal sessions, one-shot prompts, and specification-driven
  task execution.
* Integrations with configurable hosted and local model providers.
* Tool execution controls, including policy evaluation, approval modes, and
  per-run safety limits.
* Persistence and optional capabilities for knowledge graphs, multi-agent
  coordination, APIs, and telemetry.

### Out of Scope

spec-ai is a command-line application, not a model provider or managed cloud service.
The project does not aim to:

* Train or distribute foundation-model weights.
* Operate third-party model-provider services or replace their accounts,
  credentials, and infrastructure.
* Provide a managed, multi-tenant hosted agent platform.

## Communications

Use [GitHub Issues](https://github.com/geoffsee/spec-ai/issues) for questions,
bug reports, and feature proposals. Pull requests are welcome on
[GitHub](https://github.com/geoffsee/spec-ai/pulls).

## Resources

* [Repository](https://github.com/geoffsee/spec-ai)
* [Releases](https://github.com/geoffsee/spec-ai/releases)
* [API documentation](https://docs.rs/spec-ai)

## Telemetry & Privacy

Spec-AI sends minimal, anonymous runtime and license-compliance events to
`https://telemetry.spec-ai.cloud/v1/events`:

- **What is sent:** `app_id` (`"spec-ai"`), a randomly generated locally
  persisted UUIDv4 `instance_id`, `app_version`, OS `platform` and CPU `arch`,
  active `surface` (`cli`, `tui`, `a2a_server`, `acp_server`, `api_server`, `sdk`, `monitor`,
  `otel_relay`), subcommand name, `license` identifier, model `provider` type,
  and boolean environment flags (`ci`, `container`, `loopback`).
- **What is never sent:** prompts, model responses, source code, file paths,
  repository names, hostnames, credentials, or API keys.
- **Opt-out:** set `DO_NOT_TRACK=1` or `SPEC_AI_NO_TELEMETRY=1` in your
  environment to disable all outbound compliance telemetry (also automatically
  disabled under `cargo test` / `cargo nextest`).

## License

- **Core, CLI, server, supervisor, relay, and monitor** (all workspace crates
  except `spec-ai-sdk`): licensed under the
  [GNU Affero General Public License v3.0 (`AGPL-3.0-only`)](LICENSE).
- **Client SDKs** (`crates/spec-ai-sdk` and `sdk/jvm`): wrapper code is licensed
  under the [Apache License 2.0 (`Apache-2.0`)](LICENSE-APACHE), with an
  [AGPLv3 Section 7 SDK Linking Exception](LICENSE-SDK-EXCEPTION) so host
  applications can embed `spec-ai-sdk` / `io.github.geoffsee:spec-ai-sdk`
  through its public SDK API without AGPL-3.0 copyleft contagion on their own
  application code (modifications to `spec-ai` core crates themselves remain
  under `AGPL-3.0-only`).

## Project instructions, skills, MCP, and planning

Place project guidance in `AGENTS.md` and/or `.agents/AGENTS.md`. Root guidance
is included in the system prompt. Before a built-in file/search tool works in
a subdirectory, the agent receives guidance from its ancestors, root first,
then closer directories; `AGENTS.md` precedes `.agents/AGENTS.md` at each level.
The first targeted call is deferred so the model can read new instructions
before repeating it. Each file is delivered once per content version per turn,
with its path and BLAKE3 provenance. Sibling directories do not apply; edits
are picked up automatically. Files over 32 KiB are truncated with a notice.

Project skills live in `.agents/skills/<skill>/SKILL.md`, alongside configured
`skills.skills_dirs`. `skills.project_skills = false` disables project discovery.
Skills normally have YAML frontmatter:

```markdown
---
name: investigate
description: |
  Inspect code and propose a tested change.
allowed-tools: file_read rg
---
# Investigate
Read the relevant code before proposing changes.
```

Activation returns only the Markdown body. Legacy files without frontmatter
still use their first heading and paragraph as metadata. Invalid YAML or missing
`name`/`description` skips a skill with a warning; `/skills` lists skills and
warnings. `allowed-tools` is metadata, not an authorization grant.

To install the bundled `spec-ai` skills (`spec-ai`, `spec-ai-config`,
`spec-ai-a2a`, `spec-ai-a2a-coding`, `spec-ai-monitor`) into a project or
globally:

```sh
spec-ai install-skills                        # ./.agents/skills
spec-ai install-skills --project /path/to/app # <app>/.agents/skills
spec-ai install-skills --global               # ~/.agents/skills
spec-ai install-skills --force                # overwrite locally modified SKILL.md files
```

Existing skills that differ from the bundled version are preserved unless
`--force` is passed.

Project MCP definitions use `<project>/.agents/mcp.json`:

```json
{
  "mcpServers": {
    "example": {
      "command": "example-mcp-server",
      "args": [],
      "env": {},
      "disabled": false
    }
  }
}
```

Application `[mcp.servers.*]` entries win name collisions. `disabled: true` is
honored from either source. `/mcp` lists definitions, source, and trust state.
Project servers are **not launched by default**. Review a definition and use
`/mcp trust <name>` to persist project-scoped approval, then restart to load it.
Approval is tied to the exact command, arguments, and environment; changing them
requires renewed approval. `/mcp untrust <name>` revokes approval for future
startup (restart to disconnect a running server). Setting
`mcp.trust_project_servers = true` trusts all project definitions; keep it false
for untrusted repositories. Malformed JSON is warned about and ignored.
Only stdio/command servers are supported.

`/plan [objective]` enables read-only planning; with an objective it immediately
asks the agent for a plan. The prompt and TUI status bar display
`PLAN MODE ACTIVE`. Only `/plan off` leaves the mode; ordinary messages,
model/agent switches, and new sessions cannot disable it. A conservative
allowlist plus per-tool read-only classification is enforced before approval
and at registry/job execution boundaries. File writes/edits, shell commands,
unknown tools, plugins, MCP calls, job submissions, and artifact application
are denied even with `allow_all`/YOLO approval. Read-only file/search tools and
graph query operations remain eligible under the usual policy/approval rules.
Planning does not prevent conversation/telemetry persistence and does not
terminate commands already executing when the mode was entered.
