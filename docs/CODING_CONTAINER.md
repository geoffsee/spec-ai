# Coding inside Podman

Chat and specs use the full agent loop: model responses, approved tool calls,
tool results, and follow-up checks. OpenAI-compatible providers stream text and
assemble native tool calls in the same request. Other providers keep their normal
tool-capable generation path. Raw text-stream APIs are not the agent execution API.

The Groq container profile instructs the agent to implement requested applications
on disk and verify them rather than return code examples.

## Start or update

```bash
podman compose -f test.compose.yml build spec-ai
podman compose -f test.compose.yml up -d --force-recreate spec-ai
podman compose -f test.compose.yml exec spec-ai spec-ai
```

Recreating the service stops its running agent session. Keep the named volumes;
do not use `down -v` if you want to preserve your work.

## Development environment

The image includes Node 24/npm, Python/venv/pip, bash, git, curl, ripgrep,
a C/C++ compiler, pkg-config, unzip, and xz. Common tools are ready immediately,
without spending a model turn downloading a JavaScript runtime.

The service runs as the unprivileged `specai` user, with no sudo:

| Location | Named volume | Purpose |
| --- | --- | --- |
| `/workspace` | `spec-ai-workspace` | Projects, dependencies, build outputs |
| `/home/specai` | `spec-ai-home` | User-installed tools and package caches |
| `/data` | `spec-ai-data` | Agent database |

The agent can install additional tools with approved shell calls. npm global
installs go to `$HOME/.local`; `$HOME/.local/bin`, `$HOME/.local/node/bin`, and
`$HOME/.cargo/bin` are on PATH. Use a user-owned virtual environment for Python
packages. System package installation is not granted root privileges.

Shell calls are separate processes. Use `working_dir` and `env` for each call;
changing directories or exporting a variable in one call does not affect the next.
Shell tools close stdin so interactive installers cannot consume TUI input or
wait for an invisible prompt. Use non-interactive installer flags when needed.

## Approvals and verification

The profile retains `[approval] mode = "ask"`. In the TUI, inspect the literal
tool arguments, then press **y** to allow or **n/Esc** to deny. Unknown keys do not
approve. Closing the frontend denies pending requests. The legacy REPL also accepts
y/n in its raw-mode approval flow. Non-interactive ask-mode calls remain denied.
The TUI exports telemetry without printing tracing logs over the screen.
Approval prompts wrap long arguments, such as file contents, so every character
is visible before you approve. In the TUI, `prompt_user` does not read the
terminal; the agent is told to ask its question in the reply instead.
Other CLI modes print tracing logs to stderr, keeping stdout available for output.

To approve all eligible tool calls for one invocation, launch with:

```bash
podman compose -f test.compose.yml exec spec-ai spec-ai --dangerously-allow-all
```

The flag applies to the TUI, legacy REPL, one-shot instructions, and `run` specs,
including supervised worker tool calls. It survives agent, session, and model
changes but does not persist in the config file or override denied tools, policy,
or human-only sensitive-input approvals. `--auto` instead delegates approval to
the model; the two flags cannot be combined.

Try: `Create a React app in /workspace/my-app, install its dependencies, and run
the production build.`

The agent should ask to run file/shell tools, write the project, run the build,
and report the path and observed results. Denial must not trigger a forced retry.
Tools remain subject to profile permissions, policy, and the existing safety budget.
The coding profile allows up to 64 model calls/iterations, 128 tool calls, and
500,000 accumulated tokens per run. Repeated identical tool calls remain bounded
by the default guard, and approvals are not relaxed. Other profiles keep their defaults.

Native calls use the exact function names and schemas sent to the provider.
If the provider rejects a generated call with a tool-validation error, the agent
can request up to two corrections within the same run budget. Rejected payloads
never execute, and corrected calls still require approval. Other provider errors
stop the run; SSE error responses report the provider's message and code rather
than a misleading completion-decoding error.

Verify the image with fresh disposable volumes:

```bash
sh scripts/verify-coding-container.sh localhost/spec-ai:groq
```

This installs React/Vite, builds an application as a non-root user, installs a local
CLI into the user prefix, and confirms projects and tools survive container recreation.
It removes only its own temporary volumes.
