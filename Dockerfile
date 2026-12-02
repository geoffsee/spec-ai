# Build spec-ai with an OpenAI-compatible provider for Groq.
FROM python:3.12-slim AS ocr-export
RUN apt-get update && apt-get install -y --no-install-recommends git curl ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && pip install --no-cache-dir torch torchvision --index-url https://download.pytorch.org/whl/cpu \
    && pip install --no-cache-dir onnx huggingface-hub
WORKDIR /export
RUN git clone --depth 1 https://huggingface.co/nvidia/nemotron-ocr-v2 source
# Keep checkpoint downloads cached independently from exporter changes.
RUN python -c "from huggingface_hub import snapshot_download; snapshot_download('nvidia/nemotron-ocr-v2', allow_patterns=['v2_english/*'], local_dir='/export/checkpoints')"
COPY scripts/export_nemotron_ocr_v2.py /export/export.py
RUN python /export/export.py --source /export/source --checkpoints /export/checkpoints/v2_english --output /export/onnx

FROM rust:1-bookworm AS builder
RUN apt-get update && apt-get install -y --no-install-recommends \
    build-essential ca-certificates clang cmake curl libasound2-dev libssl-dev libzmq3-dev pkg-config \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /build
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    cargo fetch --locked && \
    cp -R /usr/local/cargo/registry/src/*/async-openai-0.40.3 /opt/async-openai && \
    sed -i '/pub enum ServiceTier {/,/^}/s/    Priority,/    Priority,\n    #[serde(rename = "on_demand")]\n    OnDemand,/' \
    /opt/async-openai/src/types/chat/chat_.rs && \
    printf '\n[patch.crates-io]\nasync-openai = { path = "/opt/async-openai" }\n' >> Cargo.toml
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/build/target \
    cargo build --release -p spec-ai -p spec-ai-otel-relay --features bundled && \
    cp /build/target/release/spec-ai /opt/spec-ai && \
    cp /build/target/release/spec-ai-otel-relay /opt/spec-ai-otel-relay

FROM node:24-bookworm-slim AS runtime
RUN apt-get update && apt-get install -y --no-install-recommends \
    bash build-essential ca-certificates curl git pkg-config procps \
    python3 python3-pip python3-venv ripgrep unzip xz-utils \
    libasound2 libgcc-s1 libssl3 libgomp1 libzmq5 \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --create-home --uid 10001 specai
COPY --from=builder /opt/spec-ai /usr/local/bin/spec-ai
COPY --from=builder /opt/spec-ai-otel-relay /usr/local/bin/spec-ai-otel-relay
COPY --from=ocr-export /export/onnx /opt/nemotron-ocr
COPY --from=ocr-export /export/source/LICENSE /opt/nemotron-ocr/LICENSE
COPY utilities/container/spec-ai.groq.toml /etc/spec-ai/config.toml
ENV OPENAI_API_BASE=https://api.groq.com/openai/v1
ENV NEMOTRON_OCR_MODEL_DIR=/opt/nemotron-ocr
ENV HOME=/home/specai
ENV NPM_CONFIG_PREFIX=/home/specai/.local
ENV PATH=/home/specai/.local/bin:/home/specai/.local/node/bin:/home/specai/.cargo/bin:$PATH
WORKDIR /workspace
RUN mkdir -p /data /workspace /home/specai/.local/bin \
    && chown specai:specai /data /workspace \
    && chown -R specai:specai /home/specai
VOLUME ["/data", "/workspace", "/home/specai"]
USER specai
ENTRYPOINT ["spec-ai"]
CMD ["--config", "/etc/spec-ai/config.toml", "--mode", "legacy"]
