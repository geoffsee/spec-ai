#!/usr/bin/env python3
"""Write the v2 harness manifests (examples/harnesses/v2/*.yaml).

v2 runs every harness on one model through OpenCode Go, behind the usage proxy:

- The proxy holds the real key (OPENCODE_GO_API_KEY). Containers get a placeholder
  in BENCH_API_KEY, and the proxy swaps in the real key on every request.
- The proxy adds one x-opencode-session per task run (Go requires a stable one) and
  records per-call usage normalized across the OpenAI, Anthropic and Gemini formats.
- BENCH_MODEL names the model (default run: deepseek-v4.1-flash).

Existing harnesses keep their v1 OpenRouter manifest's Docker settings; only the
image tag, the provider plumbing and the environment change. New harnesses are
defined below. Rerun after changing a pin:

    python3 scripts/gen_v2_manifests.py
"""

from __future__ import annotations

import copy
import os
import re
from pathlib import Path

import yaml

ROOT = Path(__file__).resolve().parents[1]
V1 = ROOT / "examples" / "harnesses"
# GROQ_ROUND=fair writes a second set of manifests (examples/harnesses/groq-fair) for the follow-up
# round: the proxy resends requests Groq rejects with tool_use_failed, Aider runs the task's tests,
# spec-ai gains a "limits" profile, and Codex runs on a custom model catalog.
FAIR = os.environ.get("GROQ_ROUND") == "fair"
OUT = V1 / ("groq-fair" if FAIR else "groq")
CODEX_CATALOG_DIR = ROOT / "runs" / "groq" / ".codex-catalog"
GROQ = "https://api.groq.com/openai"
# Groq has no Anthropic Messages endpoint; Claude Code goes through a local LiteLLM
# bridge (scripts/groq/litellm.yaml) that translates to Groq's chat completions.
LITELLM = "http://127.0.0.1:4000"

BENCH_PASSTHROUGH = ["BENCH_MODEL", "BENCH_CONTEXT_WINDOW", "BENCH_MAX_OUTPUT_TOKENS"]
REQUIRED = ["GROQ_API_KEY", "BENCH_MODEL"]


def dockerfile_version(directory: str) -> str:
    text = (ROOT / "docker" / directory / "Dockerfile").read_text(encoding="utf-8")
    match = re.search(r"^ARG [A-Z_]*_VERSION=(\S+)$", text, re.MULTILINE)
    if not match:
        raise SystemExit(f"no ARG *_VERSION in docker/{directory}/Dockerfile")
    return match.group(1)


def proxy(fmt: str, base_url_env: list[str], api_key_env: list[str] | None = None, *, agent: str, **extra) -> dict:
    upstream = {
        "openai": f"{GROQ}/v1",
        "openai_host": GROQ,  # harnesses that append v1/... themselves
        "anthropic": LITELLM,
    }[fmt]
    config = {
        "enabled": True,
        "protocol": {"anthropic": "anthropic_compatible"}.get(fmt, "openai_compatible"),
        "upstream_base_url": upstream,
        "upstream_api_key_env": "LITELLM_MASTER_KEY" if fmt == "anthropic" else "GROQ_API_KEY",
        "client_api_key": "proxy-holds-the-key",
        "base_url_env": base_url_env,
        "api_key_env": api_key_env or ["BENCH_API_KEY"],
        "inject_headers": {"User-Agent": f"{agent} (harness-efficiency-bench)"},
        "trace_path": "../.harness-usage-proxy.jsonl",
        "prefer": True,  # the proxy is the measurement path, whatever the harness reports
    }
    config.update(extra)
    return config


# v1-derived harnesses: (v1 manifest stem, docker dir, image name, proxy format,
# base URL env vars, extra passthrough to keep).
FROM_V1 = [
    ("aider-docker-openrouter", "aider", "aider", "openai", ["BENCH_BASE_URL"]),
    ("goose-docker-openrouter", "goose", "goose", "openai_host", ["BENCH_BASE_URL"]),
    ("hermes-agent-docker-openrouter", "hermes-agent", "hermes-agent", "openai", ["BENCH_BASE_URL"]),
    ("kilo-docker-openrouter", "kilo", "kilo", "openai", ["BENCH_BASE_URL"]),
    ("kimi-code-docker-openrouter", "kimi-code", "kimi-code", "openai", ["BENCH_BASE_URL", "KIMI_BASE_URL"]),
    ("nanobot-docker-openrouter", "nanobot", "nanobot", "openai", ["BENCH_BASE_URL"]),
    ("openclaw-docker-openrouter", "openclaw", "openclaw", "openai", ["BENCH_BASE_URL"]),
    ("opencode-docker-openrouter", "opencode", "opencode", "openai", ["BENCH_BASE_URL"]),
    ("qwen-code-docker-openrouter", "qwen-code", "qwen-code", "openai", ["BENCH_BASE_URL", "QWEN_BASE_URL"]),
]


def from_v1(stem: str, directory: str, image: str, fmt: str, base_url_env: list[str]) -> dict:
    manifest = yaml.safe_load((V1 / f"{stem}.yaml").read_text(encoding="utf-8"))
    version = dockerfile_version(directory)
    harness = stem.replace("-docker-openrouter", "")
    manifest["id"] = f"{harness}-go"
    manifest["model"] = "${BENCH_MODEL}"
    config = manifest["config"]
    config["docker_image"] = f"harness-bench/{image}:{version}"
    config["cli_version"] = version
    keep = [k for k in config.get("docker_env_passthrough", []) if not k.startswith("OPENROUTER_")]
    keep = [k for k in keep if k not in base_url_env]  # the proxy sets these
    config["docker_env_passthrough"] = BENCH_PASSTHROUGH + keep
    config["required_env"] = list(REQUIRED)
    trace = config.setdefault("trace", {})
    trace["proxy"] = proxy(fmt, base_url_env, agent=f"{harness}/{version}")
    return manifest


def docker_config(image: str, version: str, home: str, *, version_command: list[str], parser: str, prx: dict,
                  passthrough: list[str] | None = None, home_tmpfs: str = "size=512m") -> dict:
    return {
        "backend": "docker",
        "docker_image": f"harness-bench/{image}:{version}",
        "docker_network": "bridge",
        "docker_workspace": "/workspace",
        "docker_user": "host",
        "docker_memory": "4g",
        "docker_cpus": "2",
        "docker_read_only": True,
        "docker_home": home,
        "docker_tmpfs": ["/tmp:exec,size=2g,mode=1777", f"{home}:exec,{home_tmpfs}"],
        "docker_env_passthrough": BENCH_PASSTHROUGH + (passthrough or []),
        "required_env": list(REQUIRED),
        "cli_version": version,
        "version_command": version_command,
        "trace": {"parser": parser, "proxy": prx},
    }


def agent_cli(harness_id: str, config: dict) -> dict:
    return {
        "id": harness_id,
        "adapter": "docker_agent_cli",
        "model": "${BENCH_MODEL}",
        "timeout_sec": 900,
        "trace_mode": "structured",
        "command": ["/opt/harness/run-agent", "{prompt_file}"],
        "pricing": {},
        "permissions": {"sandbox": "docker-container"},
        "capabilities": ["docker_isolation"],
        "config": config,
    }


def claude_code() -> dict:
    manifest = yaml.safe_load((V1 / "claude-code-docker-openrouter.yaml").read_text(encoding="utf-8"))
    version = dockerfile_version("claude-code")
    manifest["id"] = "claude-code-go"
    manifest["model"] = "${BENCH_MODEL}"
    config = manifest["config"]
    config.pop("openrouter_base_url", None)
    config["auth_mode"] = "gateway"
    config["gateway_base_url"] = LITELLM
    config["gateway_api_key_env"] = "BENCH_API_KEY"
    config["gateway_model_env"] = "BENCH_MODEL"
    config["docker_image"] = f"harness-bench/claude-code:{version}"
    config["cli_version"] = version
    config["docker_env_passthrough"] = BENCH_PASSTHROUGH + ["CLAUDE_MAX_BUDGET_USD"]
    config["required_env"] = list(REQUIRED) + ["LITELLM_MASTER_KEY"]
    config["trace"] = {"proxy": proxy("anthropic", ["ANTHROPIC_BASE_URL"], ["ANTHROPIC_AUTH_TOKEN", "BENCH_API_KEY"],
                                      agent=f"claude-code/{version}")}
    return manifest


def codex() -> dict:
    manifest = yaml.safe_load((V1 / "codex-docker-openrouter.yaml").read_text(encoding="utf-8"))
    version = dockerfile_version("codex-cli")
    manifest["id"] = "codex-go"
    manifest["model"] = "${BENCH_MODEL}"
    # A string command runs under /bin/sh -lc in the container, so the proxy's
    # BENCH_BASE_URL is expanded there ({{ }} escapes the bench's own templating).
    manifest["command"] = (
        "codex exec --json"
        " -c 'model_provider=\"bench\"'"
        " -c 'model_providers.bench.name=\"Bench\"'"
        " -c \"model_providers.bench.base_url=\\\"${{BENCH_BASE_URL}}\\\"\""
        " -c 'model_providers.bench.env_key=\"BENCH_API_KEY\"'"
        " -c 'model_providers.bench.wire_api=\"responses\"'"
        " -c 'model_reasoning_summary=\"none\"' -c 'web_search=\"disabled\"'"
        " -c features.multi_agent=false -c include_apply_patch_tool=true"
        " --sandbox danger-full-access --skip-git-repo-check"
        " --model \"${{BENCH_MODEL}}\" -"
    )
    config = manifest["config"]
    config["docker_image"] = f"harness-bench/codex-cli:{version}"
    config["cli_version"] = version
    config["docker_env_passthrough"] = list(BENCH_PASSTHROUGH)
    config["required_env"] = list(REQUIRED)
    config["trace"] = {"proxy": proxy("openai", ["BENCH_BASE_URL"], agent=f"codex/{version}")}
    config["trace"]["proxy"]["drop_request_fields"] = ["client_metadata", "include"]
    return manifest


def new_harnesses() -> list[dict]:
    manifests = []
    v = dockerfile_version("pi")
    manifests.append(agent_cli("pi-go", docker_config(
        "pi", v, "/pi-home", version_command=["pi", "--version"], parser="generic_json",
        prx=proxy("openai", ["BENCH_BASE_URL"], agent=f"pi/{v}"))))
    v = dockerfile_version("crush")
    manifests.append(agent_cli("crush-go", docker_config(
        "crush", v, "/crush-home", version_command=["crush", "--version"], parser="none",
        prx=proxy("openai", ["BENCH_BASE_URL"], agent=f"crush/{v}"))))
    v = dockerfile_version("mini-swe-agent")
    manifests.append(agent_cli("mini-swe-agent-go", docker_config(
        "mini-swe-agent", v, "/mini-home",
        version_command=["python", "-c", "import minisweagent; print(minisweagent.__version__)"],
        parser="none", prx=proxy("openai", ["BENCH_BASE_URL"], agent=f"mini-swe-agent/{v}"))))
    v = dockerfile_version("grok-build")
    manifests.append(agent_cli("grok-build-go", docker_config(
        "grok-build", v, "/grok-home", version_command=["grok", "--version"], parser="generic_json",
        prx=proxy("openai", ["BENCH_BASE_URL"], agent=f"grok-build/{v}"), passthrough=["GROK_OUTPUT_FORMAT"])))
    v = dockerfile_version("antigravity")
    manifests.append(agent_cli("antigravity-cli-go", docker_config(
        "antigravity-cli", v, "/antigravity-home", version_command=["agy", "--version"], parser="generic_json",
        prx=proxy("gemini", ["GOOGLE_GEMINI_BASE_URL"], agent=f"antigravity-cli/{v}", force_model="${BENCH_MODEL}",
                  gemini_tool_results_as_user=True),
        passthrough=["AGY_MODEL"], home_tmpfs="size=512m,uid=1000,gid=1000")))
    # DeepSeek Harness talks Anthropic Messages (dsh appends /v1/messages to
    # DEEPSEEK_BASE_URL). Two surfaces: the headless CLI (product defaults) and the
    # SDK's minimal profile (what the repo's BENCHMARK.md recommends).
    v = dockerfile_version("deepseek-harness")
    for harness_id, profile in (("deepseek-harness-go", "headless"), ("deepseek-harness-minimal-go", "sdk-minimal")):
        manifest = agent_cli(harness_id, docker_config(
            "deepseek-harness", v, "/dsh-home",
            version_command=["python", "-c", "import importlib.metadata as m; print(m.version('deepseek-harness-sdk'))"],
            parser="none", prx=proxy("anthropic", ["DEEPSEEK_BASE_URL"], agent=f"deepseek-harness/{v}"),
            passthrough=["DSH_BENCH_PROFILE"], home_tmpfs="size=1g"))
        manifest["env"] = {"DSH_BENCH_PROFILE": profile}
        manifests.append(manifest)
    # Freehand (microsoft/FreeHand): minimal runtime prompt (~200 words), one bash tool,
    # model-editable transcript. Talks OpenAI-compatible Chat Completions via BENCH_BASE_URL.
    v = dockerfile_version("freehand")
    manifests.append(agent_cli("freehand-go", docker_config(
        "freehand", v, "/freehand-home", version_command=["freehand", "--version"], parser="none",
        prx=proxy("openai", ["BENCH_BASE_URL"], agent=f"freehand/{v}"))))
    return manifests


def spec_ai() -> list[dict]:
    v = dockerfile_version("spec-ai")
    manifests = []
    for profile in (("default", "limits", "tuned") if FAIR else ("default", "tuned")):
        manifest = agent_cli(f"spec-ai-{profile}-go", docker_config(
            "spec-ai", v, "/spec-ai-home", version_command=["spec-ai", "--version"], parser="none",
            prx=proxy("openai", ["BENCH_BASE_URL"], agent=f"spec-ai/{v}"),
            passthrough=["SPEC_AI_PROFILE", "BENCH_FAST_MODEL"], home_tmpfs="size=1g"))
        manifest["env"] = {"SPEC_AI_PROFILE": profile}
        manifests.append(manifest)
    return manifests


def fair_round(manifests: list[dict]) -> list[dict]:
    out = []
    for manifest in manifests:
        if manifest["id"] == "codex-go":
            # Stock Codex cannot run gpt-oss on Groq at all (it must declare apply_patch as a custom tool).
            manifest["id"] = "codex-catalog-go"
            manifest["command"] = manifest["command"].replace(
                "codex exec --json", "codex exec --json -c 'model_catalog_json=\"/cat/groq-catalog.json\"'", 1
            ).replace(" -c include_apply_patch_tool=true", "")
            manifest["config"]["docker_mounts"] = [f"{CODEX_CATALOG_DIR}:/cat:ro"]
        if manifest["id"].startswith("aider"):
            manifest["config"]["docker_env_passthrough"].append("AIDER_TEST_CMD")
            manifest.setdefault("env", {})["AIDER_TEST_CMD"] = "python3 -m unittest discover -s tests"
        proxy_cfg = manifest["config"].get("trace", {}).get("proxy")
        if proxy_cfg:
            proxy_cfg["retry_on"] = ["tool_use_failed"]
            proxy_cfg["max_retries"] = 4
        out.append(manifest)
    return out


def main() -> None:
    OUT.mkdir(parents=True, exist_ok=True)
    wanted_v1 = [spec for spec in FROM_V1 if spec[0] in {"aider-docker-openrouter", "opencode-docker-openrouter"}]
    v = dockerfile_version("pi")
    pi = [agent_cli("pi-go", docker_config(
        "pi", v, "/pi-home", version_command=["pi", "--version"], parser="generic_json",
        prx=proxy("openai", ["BENCH_BASE_URL"], agent=f"pi/{v}")))]
    manifests = [from_v1(*spec) for spec in wanted_v1] + [claude_code(), codex()] + pi + spec_ai()
    if FAIR:
        manifests = fair_round(manifests)
    for manifest in manifests:
        manifest["id"] = manifest["id"].removesuffix("-go") + "-groq"
        if manifest["id"] == "opencode-groq":
            manifest["config"]["docker_env_passthrough"].append("OPENCODE_BENCH_PROVIDER")
            manifest.setdefault("env", {})["OPENCODE_BENCH_PROVIDER"] = "groq"
        # Podman rejects uid=/gid= on tmpfs mounts.
        tmpfs = manifest["config"].get("docker_tmpfs", [])
        for i, entry in enumerate(tmpfs):
            path, _, opts = entry.partition(":")
            kept = [o for o in opts.split(",") if o and not o.startswith(("uid=", "gid=", "mode="))]
            tmpfs[i] = f"{path}:{','.join(kept + ['mode=1777'])}"
    header = "# Generated by scripts/gen_groq_manifests.py; edit that script, not this file.\n"
    for manifest in manifests:
        path = OUT / f"{manifest['id']}.yaml"
        path.write_text(header + yaml.safe_dump(manifest, sort_keys=False, width=120), encoding="utf-8")
        print(path.relative_to(ROOT))


if __name__ == "__main__":
    main()
