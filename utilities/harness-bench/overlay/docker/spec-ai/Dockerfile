FROM ubuntu:24.04

ARG SPEC_AI_VERSION=1.9.0

RUN apt-get update \
    && apt-get install -y --no-install-recommends bash ca-certificates curl git python3 ripgrep \
    && rm -rf /var/lib/apt/lists/*

# The release asset for this CPU, so the image builds on Apple silicon and x86_64 hosts alike.
RUN mkdir -p /opt/spec-ai \
    && case "$(uname -m)" in aarch64) arch=aarch64 ;; x86_64) arch=x86_64 ;; *) echo "unsupported arch" >&2; exit 1 ;; esac \
    && curl -fsSL "https://github.com/geoffsee/spec-ai/releases/download/v${SPEC_AI_VERSION}/spec-ai-v${SPEC_AI_VERSION}-${arch}-unknown-linux-gnu.tar.gz" \
       | tar -xz -C /opt/spec-ai \
    && ln -s /opt/spec-ai/spec-ai /usr/local/bin/spec-ai \
    && spec-ai --version

# blink-code-16M for the tuned profile, so no run downloads it. models.tar.gz must sit next to this
# file; see ../../../README.md for how to make it.
ADD models.tar.gz /opt/spec-ai-cache/
COPY default.config.toml /opt/harness/default.config.toml
COPY run-agent /opt/harness/run-agent
RUN chmod +x /opt/harness/run-agent

ENV HOME=/spec-ai-home
WORKDIR /workspace
