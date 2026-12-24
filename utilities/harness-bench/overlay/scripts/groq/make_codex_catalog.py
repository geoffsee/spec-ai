#!/usr/bin/env python3
"""Write a Codex model catalog that lets Codex drive Groq gpt-oss-120b.

Codex only knows the models it ships with and, for an unknown model, falls back to a prompt that
tells the model to call `apply_patch`. Codex can declare that tool only as a freeform (custom)
tool, which Groq's Responses API rejects, and the model then calls it anyway. This takes the
bundled `gpt-5.5` entry, drops the apply_patch tool, rewrites the three prompt lines that mention
it to say "edit files with shell commands", and turns off the verbosity field Groq rejects.

    python3 scripts/groq/make_codex_catalog.py IMAGE OUT.json
    e.g. harness-bench/codex-cli:0.171.0 runs/groq/.codex-catalog/groq-catalog.json
"""

from __future__ import annotations

import json
import shutil
import subprocess
import sys
from pathlib import Path

MODEL = "openai/gpt-oss-120b"
OLD_EDIT = ("- Use `apply_patch` for manual code edits. Do not create or edit files with `cat` or other shell write "
            "tricks. Formatting commands and bulk mechanical rewrites do not need `apply_patch`.")
NEW_EDIT = "- Edit files with shell commands (for example `python3`, `sed`, or a heredoc)."
OLD_PY = "a simple shell command or `apply_patch` is enough"
NEW_PY = "a simple shell command is enough"


def rewrite(text: str) -> str:
    text = text.replace(OLD_EDIT, NEW_EDIT).replace(OLD_PY, NEW_PY)
    if "apply_patch" in text:
        raise SystemExit("apply_patch still mentioned after rewrite; the bundled prompt changed")
    return text


def main() -> None:
    image, out = sys.argv[1], Path(sys.argv[2])
    engine = shutil.which("podman") or shutil.which("docker")
    raw = subprocess.run(
        [engine, "run", "--rm", "--entrypoint", "sh", "-e", "HOME=/tmp", image, "-c",
         "codex debug models --bundled 2>/dev/null"],
        check=True, capture_output=True, text=True).stdout
    models = json.loads(raw[raw.index("{"):])["models"]
    entry = dict(next(m for m in models if m["slug"] == "gpt-5.5"))
    entry["base_instructions"] = rewrite(entry["base_instructions"])
    entry["model_messages"]["instructions_template"] = rewrite(entry["model_messages"]["instructions_template"])
    entry.pop("apply_patch_tool_type", None)
    entry.update(
        slug=MODEL, display_name="gpt-oss-120b (Groq)", description="gpt-oss-120b on Groq.", upgrade=None,
        additional_speed_tiers=[], service_tiers=[], supports_search_tool=False, input_modalities=["text"],
        context_window=131072, max_context_window=131072, supports_image_detail_original=False, priority=1,
        support_verbosity=False, default_verbosity=None)
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(json.dumps({"models": [entry]}), encoding="utf-8")
    print(out)


if __name__ == "__main__":
    main()
