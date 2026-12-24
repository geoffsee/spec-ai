#!/usr/bin/env bash
# scripts/v2/run.sh for the Groq setup: every harness on Groq openai/gpt-oss-120b behind
# the usage proxy (Claude Code through the LiteLLM bridge in scripts/groq/litellm.yaml).
#
#   scripts/groq/run.sh smoke RUN_NAME [harness-id ...]   # toy-write-file only
#   scripts/groq/run.sh suite RUN_NAME [harness-id ...]   # the 12 score-facing tasks
#
# Results go to runs/groq/RUN_NAME/<harness-id>/; a harness whose results already exist
# is skipped, so a stopped run resumes. JOBS harnesses run at once (default 1).
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"

mode="${1:?usage: run.sh smoke|suite RUN_NAME [harness-id ...]}"
run_name="${2:?usage: run.sh smoke|suite RUN_NAME [harness-id ...]}"
shift 2
case "$mode" in smoke|suite) ;; *) echo "mode must be smoke or suite" >&2; exit 2 ;; esac

: "${GROQ_API_KEY:?GROQ_API_KEY is not set}"
export GROQ_API_KEY
export BENCH_MODEL="${BENCH_MODEL:-openai/gpt-oss-120b}"
export BENCH_FAST_MODEL="${BENCH_FAST_MODEL:-openai/gpt-oss-20b}"
export LITELLM_MASTER_KEY="${LITELLM_MASTER_KEY:-sk-bench-local}"
# Containers reach host loopback through Podman's host-gateway; keep the key-holding
# proxy off the network.
export BENCH_PROXY_LISTEN_HOST="${BENCH_PROXY_LISTEN_HOST:-127.0.0.1}"
JOBS="${JOBS:-1}"

base="runs/${RUNS_DIR:-groq}/$run_name"
logs="$base/logs"
mkdir -p "$logs"

if [ $# -gt 0 ]; then
  ids=("$@")
else
  ids=()
  for f in examples/harnesses/${MANIFESTS:-groq}/*.yaml; do ids+=("$(basename "$f" .yaml)"); done
fi

{
  echo "run=$run_name mode=$mode model=$BENCH_MODEL jobs=$JOBS started=$(date -u +%FT%TZ)"
  echo "git=$(git rev-parse --short HEAD 2>/dev/null || echo none) dirty=$(git status --porcelain 2>/dev/null | wc -l)"
  docker images --format '{{.Repository}}:{{.Tag}} {{.ID}}' | grep 'harness-bench/' | sort
} >> "$logs/conditions.txt"

run_one() {
  local id="$1"
  local out="$base/$id"
  if [ -d "$out/results" ] && [ -n "$(ls -A "$out/results" 2>/dev/null)" ]; then
    echo "$(date -u +%FT%TZ) skip $id (results exist)" >> "$logs/driver.log"
    return 0
  fi
  echo "$(date -u +%FT%TZ) start $id" >> "$logs/driver.log"
  local cmd=(.venv/bin/python -m harness_efficiency_bench.cli --run-root "$out")
  if [ "$mode" = smoke ]; then
    cmd+=(run-task --task examples/tasks/toy-write-file/task.yaml)
  else
    cmd+=(run-suite --tasks-dir examples/tasks --include-tag score-facing)
  fi
  cmd+=(--harness "examples/harnesses/${MANIFESTS:-groq}/$id.yaml" --require-docker-isolation)
  [ "${KEEP_WORKSPACE:-0}" = 1 ] || cmd+=(--delete-workspace)
  PYTHONPATH=src "${cmd[@]}" > "$logs/$id.json" 2> "$logs/$id.stderr"
  echo "$(date -u +%FT%TZ) done $id exit=$?" >> "$logs/driver.log"
}
export -f run_one
export base logs mode

printf '%s\n' "${ids[@]}" | xargs -P "$JOBS" -I{} bash -c 'run_one "$@"' _ {}
echo "$(date -u +%FT%TZ) all done" >> "$logs/driver.log"
