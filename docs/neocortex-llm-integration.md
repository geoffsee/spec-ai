# Design: Running the Neocortex Alongside the LLM

Status: phases 0 through 4 are implemented. The experiments found no role where the cortex beats a simpler baseline yet, so every behavior-changing use is off by default. See [Results](#results).

The sections from "What the cortex can do today" through "Open questions" are the original proposal, kept for reference. The problems they describe are fixed unless Results says otherwise.

## Results

### Configuration

```toml
[agents.default]
cortex_mode = "observe"        # off | observe | advise | standalone

[agents.default.cortex]
timeout_ms = 15                # longest advise mode waits for signals
route_with_cortex = false      # let the cortex choose fast vs main
recall_with_novelty = false    # let high novelty expand recall
snapshot_dir = "..."           # defaults to the database directory
save_every_turns = 10
```

- A profile with no cortex settings runs in `observe` mode. Without an embeddings model the cortex has no input, so observe mode then does nothing.
- `neocortex_enabled = true` or a `unified_cortex` section without `cortex_mode` still means `standalone`.
- An explicit `--engine llm` now wins over a configured `unified_cortex`.
- Advise mode waits for signals only when `route_with_cortex` or `recall_with_novelty` is on.
- Each turn's `AgentOutput.cortex` carries the signals, outcome, reward, and chosen route. The CLI and TUI reasoning panel show them on a `Cortex:` line.
- Learned state is saved per agent profile as `<snapshot_dir>/<agent>.cortex.json`.

### Substrate fixes (Phase 0)

- Input is held for the whole observation window instead of one step. This applies to `CortexObserver`, `UnifiedCortex`, and the legacy `standalone` agent, which now fires (2.2 Hz in the live TUI, 0.0 Hz before).
- The full embedding goes through a seeded random projection with k-winners sparsity. Text without an embeddings model uses feature-hashed words through the same projection, so similar texts overlap.
- The readout starts from small seeded random weights, and the unified cortex trains and decodes with the same decoder.
- Reward moves dopamine above baseline, so consolidation changes weights.
- Discrete memory makes real predictions, and synchrony reads 0 for a silent network instead of 1.
- `CortexObserver` reads spike counts from all excitatory layers (320 features, 128 L4 cells). Release `observe()` latency, from a fresh process: p50 6.9 ms, p95 7.9 ms, max 8.0 ms.

### Routing experiment (Phase 2)

Run with `spec-ai experiment routing`. The dataset has 300 prompts labeled by the author against the rubric in `tests/data/routing/README.md`, so these labels are not model-judged. Inputs are 256-dimensional feature-hashed embeddings. Results are the mean ± std over 5 seeds with a 70/30 stratified split.

| Router | Accuracy | Wrong fast | Cost per acceptable answer |
|---|---:|---:|---:|
| Current heuristic | 48.2% ± 5.0 | 14.4% | 9.00 ± 0.24 |
| Always main | 50.0% | 0% | 10.00 |
| Logistic regression | 80.7% ± 3.3 | 10.9% | **6.37 ± 0.46** |
| Cortex, trained in advance | 68.9% ± 6.4 | 16.2% | 7.00 ± 0.55 |
| Logistic regression, online | 65.7% | 17.3% | 7.20 |
| Cortex, online | 55.3% ± 3.0 | 22.6% | 7.72 ± 0.11 |

The cortex beats the current heuristic but loses to logistic regression on the same inputs, both trained in advance and online. **Decision: no routing role.** `route_with_cortex` stays off.

A bounded attempt to improve the readout, tuned on training folds only, raised cortex accuracy from 58.2% to 68.9%. The features come from network spikes, but they carry less routing information than the raw embedding.

### Novelty experiment (Phase 3)

Run with `spec-ai experiment novelty`. Each run shows 100 prompts during warm-up, then a test stream of 100 exact repeats, 40 hand-written paraphrases (`tests/data/novelty/paraphrases.json`), and 100 unseen prompts. Results are the mean over 5 seeds.

| Scorer | AUC, all | AUC, repeats vs new | AUC, paraphrases vs new |
|---|---:|---:|---:|
| Cortex novelty | 0.53 | 0.54 | 0.50 |
| Nearest-neighbor cosine | **0.87** | **1.00** | 0.54 |
| Random | 0.51 | 0.50 | 0.52 |

Cortex novelty is at chance, even for exact repeats. **Decision: no recall role.** `recall_with_novelty` stays off. Hashed lexical embeddings make paraphrases hard for every scorer, so the paraphrase column should be rerun with a semantic embeddings model.

### Telemetry

Cortex activity is exported through the normal `spec-ai-otel` pipeline, so it
shows up in the relay and live viewer with no extra setup.

Spans:

- `agent.run` and `agent.run.streaming` get `cortex.mode`, `cortex.healthy`,
  `cortex.reward`, `cortex.chosen_route`, `cortex.novelty`,
  `cortex.population_rate_hz`, `cortex.active_fraction`, and
  `cortex.latency_ms` when the turn finishes.
- `cortex.observe` is a child of the turn span. It runs on the blocking pool
  and has the same signal fields as the turn span. Its child
  `neocortex.observer.observe` comes from the observer itself.
- `cortex.feedback` is also a child of the turn span. It covers the reward and
  route training that happen after the turn, with `neocortex.observer.reward`
  and `neocortex.observer.train_route` beneath it.
- The `agent_cortex` "Cortex turn observation" event is attached to the turn
  span, so it is exported as a log correlated with the trace.

Metrics (labels are bounded; input text, embeddings, and route probabilities
are never exported):

| Name | Kind | Unit | Labels |
| --- | --- | --- | --- |
| `cortex.observe` | counter | | `mode`, `outcome` = healthy/unhealthy |
| `cortex.observe.duration` | histogram | ms | `mode`, `outcome` |
| `cortex.observe.skipped` | counter | | `mode`, `reason` = missing_embedding/busy |
| `cortex.observe.timeout` | counter | | `mode` |
| `cortex.observe.unavailable` | counter | | `mode` |
| `cortex.novelty` | histogram | 1 | `mode` (healthy observations only) |
| `cortex.reward` | histogram | 1 | `mode` |
| `cortex.route` | counter | | `mode`, `route` = fast/main/auto_tool/other |

Observations are counted once, when the backend finishes, so an observation
that completes after an advise-mode timeout is counted as both a timeout and an
observation.

To check delivery without a model server, run the offline producer. It uses a
mock LLM and fixed synthetic embeddings:

```bash
cargo build -p spec-ai-otel-relay
cargo run -p spec-ai-core --example cortex_telemetry --features bundled,telemetry-zmq -- tcp://127.0.0.1:47110
```

Start the relay and the [live viewer](../utilities/otel-live-viewer/README.md) first.
### What to try next

1. Rerun both experiments with a real embeddings model and model-judged labels. Feature hashing limits every router, and the gap may change.
2. Fix novelty first. Exact repeats should be trivially familiar, so a 0.54 AUC points to the discrete memory's prediction or its input SDR, not to the task.
3. Test the one thing the cortex can do that the baselines can't: keep learning from rewards over many sessions with snapshots. The current experiments don't measure it.
4. Until a role wins, use logistic regression on embeddings for fast/main routing. It cut the cost per acceptable answer from 9.00 to 6.37 in the routing experiment.
## Goal

Make the neocortex a component of the LLM agent instead of a replacement for it. The LLM keeps doing language, reasoning, and tool use. The cortex runs on every turn and provides signals that change how the turn runs: which model handles it, how much memory to recall, whether to be cautious. It keeps learning from how turns turn out.

The cortex earns a role only if it measurably beats the simpler option that already exists for that role.

## What the cortex can do today

These findings come from reading the code. File references are relative to `crates/`.

### Engine selection is either/or

- `EngineType` has only `Llm` and `Neocortex` (`spec-ai-core/src/agent/engine.rs:113-122`).
- The factory picks one engine. `unified_cortex: Some` wins, then `neocortex_enabled`, then the LLM (`engine.rs:155-218`). A configured `unified_cortex` wins even over an explicit `--engine llm` override, because the builder only rewrites `neocortex_enabled` (`agent/builder.rs:158-160`).
- `AgentProfile::default()` sets `neocortex_enabled: true` (`spec-ai-config/src/config/agent.rs:378`), but a profile loaded from TOML without the field gets `false` (`#[serde(default)]`). The same profile behaves differently depending on how it was created.

### The network barely receives input

- **Truncated embedding.** Legacy encoding copies the first 64 embedding dimensions (one per L4 excitatory cell), multiplies by 10, and keeps the top 10% (6 values). Negative values are dropped. The other dimensions of the embedding are ignored (`spec-ai-core/src/neocortex/agent_adapter.rs:435-468`).
- **Hash fallback.** Without an embeddings model, input becomes a hash that sets six cells to 5.0. This carries no meaning, and similar texts get unrelated patterns (`agent_adapter.rs:469-481`).
- **One pulse, then nothing.** The legacy core applies the input on the first simulation step and clears it (`spec-ai-neocortex/src/core.rs:245-250`). The other 99 steps of the turn run with no input. A single 5 nS pulse moves a resting cell about 0.6 mV, and the firing threshold is 20 mV above rest. **This is why the TUI showed 0.0 Hz.**
- **Discrete mode ignores its input.** The unified Discrete configuration encodes every input as all zeros (`unified.rs:470-544`).

### The readout can't express anything yet

- The decoder starts with identical weights for every class (`core.rs:165-166`), so with the default two classes it always returns `[0.5, 0.5]`. "Top class 1" is just the tie-break, and 0.50 is not real uncertainty.
- Nothing trains the readout during normal turns. `update_decoder` is a placeholder (`core.rs:525-605`).
- In the unified cortex, `train_decoder` trains a separate `OnlineDecoder`, but replies are decoded from the laminar decoder, so training has no visible effect (`unified.rs:441-448, 563-566`).
- `Sync(R) = 1.000` is an artifact: silent cells all have phase zero (`core.rs:483-506`).

### Learning is switched off in practice

- STDP builds eligibility traces, but consolidation applies them only when dopamine is above baseline (`kernel.rs:218-249`). Dopamine starts at baseline and nothing raises it during a turn, so synaptic weights never change from learning. Homeostatic scaling and pruning still run.
- `set_reward` exists on both adapters (`agent_adapter.rs:541-547`, `unified_agent.rs:241-243`), but nothing calls it and `AgentEngine` doesn't expose it.
- `predicted_columns()` in discrete memory returns the active columns (`discrete_memory.rs:502-505`), so anomaly and prediction confidence are not meaningful yet.
- Network state lives only in memory. Snapshot APIs exist, but no agent saves or restores them, so everything learned is lost on restart.

### Summary

Today the cortex outputs a fixed tie, from a network that receives almost no input and cannot learn. Connecting it to the LLM as-is would add noise. Phase 0 fixes the substrate first.

## Target architecture

```mermaid
flowchart LR
    U[User input] --> T[AgentCore turn]
    T -->|embedding| C[Cortex sidecar]
    C -->|CortexSignals| T
    T --> R[Recall]
    T --> F{Route}
    F -->|fast| FM[Fast model]
    F -->|main| MM[Main model]
    MM --> TL[Tool loop]
    TL -->|tool outcomes| O[Outcome scorer]
    T -->|turn outcome| O
    O -->|reward + route label| C
```

### Ownership

- `spec-ai-neocortex` stays independent of the agent. It gains a small observer API: feed an input vector, get signals back, apply a reward or a label afterward. It knows nothing about LLMs, tools, or prompts.
- `spec-ai-core` gets a `CortexSidecar` owned by `AgentCore`. It turns turn events into cortex inputs and rewards, and turns cortex signals into routing and recall decisions. All policy lives here.

### Configuration

Replace the either/or flag with a mode on the profile:

```toml
[agents.default]
cortex_mode = "advise"   # off | observe | advise | standalone
```

- `off`: no cortex.
- `observe`: the cortex runs and its signals are logged, but they change nothing. This is the default while we gather data.
- `advise`: signals feed routing and recall.
- `standalone`: today's behavior, where the cortex replaces the LLM. `neocortex_enabled = true` maps here for compatibility.

The Rust default and the serde default must match. The `--engine` override must win over `unified_cortex`.

### Signals the cortex provides

```rust
pub struct CortexSignals {
    /// False when the network was too silent to trust; callers ignore the rest.
    pub healthy: bool,
    /// Readout probabilities over routes, e.g. [fast, main].
    pub route_probs: Vec<f32>,
    /// 0 = familiar pattern, 1 = never seen (discrete anomaly once prediction works).
    pub novelty: f32,
    pub population_rate_hz: f32,
    pub active_fraction: f32,
    pub latency_ms: f32,
}
```

`healthy` matters most at first. Any signal from a silent network should be ignored, not passed along as 0.5.

### Hook points in the LLM turn

All of these are in `spec-ai-core/src/agent/core/execution.rs` unless noted.

| Hook | Location | What happens |
|---|---|---|
| Observe input | turn start, `:6-55` | Get the embedding, run the cortex in `spawn_blocking` while recall runs. |
| Recall | `memory.rs:4-100` | `advise`: high novelty raises `memory_k` or graph depth; low novelty keeps it small. |
| Route | `:141-166` | `advise`: the cortex route probability replaces or blends with the keyword and complexity heuristic in `should_use_fast_model` (`goals.rs:492-517`). |
| Tool outcome | tool loop, `:326-518` | Record each tool success or error for the outcome scorer. |
| Turn outcome | before `RunCompleted`, `:522-649` | Score the turn, call `reward`, and train the route readout with the label the outcome implies. |
| Streaming | `:696-844` | The same observe and outcome hooks in `finalize_streaming_step`. |
| Auto-tool shortcut | `:82-135` | Counts as a turn; record its outcome too. |

The simulation is synchronous and CPU-bound, so it runs on a blocking thread while recall and the model call await, without adding to turn latency in the common case.

### Outcome scoring (the reward)

There's no ground truth, so start with signals the code already has, each with a fixed weight:

- Tool errors (negative) and tool successes (positive), from `tools.rs:329-417`.
- Safety stops and provider errors (negative).
- Fast-model routing: the fast answer was accepted with confidence above the threshold (positive for the fast route), or it was escalated (negative for the fast route).
- Next-turn correction: the user's next message looks like a correction or a repeat of the last question (negative, applied one turn late).

The same scorer produces a route label for supervised training of the readout, such as "fast was good enough" or "main was needed". This gives learning a target before any reward-modulated learning is trusted.

## Plan

### Phase 0: Make the network respond to input

Each item gets a test in `spec-ai-neocortex` before the fix.

1. Keep the input applied for the whole turn, or for a configured window, instead of clearing it after one step. Test: a real embedding produces a population rate above 0 Hz.
2. Replace truncation with a fixed random projection from the full embedding to L4, normalized so input strength doesn't depend on embedding size. Test: similar texts give overlapping active cells, and unrelated texts don't.
3. Require an embeddings model outside `standalone` mode. The hash fallback stays only for tests.
4. Give the readout small random initial weights from the seeded RNG, and make the unified cortex use one decoder for both training and replies. Test: after `train_decoder` on two patterns, the decoder separates them.
5. Give the Discrete configuration a real input encoding, and implement `predicted_columns`. Test: a repeated sequence lowers anomaly, and a new one raises it.
6. Add the `healthy` check, based on the fraction of cells that fired.

### Phase 1: Observe mode

- Add `CortexSidecar`, `cortex_mode`, and the hooks above, without changing behavior.
- Log `CortexSignals` and the outcome score for every turn, in the existing neocortex telemetry table or a new per-turn table.
- Measure added latency on a fresh process. Budget: under 20 ms p95 added to a turn, or fully hidden behind the model call.
- Gate: signals vary with the input, more than 90% of turns are healthy, and existing LLM tests produce the same outputs.

### Phase 2: First experiment, fast or main routing

Routing is the best first role. The decision is binary, the code already makes it, outcomes are visible right away, and a better decision saves money.

- **Data:** a fixed set of prompts (a few hundred), each run through both the fast and main model once. Label "fast was good enough" by comparing the answers with a rubric or a judge model. Store the set in the repo so runs repeat exactly.
- **Compare four routers** on held-out prompts:
  1. The current keyword and complexity heuristic.
  2. Always main (the quality ceiling and cost ceiling).
  3. Logistic regression on the same embeddings. **This control decides whether the spiking network adds anything over a plain classifier.**
  4. The cortex readout, trained online from outcome labels.
- **Metrics:** quality-weighted cost (cost per acceptable answer), wrong-fast rate, latency, and how accuracy changes as more turns arrive (online learning is the cortex's claimed advantage).
- **Decision:** move routing to `advise` only if the cortex beats the heuristic and comes within noise of logistic regression or better. If logistic regression wins clearly, use it for routing and keep the cortex for roles where online learning matters.

### Phase 3: Novelty-driven recall

- With working prediction from Phase 0, use novelty to adjust recall depth and to add a "be careful, this is unfamiliar" note to the prompt.
- Compare recall quality at a fixed token budget against embedding similarity alone.

### Phase 4: Keep what it learns

- Save a snapshot per agent at the end of a session and restore it at startup, with a schema version and a fallback to a fresh network on mismatch.
- Then enable reward-modulated consolidation, compared against supervised readout training alone, using the Phase 2 harness.

## Risks

- **The cortex may not beat a plain classifier.** Phase 2 is designed to find this out early and cheaply. That result would still be useful: it says where the cortex doesn't belong.
- **Noisy rewards.** The outcome scorer is heuristic. Keep its weights in config, log every component, and prefer supervised route labels until rewards prove useful.
- **Latency.** The simulation runs on a blocking thread, the budget is enforced in Phase 1, and the sidecar can skip a turn and report `healthy = false` if it's slow.
- **Behavior drift.** `observe` mode and the unchanged-output gate protect current users until a role proves itself.

## Open questions

1. Is a judge model acceptable for labeling the Phase 2 prompt set, or should labels be hand-checked?
2. Should cortex state be per agent profile or per user?
3. Should `standalone` mode stay at all once `advise` works?
