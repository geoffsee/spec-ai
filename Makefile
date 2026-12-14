.DEFAULT_GOAL := help

# Faster local release builds (override on CLI if you want full fat LTO).
RELEASE_ENV := CARGO_PROFILE_RELEASE_LTO=thin CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16
ifeq ($(shell uname -s),Linux)
  ifneq ($(wildcard /usr/lib/gcc),)
    export GCC_EXEC_PREFIX ?= /usr/lib/gcc/
  endif
endif
BINS := -p spec-ai -p spec-ai-otel-relay -p spec-ai-monitor
SKILL_FLAGS := $(if $(FORCE),--force,)
COV_CRATES ?= spec-ai-core spec-ai-cli spec-ai-monitor
COV_PKG_FLAGS := $(foreach c,$(or $(CRATES),$(COV_CRATES)),-p $(c))
COV_FLAGS := --locked --ignore-filename-regex 'tests?\.rs$$' \
	$(if $(MIN),--fail-under-lines $(MIN),) \
	$(if $(MISSING),--show-missing-lines,) \
	$(if $(HTML),--html --open,) \
	$(ARGS)

.PHONY: help build build-bundled install install-bundled install-skills monitor fmt fmt-check lint test test-ci cov cov-html cov-setup clean

help: ## Show available targets
	@awk 'BEGIN {FS = ":.*## "} /^[a-zA-Z0-9_-]+:.*## / {printf "  %-18s %s\n", $$1, $$2}' $(MAKEFILE_LIST)

build: ## Build release binaries (spec-ai, otel-relay, monitor) using system DuckDB
	$(RELEASE_ENV) cargo build --release --locked $(BINS)

build-bundled: ## Build release binaries with bundled DuckDB
	$(RELEASE_ENV) cargo build --release --locked -p spec-ai --features bundled
	$(RELEASE_ENV) cargo build --release --locked -p spec-ai-otel-relay -p spec-ai-monitor

install: ## Install spec-ai, otel-relay, and monitor into ~/.cargo/bin (system DuckDB)
	$(RELEASE_ENV) cargo install --path crates/spec-ai --locked
	$(RELEASE_ENV) cargo install --path crates/spec-ai-otel-relay --locked
	$(RELEASE_ENV) cargo install --path crates/spec-ai-monitor --locked

install-bundled: ## Install spec-ai (bundled DuckDB), otel-relay, and monitor into ~/.cargo/bin
	$(RELEASE_ENV) cargo install --path crates/spec-ai --features bundled --locked
	$(RELEASE_ENV) cargo install --path crates/spec-ai-otel-relay --locked
	$(RELEASE_ENV) cargo install --path crates/spec-ai-monitor --locked

install-skills: ## Install bundled spec-ai skills globally into ~/.agents/skills (FORCE=1 to overwrite)
	cargo run --locked -p spec-ai -- install-skills --global $(SKILL_FLAGS)

monitor: ## Run spec-ai-monitor locally (http://127.0.0.1:41537)
	cargo run --locked -p spec-ai-monitor

fmt: ## Format all workspace crates
	cargo fmt --all

fmt-check: ## Check formatting across workspace
	cargo fmt-check

lint: ## Run workspace clippy lints (-D warnings)
	cargo lint

test: ## Run fast unit tests for core, cli, and monitor
	cargo test --locked -p spec-ai-core -p spec-ai-cli -p spec-ai-monitor

test-ci: ## Run full workspace CI test suite via nextest
	cargo test-ci

cov: ## Run scoped local coverage via cargo-llvm-cov + nextest (CRATES="...", MIN=80, MISSING=1, HTML=1, ARGS="...")
	cargo llvm-cov nextest $(COV_PKG_FLAGS) $(COV_FLAGS)

cov-html: ## Generate and open HTML coverage report for scoped crates (CRATES="...")
	$(MAKE) cov HTML=1

cov-setup: ## Install llvm-tools-preview, cargo-llvm-cov, and cargo-nextest
	rustup component add llvm-tools-preview
	cargo install cargo-llvm-cov cargo-nextest --locked

clean: ## Clean Cargo build artifacts
	cargo clean
