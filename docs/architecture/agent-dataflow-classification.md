# Agent Dataflow Classification: Feedforward vs. Recurrent Paths

This document maps the runtime dataflow graph of `spec-ai` to distinguish **feedforward (acyclic)** paths, **recurrent (cyclic)** paths, and the **feedforward–recurrent boundaries** where persistent state and intention meet present-turn execution.

Cataloged functions are grounded in the codebase (`crates/spec-ai-core`, `crates/spec-ai-policy`, `crates/spec-ai-config`, `crates/spec-ai-knowledge-graph`, `crates/spec-ai-neocortex`, and `crates/spec-ai-supervisor`). Instrumented functions carry `#[spec_ai_otel::dataflow_span(...)]` or a manual span with `spec_ai.dataflow.*` fields that project into `spec_ai_otel::dataflow::DataflowGraph`. Some cataloged pure/helper functions are not individually span-instrumented, including `ToolLoopTranscript::render`, `RunSafetyBudget::clamp_generation_config`, `AgentCore::build_generation_config`, `AgentCore::store_message_with_embedding`, `TaskGraph::new`, `TaskGraph::parse`, and `TaskGraph::waves`.

---

## 1. State Read/Write Inventory

The table below inventories all significant in-memory, process-wide, and persisted state stores read or written during agent execution, along with how each store closes (or does not close) a feedback cycle.

| State Store | Location / Backing | Writers | Readers | Cycle-Closure Analysis |
|---|---|---|---|---|
| `conversation_history` | `AgentCore::conversation_history: Vec<Message>` (`crates/spec-ai-core/src/agent/core/mod.rs`) | `AgentCore::run_step_internal_instrumented`, `AgentCore::finalize_streaming_step_with_cancel` (`core/execution.rs`), `AgentCore::compact` (`core/compact.rs`) | `AgentCore::recall_memories_with_embedding` (`core/memory.rs`), `AgentCore::run_step_internal_instrumented` (`core/execution.rs`, length check gating `evaluate_graph_for_next_action`) | **Closes cross-turn cycle**: turns append user, assistant, and synthetic `Graph recommendation:` system messages; subsequent turns check history emptiness in `recall_memories_with_embedding` to gate Turn-1 recall and check history length in `run_step_internal_instrumented` to gate graph steering. |
| `ToolLoopTranscript` | Local per-turn struct `pruning::ToolLoopTranscript` (`crates/spec-ai-core/src/agent/core/pruning.rs`) | `AgentCore::run_model_loop`, `AgentCore::process_sdk_tool_calls`, `AgentCore::handle_tool_success` (`core/execution.rs`) | `ToolLoopTranscript::render` (`core/pruning.rs`) inside `AgentCore::run_model_loop` | **Closes intra-turn cycle**: each model response, tool output, pending instruction notice, or job failure notice is appended and re-rendered (with watermark pruning) into the next LLM call's prompt. |
| `FileReadLedger` / `files::READS` | Per-turn `pruning::FileReadLedger` (`core/pruning.rs`) + process-wide `static READS: LazyLock<Mutex<HashMap<(String, PathBuf), String>>>` (`crates/spec-ai-core/src/files/mod.rs`) | `FileReadLedger` updated in `AgentCore::process_sdk_tool_calls` (`core/execution.rs`); `files::READS` updated on full file reads/writes in `FileService` (`files/mod.rs`) | `ToolLoopTranscript` pruning (`core/pruning.rs`); `FileService::write`/`edit` stale-read guard (`files/mod.rs`) | **Closes intra-turn and cross-turn cycles**: `FileReadLedger` deduplicates superseded file reads in subsequent loop iterations; `files::READS` enforces read-before-edit invariants across turns and agent rebuilds. |
| `RetryLoopGuard` | Per-turn `RetryLoopGuard` (`crates/spec-ai-core/src/agent/core/execution.rs`) | `RetryLoopGuard::record_failure`, `RetryLoopGuard::record_success` inside `AgentCore::process_sdk_tool_calls` (`core/execution.rs`) | `RetryLoopGuard::validate_before_call`, `RetryLoopGuard::check_blocked` (`core/execution.rs`) | **Closes intra-turn cycle**: repeated failed tool calls (e.g., `rg`, `file_edit`, search) accumulate failure counts and inject `RETRY_LOOP_STOPPED` feedback into `ToolLoopTranscript` to break unproductive loops. |
| `RunSafetyBudget` | Per-run `RunSafetyBudget` (`crates/spec-ai-core/src/agent/safety.rs`), held in `AgentCore::streaming_safety` for streaming runs | `RunSafetyBudget::record_loop_iteration`, `record_model_call`, `record_tool_call`, `record_token_usage`, `reserve_budget` (`agent/safety.rs`) | `RunSafetyBudget::clamp_generation_config`, `limit_hit`, `stats` (`agent/safety.rs`); `AgentCore::run_model_loop` (`core/execution.rs`) | **Closes intra-turn and child-job cycle**: cumulative loop iterations, model calls, tool calls, prompt/output bytes, and weighted tokens gate subsequent iterations and child worker reservations, terminating the loop on `SafetyLimitHit`. |
| `tool_permission_cache` | `AgentCore::tool_permission_cache: Arc<RwLock<HashMap<String, bool>>>` (`core/mod.rs`) | `AgentCore::is_tool_allowed`, `add_allowed_tool`, `add_denied_tool`, `set_policy_engine` (`core/tools.rs`) | `AgentCore::is_tool_allowed` (`core/tools.rs`), called from `build_prompt` (`core/prompt.rs`) and `authorize_tool_call` (`core/tools.rs`) | **Memoization cache (acyclic within policy epoch)**: caches pure `(profile, PolicyEngine::check)` results per tool name; invalidated on `set_policy_engine` or explicit allow/deny updates. |
| `ProjectInstructions` | `AgentCore::instructions: Option<Arc<ProjectInstructions>>` (`crates/spec-ai-core/src/instructions.rs`) | `AgentCore::begin_instruction_run`, `AgentCore::apply_directory_instructions` (`core/tools.rs`) discovering directory `AGENTS.md` files on tool file access | `AgentCore::build_prompt` (`core/prompt.rs`), `AgentCore::take_pending_instructions` in `run_model_loop` (`core/execution.rs`) | **Closes intra-turn cycle**: touching a subdirectory during a tool call loads its `AGENTS.md` into pending state, which is injected as a `PROJECT_INSTRUCTIONS` notice on the next model-loop iteration. |
| DuckDB `messages` | `messages` table (`crates/spec-ai-config/src/persistence/migrations/0001_create_core_message_tables.sql`) | `AgentCore::store_message`, `store_message_with_reasoning`, `store_message_with_embedding` (`core/memory.rs`) | `Persistence::list_messages`, `Persistence::active_context`, `AgentCore::recall_memories_with_embedding` (`core/memory.rs`) | **Closes cross-turn cycle**: every user input, assistant response, and synthetic graph recommendation is persisted and re-read as recent or semantic context on future turns. |
| DuckDB `memory_vectors` | `memory_vectors` table (`0001_create_core_message_tables.sql`) | `AgentCore::store_message_with_embedding`, lazy backfill in `core/memory.rs` (`LAZY_BACKFILL_LIMIT`) | Semantic cosine/hybrid recall in `AgentCore::recall_memories_with_embedding` (`core/memory.rs`) | **Closes cross-turn cycle**: embeddings stored on turn $t$ (or backfilled lazily on turn $t'$) retrieve historical messages into the prompt of turn $t + k$. |
| DuckDB `context_compactions` | `context_compactions` table (`0015_add_session_effort_and_compactions.sql`) | `AgentCore::compact` (`core/compact.rs`) | `Persistence::active_context` in `AgentCore::recall_memories_with_embedding` (`core/memory.rs`) | **Closes cross-turn cycle (truncating/summarizing)**: replaces raw pre-compaction history with a persisted summary + instruction provenance barrier that gates future recall. |
| DuckDB `graph_nodes`, `graph_edges`, `graph_changelog` | Knowledge graph tables (`0003_create_knowledge_graph_tables.sql`, `0007_add_graph_synchronization.sql`, `crates/spec-ai-knowledge-graph/src/graph_store.rs`) | `AgentCore::store_message_with_embedding`, `core/graph_extract.rs`, `create_goal_context`, `update_goal_status`, `record_goal_tool_result` (`core/goals.rs`) | `expand_recent_graph_messages`, `expand_semantic_graph_messages` (`core/memory.rs`), `evaluate_graph_for_next_action` (`core/goals.rs`), `snapshot_graph_debug_info` (`core/execution.rs`) | **Closes cross-turn and cross-agent sync cycle**: extracted entities, concepts, goals, and message nodes are traversed on later turns for memory expansion and next-action recommendations; `graph_changelog` propagates mutations across synced peers. |
| DuckDB `tool_log` | `tool_log` table (`0001_create_core_message_tables.sql`) | `AgentCore::log_tool_result` (`core/tools.rs`) | Audit/inspection queries and session export (`export.rs`) | **Sink (acyclic)**: append-only audit trail; not read back into the agent's prompt or control loop. |
| DuckDB `model_usage` | `model_usage` table (`0014_create_model_usage.sql`) | `Persistence::record_usage` (`crates/spec-ai-config/src/persistence/usage.rs`), invoked via `agent::usage::{generate, response, record}` (`crates/spec-ai-core/src/agent/usage.rs`) (note: `AgentCore::record_turn_usage` updates only `RunSafetyBudget` and `last_turn_usage`) | Usage reporting / CLI accounting (`agent/usage.rs`) | **Sink (acyclic)**: append-only token/cost ledger; does not feed back into turn control flow. |
| DuckDB `policy_cache` | `policy_cache` table (`0001_create_core_message_tables.sql`) | `PolicyEngine::save_to_persistence` (`crates/spec-ai-policy/src/policy/mod.rs`) | `PolicyEngine::load_from_persistence`, `PolicyEngine::reload` (`crates/spec-ai-policy/src/policy/mod.rs`) | **Configuration store (acyclic per reload)**: read at startup or explicit reload to construct the immutable-during-check `PolicySet`. |
| `WorktreeIndex` / `GitHistoryStats` | `AgentCore::worktree_index: Arc<tokio::sync::Mutex<Option<WorktreeIndex>>>` (`core/worktree_index.rs`) + `git_history_cache: Arc<Mutex<Option<GitHistoryStats>>>` (`core/salience_rerank.rs`) | Lazy workspace scan in `WorktreeIndex` (`core/worktree_index.rs`) and bounded `git log -n 80` refresh keyed by `(root, HEAD)` (`core/salience_rerank.rs`) | `AgentCore::expand_semantic_graph_messages` (`core/memory.rs`) for `[Repo Graph]` Stage-1 shortlist & Stage-2 reranking | **External-world feedback cycle**: tool edits and git commits mutate the worktree/HEAD, invalidating or refreshing cached indexes on subsequent turns. |
| `GraphSalienceHead` / `recalled_graph_hubs` | `AgentCore::graph_salience: Arc<Mutex<GraphSalienceHead>>` (`crates/spec-ai-neocortex/src/graph_salience.rs`) + `recalled_graph_hubs: Arc<Mutex<HashMap<String, [f32; SALIENCE_DIM]>>>` (`core/mod.rs`) | `recalled_graph_hubs` written during `[Repo Graph]` recall (`core/memory.rs`); `graph_salience` updated via self-supervised online training when tools touch recalled hubs (when `graph_salience_enabled = true`) and persisted via `CortexSidecar::set_graph_salience` | `salience_rerank` scoring during `expand_semantic_graph_messages` (`core/memory.rs`); restored from `.cortex.zst` on `AgentCore::new` (`core/mod.rs`) | **Closes cross-turn learning cycle (opt-in)**: recalled hub feature vectors are compared against files/symbols actually touched by tools, updating the 10-d `GraphSalienceHead` weights that rerank future turns. |
| `CortexSidecar` / `Neocortex` / `.cortex.zst` | `AgentCore::cortex: Option<CortexSidecar>` (`core/cortex.rs`), `CortexObserver` (`crates/spec-ai-neocortex/src/observer.rs`), persisted snapshot `<name>.cortex.zst` | `CortexSidecar::begin` -> `observe_backend` (`CortexObserver::observe`), `CortexSidecar::finish` -> `apply_feedback` (`reward`, `train_route`, `save`) (`core/cortex.rs`) | `CortexSidecar::collect`, `advised_route`, `recall_limits` (`core/cortex.rs`), `AgentCore::new` snapshot restore (`core/mod.rs`) | **Closes cross-turn adaptive cycle**: turn $t$'s `TurnOutcome` (tool successes/errors, safety stops, escalations, user corrections) trains cortical weights and route head; turn $t+1$'s `observe` reads updated weights to emit `CortexSignals` (novelty, route probabilities). |
| `JobRuntime` / `spec-ai-supervisor` | `AgentCore::job_runtime: Option<Arc<JobRuntime>>` (`crates/spec-ai-core/src/jobs/runtime.rs`), `supervised_jobs` / `supervised_job_events` (`0011_create_supervised_jobs.sql`), supervisor IPC (`crates/spec-ai-supervisor/src/{ipc,backend,workspace}.rs`) | Job tools (`jobs/tools.rs`) spawning workers; supervisor recording events, staged workspace diffs, and budget consumption | `JobRuntime::take_unreported_failures` in `AgentCore::run_model_loop` (`core/execution.rs`); job status/wait/merge tools (`jobs/tools.rs`) | **Closes async/distributed cycle**: parent agent dispatches background workers with reserved `RunSafetyBudget` slices; worker failures and staged workspace outputs feed back into parent `ToolLoopTranscript` notices and merge decisions. |
| `TaskGraph` / `GoalLedger` | `crates/spec-ai-core/src/goals/coordinate.rs` (`TaskGraph`), `crates/spec-ai-core/src/goals/ledger.rs` (`GoalLedger`), DuckDB `goals`/`goal_checklist`/`goal_notes`/`goal_evidence` (`0016_create_goals.sql`) | `TaskGraph::parse`/`new` (validating DAG waves); `GoalLedger::reserve`/`settle`; goal persistence updates | Wave dispatcher in `goals/coordinate.rs`, `GoalLedger::remaining`/`exhausted`, conflict-checked serial workspace merges | **Bounded wave DAG + shared-budget feedback**: `TaskGraph` itself enforces acyclicity (`TaskGraph::waves` rejects cycles), while `GoalLedger` couples parallel tasks through a shared token budget and serial merge conflict checks feed back into goal state. |

---

## 2. Classification Criteria

To classify every function and pipeline stage unambiguously, `spec-ai` applies three formal criteria corresponding to `spec_ai_otel::dataflow::DataflowKind`:

1. **Feedforward (`DataflowKind::Feedforward`)**:
   - **Acyclic**: The call graph rooted at the node contains no direct recursion and no state-mediated back-edge to an upstream node within the same turn or across turns.
   - **Pure (or read-only) function of current inputs**: Given identical arguments and immutable configuration/snapshots, the node produces the same output without mutating persistent or loop-carried state.
   - **Bounded settling depth**: Completes in a fixed, statically bounded number of steps ($O(1)$ or $O(|input|)$ single pass) with no iterative convergence loop.

2. **Recurrent (`DataflowKind::Recurrent`)**:
   - **Closes a loop**: Either executes an unbounded/data-dependent iteration (`loop { ... }`, recursive retry, or nested worker dispatch) **or** mutates state that is read by an earlier stage of the same turn (intra-turn cycle) or a subsequent turn (cross-turn cycle).
   - **State-accumulating or adaptive**: Behavior on iteration $k+1$ or turn $t+1$ depends on outputs, errors, rewards, or side effects produced on iteration $k$ or turn $t$.
   - In `DataflowGraph::from_captured_spans`, recurrent dependencies appear either via explicit `flow = "recurrent"` / `edges = ["recurrent:..."]` declarations or automatically as state-mediated `EdgeKind::Recurrent` (`via:<state>`) edges whenever a node writes a state key read by another node.

3. **Boundary (`DataflowKind::Boundary`)**:
   - **Crosses a domain or recurrence interface**: Bridges persistent/recurrent state into a feedforward computation (e.g., memory recall -> prompt assembly), gates a recurrent loop against external policy/budget invariants (e.g., safety budget checks, tool authorization), or crosses a process/network/I/O boundary (LLM provider inference, tool execution, supervisor IPC, post-turn DuckDB commit).
   - **Enforces contracts**: Boundaries are the choke points where non-determinism, latency, security policy, and cost limits are observed and enforced.

---

## 3. Named Feedforward Paths

All paths below are acyclic, deterministic transformations of their inputs and immutable configuration:

1. **Prompt Assembly (`agent.prompt.build`)** — `AgentCore::build_prompt` (`crates/spec-ai-core/src/agent/core/prompt.rs`)
   - Concatenates system prompt, `ProjectInstructions::system_prompt_section()`, plan-mode prompt, speech-mode guidance, non-native tool descriptions, `<available_skills>` XML, bounded conversation history, and current user input into a single prompt string.
2. **Resume Context Bounding (`agent.prompt.bound_context`)** — `pruning::bound_context_messages` (`crates/spec-ai-core/src/agent/core/pruning.rs`)
   - Pure slice transformation that enforces `SafetyConfig::max_context_chars_on_resume` while preserving any leading compaction summary and the most recent messages with UTF-8-safe truncation.
3. **Generation Config Construction** — `AgentCore::build_generation_config` (`crates/spec-ai-core/src/agent/core/prompt.rs`) and `RunSafetyBudget::clamp_generation_config` (`crates/spec-ai-core/src/agent/safety.rs`)
   - Clamps `temperature`, `top_p`, and `max_tokens` against profile and safety bounds without mutating state.
4. **Policy Rule Evaluation (`policy.check`)** — `PolicyEngine::check` (`crates/spec-ai-policy/src/policy/mod.rs`)
   - First-match wildcard evaluation of `(agent, action, resource)` against `PolicySet::rules`, defaulting to `PolicyDecision::Deny`. Pure over `&self.policy_set` (metrics/span recording only).
5. **Cortex Advisory Decision Functions (`cortex.advised_route`, `cortex.recall_limits`)** — `cortex::advised_route`, `cortex::recall_limits`, `cortex::waits_for_signals`, `cortex::score_outcome`, `cortex::is_correction` (`crates/spec-ai-core/src/agent/core/cortex.rs`)
   - Pure threshold and scoring functions that map `CortexSignals` and `TurnOutcome` into routing decisions (`fast` vs. `main`), expanded `(memory_k, graph_depth)` limits, and bounded rewards `[-1.0, 1.0]`.
6. **Task Classification & Heuristics** — `AgentCore::detect_task_type`, `estimate_task_complexity`, `should_use_fast_model`, `goal_requires_tool`, `infer_goal_tool_action`, `parse_confidence`, `strip_fast_answer` (`crates/spec-ai-core/src/agent/core/goals.rs`)
   - Single-pass lexical heuristics over the current turn's user input or fast-model output.
7. **BM25 & Salience Scoring Kernels** — `core::bm25` (`crates/spec-ai-core/src/agent/core/bm25.rs`), `salience_rerank` feature extraction (`crates/spec-ai-core/src/agent/core/salience_rerank.rs`)
   - Pure scoring passes over a fixed candidate shortlist.
8. **Task Graph DAG Validation** — `TaskGraph::new`, `TaskGraph::parse`, `TaskGraph::waves` (`crates/spec-ai-core/src/goals/coordinate.rs`)
   - Validates uniqueness, dependency references, and topological acyclicity via Kahn's algorithm; explicitly rejects cyclic task plans.
9. **Pure Transcript Formatting Helpers** — formatting/serialization helpers inside `crates/spec-ai-core/src/agent/core/pruning.rs`
   - Deterministic formatting of individual transcript entries into prompt text without mutating checkpoint state. (The enclosing `ToolLoopTranscript::render` method mutates loop-carried checkpoint state and is classified as recurrent below.)

---

## 4. Named Recurrent Paths

### 4.1 Intra-Turn Recurrent Cycles

1. **Model–Tool Execution Loop (`agent.model_loop`)** — `AgentCore::run_model_loop` (`crates/spec-ai-core/src/agent/core/execution.rs`)
   - The primary intra-turn feedback cycle:
     `record_loop_iteration` -> inject pending `ProjectInstructions` & `JobRuntime` failures -> `ToolLoopTranscript::render` -> `generate_interactive_response` (`gen_ai.client.infer`) -> `process_sdk_tool_calls` -> `authorize_tool_call` -> `execute_tool` -> `handle_tool_success` / `RetryLoopGuard` -> append to `ToolLoopTranscript` -> next iteration.
   - Terminates when the model emits a final response with no tool calls, or when `RunSafetyBudget` triggers a `SafetyLimitHit`.
2. **Tool Validation Recovery Sub-Loop** — `tool_validation_retries` inside `AgentCore::run_model_loop` (`core/execution.rs`, `#[cfg(feature = "openai")]`)
   - Bounded retry cycle (up to 2 retries) that feeds `TOOL_VALIDATION_ERROR` back into `ToolLoopTranscript` when an OpenAI-compatible provider rejects malformed tool-call arguments.
3. **Retry-Loop Guard Feedback** — `RetryLoopGuard` (`core/execution.rs`)
   - Tracks canonical tool-call keys and empty-input buckets across iterations of `run_model_loop`; blocks repeated failing calls and injects corrective hints back into the transcript.
4. **Dynamic Directory Instruction Discovery** — `AgentCore::apply_directory_instructions` -> `ProjectInstructions` -> `AgentCore::take_pending_instructions` (`core/tools.rs`, `core/execution.rs`)
   - File-touching tool calls discover nested `AGENTS.md` files that are injected into the next iteration of `run_model_loop`.
5. **Fast-Model Escalation** — `AgentCore::try_fast_model` -> `AgentCore::fast_reasoning` (`core/execution.rs`, `core/goals.rs`)
   - When confidence falls below `escalation_threshold()`, appends fast-model scratchpad context to `prompt` and escalates into `run_model_loop` on the main provider.
6. **Transcript Pruning & Checkpoint Advancement** — `ToolLoopTranscript::render` (`crates/spec-ai-core/src/agent/core/pruning.rs`)
   - When pruning thresholds are reached, mutates loop-carried `prune_watermark`, increments `checkpoint_epoch`, and updates superseded read/write sets so subsequent iterations render against the advanced checkpoint state.

### 4.2 Cross-Turn Recurrent Cycles

6. **Conversation & Memory Recall Cycle** — `store_message_with_embedding` / `store_message_with_reasoning` (`core/memory.rs`) -> DuckDB `messages` + `memory_vectors` + `conversation_history` -> next turn's `recall_memories_with_embedding` (`core/memory.rs`).
7. **Knowledge Graph Steering Cycle (`agent.graph.evaluate_next_action`)** — `AgentCore::evaluate_graph_for_next_action` (`core/goals.rs`)
   - Reads `graph_nodes`, `graph_edges`, and `conversation_history` after the assistant response is stored; when a recommendation is produced, persists a synthetic `MessageRole::System` `"Graph recommendation: ..."` message into `messages` and `conversation_history`, steering the next turn's recall and prompt.
8. **Neocortex Observation–Feedback Cycle (`cortex.observe` <-> `cortex.sidecar.finish`)** — `CortexSidecar::begin` (`cortex.observe` / `observe_backend`) and `CortexSidecar::finish` (`apply_feedback`) (`core/cortex.rs`)
   - Turn $t$ observes the input embedding through `CortexObserver::observe`, executes the turn, scores `TurnOutcome` via `score_outcome`, and trains cortical weights (`reward`, `train_route`) off-thread, periodically checkpointing to `<name>.cortex.zst`. User corrections detected on turn $t+1$ retroactively apply correction reward to the prior turn's observation.
9. **Graph Salience Online Learning Cycle** — `recalled_graph_hubs` -> tool file/symbol touches -> `GraphSalienceHead` online update (`core/memory.rs`, `crates/spec-ai-neocortex/src/graph_salience.rs`) -> persisted via `CortexSidecar::set_graph_salience` -> next turn's `[Repo Graph]` reranking.
10. **Context Compaction Cycle** — `AgentCore::compact` (`core/compact.rs`) -> writes `context_compactions` -> future `recall_memories_with_embedding` calls `Persistence::active_context`, replacing raw pre-compaction turns with the summary + provenance barrier.

### 4.3 Distributed & Nested-Worker Cycles

11. **Supervised Background Job Cycle** — `JobRuntime` (`crates/spec-ai-core/src/jobs/runtime.rs`) + `spec-ai-supervisor` (`crates/spec-ai-supervisor/src/{backend,ipc,workspace}.rs`)
    - Parent agent spawns nested worker processes via job tools (`jobs/tools.rs`), reserving slices of `RunSafetyBudget`. Workers execute their own `AgentCore` loops in staged workspaces and report failures/outputs back through supervisor IPC into `JobRuntime::take_unreported_failures` (injected into parent `run_model_loop`) and workspace merge tools.
12. **Coordinated Goal Wave & Ledger Cycle** — `goals/coordinate.rs` + `GoalLedger` (`goals/ledger.rs`)
    - Executes `TaskGraph` waves in parallel against a shared `GoalLedger`, settling reservations with reported/estimated token usage and serially merging staged file changes with baseline-hash conflict detection.

---

## 5. Feedforward–Recurrent Boundaries

Seven explicit architectural boundaries mediate between recurrent state and feedforward execution:

| # | Boundary Name | Primary Code Entrypoints | Recurrent Side | Feedforward / Action Side | Invariant / Contract Enforced |
|---|---|---|---|---|---|
| 1 | **Recall-to-Prompt Boundary** (`agent.memory.recall`) | `AgentCore::recall_memories_with_embedding` (`core/memory.rs`) -> `AgentCore::build_prompt` (`core/prompt.rs`) | DuckDB `messages`, `memory_vectors`, `context_compactions`, `graph_nodes`/`graph_edges`, `WorktreeIndex`, `GitHistoryStats`, `GraphSalienceHead` | Pure prompt assembly (`build_prompt` + `bound_context_messages`) | Freezes a bounded, deduplicated `Vec<Message>` snapshot for the turn; prevents pre-compaction history from re-entering. |
| 2 | **Cortex Signal Gate** (`cortex.signal_gate`) | `AgentCore::begin_cortex_turn` / `cortex_recall_limits` (`core/mod.rs`), `CortexSidecar::collect`, `advised_route`, `recall_limits` (`core/cortex.rs`) | Off-thread `CortexObserver` recurrent cortical state (`observe_backend`, `apply_feedback`) | Pure routing & recall-limit decisions (`advised_route`, `recall_limits`) | Time-bounded (`timeout_ms`) non-blocking or advise-mode wait; unhealthy/late signals fall back cleanly to default heuristics without stalling the turn. |
| 3 | **LLM Call & Pruning Boundary** (`gen_ai.client.infer`) | `ToolLoopTranscript::render` (`core/pruning.rs`) -> `AgentCore::generate_interactive_response` (`core/execution.rs`) | Growing `ToolLoopTranscript`, `FileReadLedger`, `RetryLoopGuard` | Single stateless HTTP/SDK model inference call (`ModelProvider::generate` / `generate_with_deltas`) | Watermark-based pruning keeps prompt size bounded before crossing the external network/model boundary. |
| 4 | **Tool Authorization & Policy Gate** (`agent.tool.authorize`) | `AgentCore::authorize_tool_call` -> `is_tool_allowed` (`core/tools.rs`) -> `PolicyEngine::check` (`crates/spec-ai-policy/src/policy/mod.rs`) | Model-proposed tool calls inside `run_model_loop`, `tool_permission_cache`, interactive user / auto-approval LLM | Pure rule evaluation (`PolicyEngine::check`) + plan-mode check + tool registry lookup | Default-deny security gate; plan mode is checked before policy/prompting; every decision is audited via `agent.tool.approval` and `RunEvent::ApprovalDecision`. |
| 5 | **Safety Budget Enforcement Boundary** (`agent.safety.start_budget`, `agent.safety.loop_iteration`) | `AgentCore::start_safety_budget` (`core/mod.rs`), `RunSafetyBudget::record_loop_iteration` / `record_model_call` / `record_tool_call` / `record_token_usage` (`agent/safety.rs`) | Unbounded `run_model_loop` iterations, tool retries, and nested worker reservations | Monotonic counter checks & `clamp_generation_config` | Guarantees termination of all intra-turn and child-worker loops via `SafetyLimitHit` when configured caps are exceeded. |
| 6 | **Supervisor IPC & Workspace Staging Boundary** | `JobRuntime` (`jobs/runtime.rs`, `jobs/tools.rs`), `spec-ai-supervisor` (`ipc.rs`, `workspace.rs`, `backend.rs`) | Parent `run_model_loop` & `RunSafetyBudget` | Isolated child worker process + staged filesystem copy | Prevents concurrent child workers from corrupting the live workspace; surfaces failures atomically via `take_unreported_failures` and baseline-checked merges. |
| 7 | **Post-Turn Commit Boundary** | `store_message_with_reasoning` (`core/memory.rs`), `finalize_goal` (`core/execution.rs`), `evaluate_graph_for_next_action` (`core/goals.rs`), `finish_cortex_turn` (`core/mod.rs` -> `CortexSidecar::finish`) | Settled turn output (`final_response`, `tool_invocations`, `TurnOutcome`) | Durable persistence (`messages`, `graph_nodes`, `graph_edges`, `.cortex.zst`) | Commits **final-response persistence**, goal finalization, graph steering recommendations, and cortex feedback only after the intra-turn loop finishes. Note that tool results and goal progress (`record_goal_tool_result` via `handle_tool_success`) are written incrementally into `graph_nodes`/`graph_edges` during `run_model_loop`, so only final-response and post-turn artifacts wait for this boundary. |

---

## 6. Ambiguous & Config-Dependent Components

Several components change their effective dataflow classification (or toggle entire recurrent loops on/off) depending on runtime configuration:

1. **`AgentProfile::enable_graph` (and `graph_memory`)**:
   - When `false` (typical for coding agents without graph steering): `expand_recent_graph_messages`, `expand_semantic_graph_messages`, `try_auto_goal_tool`, and `evaluate_graph_for_next_action` are bypassed, collapsing the Knowledge Graph Steering Cycle and `[Repo Graph]` recall completely.
   - When `true`: enables both Turn-1 `[Repo Graph]` worktree recall and post-turn synthetic `Graph recommendation:` system messages.
2. **`AgentProfile::cortex_mode` (`Off` | `Observe` | `Advise` | `Standalone`)**:
   - `Off`: `AgentCore::cortex` is `None`; no cortical sidecar is instantiated.
   - `Observe`: runs `observe_backend` and `apply_feedback` asynchronously (recurrent learning active), but **never** blocks the turn or alters routing/recall (`waits_for_signals == false`, `advised_route == None`, `recall_limits` returns `(k, depth)` unchanged).
   - `Advise`: closes the active control loop — `begin_cortex_turn` waits up to `timeout_ms` for `CortexSignals`, allowing `advised_route` and `recall_limits` to modulate fast/main routing and recall depth.
3. **`CortexConfig::graph_salience_enabled` (default `false`)**:
   - When `false`: `GraphSalienceHead` runs with static calibrated 10-d weights (pure feedforward reranker).
   - When `true`: enables self-supervised online weight updates from `recalled_graph_hubs` vs. tool-touched files/symbols (recurrent cross-turn learning loop).
4. **`ApprovalMode` (`Allow` | `AllowAll` | `Deny` | `Ask` | `Auto`)**:
   - `Allow` / `AllowAll` / `Deny`: deterministic, synchronous boundary gate.
   - `Ask`: suspends execution on an external human-in-the-loop I/O boundary (`prompt_for_tool_permission` / `approval_sender`).
   - `Auto`: invokes `AgentCore::auto_approve_tool_call` (`core/tools.rs`), which makes an **additional LLM inference call** charged against `RunSafetyBudget`, introducing a nested model boundary inside the authorization gate.
5. **`SafetyConfig::enabled`**:
   - When `true` (default): `RunSafetyBudget` enforces hard termination bounds on iterations, model calls, tool calls, bytes, and tokens.
   - When `false`: `record_loop_iteration` and related guards become no-ops, leaving `run_model_loop` bounded only by model termination and `RetryLoopGuard`.
6. **`fast_reasoning` / `show_reasoning`**:
   - When `fast_provider` is configured (`try_fast_model`), a turn may settle in a single feedforward fast-model call (`finish_reason = "fast_model (...)"`) or escalate into the recurrent main `run_model_loop`, making the fast path conditionally acyclic vs. recurrent based on parsed confidence vs. `escalation_threshold()`.
   - `show_reasoning` controls presentation/persistence of `reasoning` fields parsed via `parse_thinking_tokens` without altering control-flow edges.
7. **External Tool Transports (MCP, Plugins, A2A, Mesh)**:
   - Built-in tools (`files`, `bash`, `rg`) are local I/O boundaries; MCP (`load_mcp` / `rmcp`), plugin tools (`spec-ai-plugin`), A2A (`crates/spec-ai-core/src/a2a.rs`), and Mesh (`crates/spec-ai-core/src/mesh.rs`) are opaque external boundaries that may themselves invoke remote agents (forming distributed multi-agent cycles invisible to local in-process spans unless W3C trace context is propagated via `spec_ai_otel::propagation`).
8. **Streaming Path (`run_step_streaming_internal` + `finalize_streaming_step_with_cancel`)**:
   - Splits a single turn across two caller-driven invocations (`execution.rs`), storing `streaming_safety` and `streaming_prompt` on `AgentCore` between stream start and finalization. If the stream is cancelled mid-flight, post-turn commits (`finalize_streaming_step_with_cancel`) must still preserve partial `last_turn_usage` and clean up `streaming_safety`.
9. **Lazy Memory Vector Backfill (`LAZY_BACKFILL_LIMIT` / `LAZY_BACKFILL_BATCH_SIZE`)**:
   - During `recall_memories_with_embedding` (`core/memory.rs`), messages with missing or cross-model embeddings are lazily re-embedded in bounded batches (up to 200 messages per call in batches of 64) and written back to `memory_vectors`. This makes recall **read-mostly with bounded lazy writes**, which is why `agent.memory.recall` is classified as a `Boundary` rather than pure `Feedforward`.
