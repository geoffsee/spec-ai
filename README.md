# Welcome to the spec-ai Project!

spec-ai is a Rust CLI for running AI agents and structured task specifications.
It supports interactive terminal sessions and one-shot commands, with
configurable model providers and tool execution controls.

The project focuses on making agent behavior configurable and observable.
Users can configure policy and approval controls for tool execution, persist
agent state, and enable capabilities such as a knowledge graph, multi-agent
coordination, and an HTTP API.

## Getting Started

You will need the Rust toolchain specified in [`rust-toolchain.toml`](rust-toolchain.toml).
To build and inspect the CLI from a checkout:

```sh
git clone https://github.com/geoffsee/spec-ai.git
cd spec-ai
cargo run -p spec-ai --features bundled -- --help
```

The `bundled` feature builds DuckDB into the CLI. Without it, you need a
compatible system DuckDB installation.

Before starting an agent, configure a supported model provider and its
credentials. For example, create `my-config.toml`:

```toml
[model]
provider = "openai"
model_name = "gpt-5"
api_key_source = "env:OPENAI_API_KEY"
```

Then set the API key and start a session:

```sh
export OPENAI_API_KEY="your-api-key"
cargo run -p spec-ai --features bundled -- --config ./my-config.toml
```

Run a one-shot prompt with:

```sh
cargo run -p spec-ai --features bundled -- --config ./my-config.toml "Summarize this project"
```

Or create `my-task.spec`:

```toml
name = "Project overview"
goal = "Explain the structure of this project"
tasks = ["Summarize the main components"]
deliverables = ["A short project overview"]
```

Then run it:

```sh
cargo run -p spec-ai --features bundled -- --config ./my-config.toml run my-task.spec
```

See [`spec-ai.config.toml`](spec-ai.config.toml) for provider options,
credentials, agent profiles, and other settings.

## Contributing

### Local checks

Install the pinned Rust toolchain and nextest:

```sh
rustup toolchain install
cargo install cargo-nextest --locked
bash scripts/setup-hooks.sh
```

Alternatively, if you use [direnv](https://direnv.net/), run `direnv allow`
to select the tracked hooks through `.envrc`. Hook setup changes only this
clone's `core.hooksPath`; existing files in `.git/hooks` are left untouched.

Pre-commit checks formatting. Pre-push runs these gates in order:

```sh
cargo lint
cargo test-ci
cargo test-doc
```

Use `cargo fmt-check` to check formatting and `cargo fmt --all` to apply it.
`cargo test-ci` runs the workspace's all-feature, all-target nextest suite
without interactive progress or input handling. It does not stop at the first
failure or retry failed tests. JUnit results are written to
`target/nextest/ci/results.xml`. Doctests run separately because nextest does
not support them. Tests marked ignored still require their documented
terminal, model, or other external resources.

All-feature checks build bundled DuckDB and optional native integrations.
You need a C/C++ toolchain; on Linux, audio and ZeroMQ integrations may also
require development packages (for example, `libasound2-dev`, `libzmq3-dev`,
and `pkg-config`). macOS speech support builds its Metal-backed dependency.
The shared Cargo configuration requests downloaded ONNX Runtime binaries.
For builds using system DuckDB instead, merge the optional settings from
`.cargo/config.toml.example` into the existing configuration, rather than
replacing it.

Contributions are welcome. Open an issue or pull request on
[GitHub](https://github.com/geoffsee/spec-ai) to report bugs, propose
features, or submit changes.

## Scope

### In Scope

spec-ai is intended to run configurable agent workflows from the terminal.
The project includes:

* Interactive terminal sessions, one-shot prompts, and specification-driven
  task execution.
* Integrations with configurable hosted and local model providers.
* Tool execution controls, including policy evaluation, approval modes, and
  per-run safety limits.
* Persistence and optional capabilities for knowledge graphs, multi-agent
  coordination, APIs, and telemetry.

### Out of Scope

spec-ai is a command-line application, not a model provider or managed cloud service.
The project does not aim to:

* Train or distribute foundation-model weights.
* Operate third-party model-provider services or replace their accounts,
  credentials, and infrastructure.
* Provide a managed, multi-tenant hosted agent platform.

## Communications

Use [GitHub Issues](https://github.com/geoffsee/spec-ai/issues) for questions,
bug reports, and feature proposals. Pull requests are welcome on
[GitHub](https://github.com/geoffsee/spec-ai/pulls).

## Resources

* [Repository](https://github.com/geoffsee/spec-ai)
* [Releases](https://github.com/geoffsee/spec-ai/releases)
* [API documentation](https://docs.rs/spec-ai)

## License

The workspace package metadata declares this project as dual-licensed under
[MIT](https://opensource.org/license/mit) or
[Apache License 2.0](https://www.apache.org/licenses/LICENSE-2.0).
