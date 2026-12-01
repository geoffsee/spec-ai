# Podman with Groq

The Docker setup reads `GROQ_API_KEY` from `.env.secrets` at container runtime. The secret file is excluded from the build context and is not copied into the image.

## Build

```bash
podman build -t spec-ai:groq .
```

## Play in the interactive REPL

```bash
podman run --rm -it \
  --env-file .env.secrets \
  -v spec-ai-data:/data \
  spec-ai:groq
```

Type messages at the prompt. Use `/help` for commands and `/quit` to exit. The named volume preserves the agent database between runs.

## Run one instruction

```bash
podman run --rm \
  --env-file .env.secrets \
  -v spec-ai-data:/data \
  spec-ai:groq \
  --config /etc/spec-ai/config.toml \
  --output-format harmony \
  "Say hello and tell me one interesting fact about Rust."
```

To use the neocortex engine instead of Groq, append `--engine neocortex` to the command. In that mode, no model API key is needed.

## Configuration

The build exports Nemotron OCR v2 to ONNX and bundles the English OCR models at `/opt/nemotron-ocr`. This one-time export stage requires substantial time and disk space. Runtime OCR uses `ort` on CPU and needs neither Python nor an NVIDIA GPU. The container uses `../utilities/docker`, Groq's OpenAI-compatible endpoint, and the `openai/gpt-oss-120b` model. Edit that file before rebuilding to change the model or agent settings. It intentionally disables OpenAI embeddings and fast-model delegation. The build also applies a small local patch to `async-openai` so it accepts Groq's `on_demand` service-tier response.

