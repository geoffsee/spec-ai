# Harness comparison on Groq

An overlay for [`eishan05/harness-efficiency-bench`](https://github.com/eishan05/harness-efficiency-bench) that runs spec-ai, Aider, pi, Claude Code, OpenCode and Codex on the same tasks against Groq `openai/gpt-oss-120b`, all through the bench's one usage-logging proxy. Results of the first run: [`results/2026-12-23-groq-r1.md`](results/2026-12-23-groq-r1.md) and the [wiki write-up](https://github.com/geoffsee/spec-ai/wiki/Experiment-v1.9.0-Groq-Harness-Comparison).

This is tooling for measurement, not part of the spec-ai build. Nothing here is compiled or run by CI.

## What is here

| Path | What it is |
|---|---|
| `overlay/docker/spec-ai/` | Image for spec-ai (`Dockerfile`, `run-agent`, the v1.9.0 first-run `default.config.toml`). `SPEC_AI_PROFILE=default` runs the template, `tuned` runs the tuned profile described in the wiki page. |
| `overlay/scripts/gen_groq_manifests.py` | Generates one manifest per harness into `examples/harnesses/groq/`. |
| `overlay/scripts/groq/run.sh`, `litellm.yaml` | Runner (`smoke` or `suite`) and the LiteLLM config Claude Code needs, because Groq has no Anthropic Messages endpoint. |
| `patches/usage-proxy-drop-request-fields.patch` | Adds a `drop_request_fields` option to the bench's usage proxy. Codex's Responses requests carry fields Groq rejects. Each drop is recorded in the trace. |
| `patches/opencode-groq-provider.patch` | Adds a native Groq provider branch to the bench's OpenCode image, because its OpenRouter provider sends a `usage` field Groq rejects. |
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
JOBS=2 scripts/groq/run.sh suite r1        # or: scripts/groq/run.sh smoke s1
.venv/bin/python scripts/v2/pool.py runs/groq/r1
```

`JOBS=2` stays inside Groq's `250k` tokens-per-minute limit for this account; raise it only if yours is higher.

## Caveats

- The default-profile `run-agent` reduces the template's `denied_tools` to `["audio_transcribe"]`. As shipped, the template's default agent refuses to write files, so no task could be attempted.
- Codex `0.171` cannot run `gpt-oss-120b` on Groq: the model calls `apply_patch`, which Codex can only declare as a freeform tool, and Groq rejects that declaration. It is included to record that, not to produce a number.
- The numbers are one run of 12 small tasks. See the wiki page's Limitations before quoting them.
