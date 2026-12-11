#!/bin/sh
# Exercise a fresh, non-root coding workspace and persistence across recreation.
set -eu
engine=${CONTAINER_ENGINE:-podman}
image=${1:-localhost/spec-ai:groq}
workspace="spec-ai-coding-check-work-$$"
home="spec-ai-coding-check-home-$$"
cleanup() {
    "$engine" volume rm "$workspace" "$home" >/dev/null 2>&1 || true
}
trap cleanup EXIT HUP INT TERM
"$engine" volume create "$workspace" >/dev/null
"$engine" volume create "$home" >/dev/null

"$engine" run --rm --entrypoint sh \
    -v "$workspace:/workspace" -v "$home:/home/specai" "$image" -ec '
    test "$(id -u)" != 0
    test -w /workspace
    test -w "$HOME"
    node --version
    npm --version
    for tool in git curl rg python3 cc; do command -v "$tool"; done
    cd /workspace
    printf "%s\n" "{\"type\":\"module\",\"scripts\":{\"build\":\"vite build\"},\"dependencies\":{\"react\":\"^19.0.0\",\"react-dom\":\"^19.0.0\",\"vite\":\"^7.0.0\"}}" > package.json
    printf "%s\n" "<div id=\"root\"></div><script type=\"module\" src=\"/App.jsx\"></script>" > index.html
    printf "%s\n" "import React from \"react\"; import {createRoot} from \"react-dom/client\"; createRoot(document.getElementById(\"root\")).render(<h1>Created by spec-ai</h1>);" > App.jsx
    npm install --ignore-scripts --no-audit --no-fund
    npm run build
    test -s dist/index.html
    mkdir tool
    printf "%s\n" "{\"name\":\"agent-check-tool\",\"version\":\"1.0.0\",\"bin\":{\"agent-check-tool\":\"cli.js\"}}" > tool/package.json
    printf "%s\n" "#!/usr/bin/env node" "console.log(\"PERSISTENT_TOOL_OK\")" > tool/cli.js
    cd tool
    npm pack --quiet
    npm install --global --ignore-scripts --no-audit --no-fund ./agent-check-tool-1.0.0.tgz
    agent-check-tool
    printf "Fresh React install and build passed as uid %s\n" "$(id -u)"
'

"$engine" run --rm --entrypoint sh \
    -v "$workspace:/workspace" -v "$home:/home/specai" "$image" -ec '
    test "$(id -u)" != 0
    test -s /workspace/App.jsx
    test -s /workspace/dist/index.html
    agent-check-tool
    printf "Project and user-installed tools survived container recreation\n"
'
