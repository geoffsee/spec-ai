# Harness comparison on Groq

An overlay for [`eishan05/harness-efficiency-bench`](https://github.com/eishan05/harness-efficiency-bench) that runs spec-ai, Aider, pi, Claude Code, OpenCode and Codex on the same tasks against Groq `openai/gpt-oss-120b`, all through the bench's one usage-logging proxy. Results: [`results/2026-12-24-groq-fair.md`](results/2026-12-24-groq-fair.md) (the round to quote), [`results/2026-12-23-groq-r1.md`](results/2026-12-23-groq-r1.md) (stock harnesses, superseded), and the [wiki write-up](https://github.com/geoffsee/spec-ai/wiki/Experiment-v1.9.0-Harness-Comparison). The harnesses do different jobs and the spec-ai profiles were set by the spec-ai side, so this is not a ranking.

This is tooling for measurement, not part of the spec-ai build. Nothing here is compiled or run by CI.

## What is here

| Path | What it is |
|---|---|
| `overlay/docker/spec-ai/` | Image for spec-ai (`Dockerfile`, `run-agent`, the v1.9.0 first-run `default.config.toml`). `SPEC_AI_PROFILE=default` runs the template, `limits` raises only the safety limits, `tuned` adds the rest of the tuned profile described in the wiki page. |
| `overlay/scripts/gen_groq_manifests.py` | Generates one manifest per harness into `examples/harnesses/groq/`. `GROQ_ROUND=fair` writes `examples/harnesses/groq-fair/` instead (retries on, Aider test loop on, `limits` profile, Codex with a custom catalog). |
| `overlay/scripts/groq/run.sh`, `litellm.yaml` | Runner (`smoke` or `suite`; `MANIFESTS` and `RUNS_DIR` select the round) and the LiteLLM config Claude Code needs, because Groq has no Anthropic Messages endpoint. |
| `overlay/scripts/groq/make_codex_catalog.py` | Builds the Codex model catalog (bundled `gpt-5.5` entry, `apply_patch` removed) used by the fair round. |
| `patches/usage-proxy-drop-request-fields.patch` | Adds a `drop_request_fields` option to the bench's usage proxy. Codex's Responses requests carry fields Groq rejects. Each drop is recorded in the trace. Also adds `retry_on` / `max_retries`: a request is retried when the response (including SSE `event: error` / `response.failed`) contains a marker such as `tool_use_failed`. Retries are logged as `retried:N` in the proxy's own `.harness-usage-proxy.jsonl`, and rejected attempts carry no usage. |
| `patches/opencode-groq-provider.patch` | Adds a native Groq provider branch to the bench's OpenCode image, because its OpenRouter provider sends a `usage` field Groq rejects. |
| `patches/aider-auto-test.patch` | Lets the Aider image run the task's test command (`AIDER_TEST_CMD`) with `--auto-test`. Without it Aider never runs a command. |
| `results/` | Pooled numbers from the runs. Raw traces are not kept here. |

## Reproducing

Needs Docker or Podman, `uv`, and `GROQ_API_KEY`. Tested with Podman on Apple silicon.

```sh
git clone https://github.com/eishan05/harness-efficiency-bench && cd harness-efficiency-bench
git checkout 6535691                      # the commit the patches were made against
H=/path/to/spec-ai/utilities/harness-bench
git apply "$H"/patches/*.patch
cp -R "$H"/overlay/* .

# spec-ai image. models.tar.gz holds the blink-code-16M cache (run spec-ai once with local
# embeddings so it is downloaded), laid out as models/models--minishlab--blink-code-16M/...
tar czf docker/spec-ai/models.tar.gz -C ~/.spec-ai models
docker build -t harness-bench/spec-ai:1.9.0 docker/spec-ai

# The other harness images build from the bench's own docker/ directories.
# Then:
uv run --with pyyaml python scripts/gen_groq_manifests.py
uvx --python 3.12 --from 'litellm[proxy]' litellm --config scripts/groq/litellm.yaml \
    --host 127.0.0.1 --port 4000 &         # Claude Code only; set LITELLM_MASTER_KEY first
JOBS=2 scripts/groq/run.sh suite r1        # stock round; or: scripts/groq/run.sh smoke s1

# Fair round (3 repeats). Codex needs its catalog first:
python3 scripts/groq/make_codex_catalog.py
GROQ_ROUND=fair uv run --with pyyaml python scripts/gen_groq_manifests.py
for r in f1 f2 f3; do MANIFESTS=groq-fair RUNS_DIR=groq-fair JOBS=2 scripts/groq/run.sh suite $r; done
.venv/bin/python scripts/v2/pool.py runs/groq-fair/f1 runs/groq-fair/f2 runs/groq-fair/f3
```

`JOBS=2` stays inside Groq's `250k` tokens-per-minute limit for this account; raise it only if yours is higher.

## Caveats

- The default-profile `run-agent` reduces the template's `denied_tools` to `["audio_transcribe"]`. As shipped, the template's default agent refuses to write files, so no task could be attempted.
- Codex `0.171` cannot run `gpt-oss-120b` on Groq properly: the model calls `apply_patch`, which Codex can only declare as a freeform tool, and Groq rejects that declaration. The fair round's catalog workaround runs but solves 5/36 because the model emits array-valued `exec_command.cmd`, which Groq also rejects. Its row records that, it is not an efficiency figure.
- Retried arms are lower bounds on spend: rejected attempts have no usage record.
- The fair round is 3 repeats of 12 small tasks. See the wiki page's Limitations before quoting them.
