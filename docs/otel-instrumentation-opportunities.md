# OpenTelemetry Instrumentation Opportunities

Inventory of places across the `spec-ai` workspace where spans, metrics, or events should be added as `spec-ai-otel` is wired into the binaries.

**Notes**

- Existing `tracing::{info,warn,error,debug}` logs and `agent_timing` stage logs are useful precursors, not OTel yet.
- Neocortex `TelemetrySample` / `docs/telemetry-schema.md` is simulation science telemetry (DuckDB samples), orthogonal to OTel unless bridged as metrics/events.
- `spec-ai-oui-app` already *consumes* OTLP traces for spatial UI; producers should emit names that render well there. It truncates span names to 20 characters and renders only scalar attributes, so prefer short dotted names (`agent.run`, `sync.peer.request`) and scalar attribute values.
- `spec-ai-otel` is implemented (`Toolkit`, `ToolkitBuilder`, samplers, OTLP exporters, `tracing`/log bridge layers, W3C inject/extract) but no crate depends on it yet. Every `OTEL*` row below therefore describes self-observability of a toolkit that is not yet wired into a binary.
- Prefer GenAI semantic conventions where applicable (`gen_ai.*`), plus HTTP/DB conventions for API and persistence.
- CLI caveat: `tracing_subscriber` is initialized inside `cli/server.rs` and `cli/repl.rs` only, and the one-shot path never installs a subscriber. The OTel provider/subscriber must be initialized *before* those call sites (or replaced by them), otherwise one-shot runs emit no spans and the `tracing` bridge is missing in the highest-value CLI mode.
- CLI caveat: `cli/mod.rs` exits via `std::process::exit`, which skips destructors and can drop buffered spans/events. The exit path needs an explicit exporter flush (see CLI28).

**Legend**

| Column | Meaning |
|--------|---------|
| Priority | P0 = critical path / ops must-have; P1 = high value; P2 = nice-to-have / diagnostic |
| Signal | Primary OTel signal(s) |
| Status | `none` = no structured OTel yet (may still have `tracing` logs) |

---

## Summary by priority

| Priority | Count | Focus |
|----------|----------------|-------|
| P0 | 79 | Agent turn/`RunEvent`, LLM calls, tools, HTTP query/stream, auth, safety, sync/mesh, DB, bootstrap, collective, OTel SDK lifecycle, cross-process trace propagation |
| P1 | 112 | Memory/graph expand, policy detail, MCP/plugins, persistence latency, CLI and core-REPL modes, learning, OCR load, neocortex internals, TUI app backend/stream, OUI ingest/render/input |
| P2 | 61 | Per-builtin tool detail, neocortex sim bridge, config cache, UI lifecycle, truncation/NLP extras, TUI widgets/layout, OUI widget/input detail |

---

## Opportunities

| ID | Crate | Location | Suggested signal | Suggested name | Why it matters | Priority | Status |
|----|-------|----------|------------------|----------------|----------------|----------|--------|
| A01 | spec-ai-core | `agent/core/execution.rs` — `AgentCore::run_step_internal` | span + histogram | `agent.run` / `agent.run.duration` | End-to-end turn latency, success/error, session/agent attrs; parent of all child work | P0 | none |
| A02 | spec-ai-core | `agent/core/execution.rs` — agent loop (`record_loop_iteration`) | counter + span event | `agent.loop.iterations` | Diagnoses multi-step tool loops and runaway agents | P0 | none |
| A03 | spec-ai-core | `agent/core/execution.rs` — main `provider.generate_with_attachments` | span + histogram + counters | `gen_ai.client.infer` / `gen_ai.client.token.usage` | LLM cost/latency/errors dominate ops; attrs: provider, model, finish_reason | P0 | none |
| A04 | spec-ai-core | `agent/core/execution.rs` — `fast_reasoning` | span + histogram | `agent.fast_reasoning` | Tracks hierarchical routing savings vs escalations | P0 | none |
| A05 | spec-ai-core | `agent/core/execution.rs` — early skip_model / auto_tool path | counter | `agent.auto_tool.completions` | Shows goal short-circuit rate (no LLM cost) | P1 | none |
| A06 | spec-ai-core | `agent/core/execution.rs` — `summarize_reasoning` | span + token counters | `agent.reasoning.summarize` | Extra model cost when `show_reasoning` is on | P2 | none |
| A07 | spec-ai-core | `agent/core/execution.rs` — streaming finalize path (if used via engine) | span + histogram | `agent.run.streaming` | Streaming UX vs batch latency/TTFT | P0 | none |
| A08 | spec-ai-core | `agent/core/mod.rs` — `log_timing` stages | histogram (replace/augment log) | `agent.stage.duration` | Already timed (`recall`, `build_prompt`, `store_user`, tools); promote to metrics | P0 | none (logs only) |
| A09 | spec-ai-core | `agent/engine.rs` — `AgentEngineFactory` / engine selection | counter + event | `agent.engine.selected` | Distinguishes LLM vs Neocortex vs Unified engines | P1 | none |
| A10 | spec-ai-core | `agent/builder.rs` — `AgentBuilder::build` / registry create | span | `agent.build` | Cold-start: tools, MCP, embeddings, persistence wiring | P1 | none |
| A11 | spec-ai-core | `agent/factory.rs` — `create_provider` / `resolve_api_key` | counter + event | `gen_ai.provider.create` / `llm.credentials.resolve_failed` | Provider misconfig / missing keys (no secret attrs) | P1 | none |
| A12 | spec-ai-core | `agent/providers/openai.rs` — `ModelProvider::generate` / `stream` | span + histogram | `gen_ai.openai.chat` | Provider-specific latency, HTTP status, retries | P0 | none |
| A13 | spec-ai-core | `agent/providers/anthropic.rs` — generate/stream | span + histogram | `gen_ai.anthropic.messages` | Same as OpenAI for Anthropic path | P0 | none |
| A14 | spec-ai-core | `agent/providers/ollama.rs` — generate/stream | span + histogram | `gen_ai.ollama.generate` | Local model availability and latency | P0 | none |
| A15 | spec-ai-core | `agent/providers/mlx.rs` — generate/stream | span + histogram | `gen_ai.mlx.chat` | On-device MLX inference health | P0 | none |
| A16 | spec-ai-core | `agent/providers/lmstudio.rs` — generate/stream | span + histogram | `gen_ai.lmstudio.chat` | Local OpenAI-compatible endpoint health | P0 | none |
| A17 | spec-ai-core | `agent/model.rs` — `ModelProvider` trait + `TokenUsage` | span + histogram | `llm.request` / `gen_ai.client.token.usage` | Shared provider boundary + prompt/completion tokens | P0 | none |
| A18 | spec-ai-core | `agent/core/tools.rs` — `execute_tool` | span + histogram + counter | `agent.tool.execute` | Tool name, success, denied, duration; child of `agent.run` | P0 | none |
| A19 | spec-ai-core | `agent/core/tools.rs` — `authorize_tool_call` / approval modes | counter + event | `agent.tool.approval` | Ask/auto/allow-all outcomes; security audit trail | P0 | none |
| A20 | spec-ai-core | `agent/core/tools.rs` — `is_tool_allowed` / policy check | counter | `agent.tool.policy_decision` | Allow vs deny rates by agent/tool | P0 | none |
| A21 | spec-ai-core | `agent/core/tools.rs` — `auto_approve_tool_call` | span | `agent.tool.auto_approve` | Extra LLM call for approval; latency + decision | P1 | none |
| A22 | spec-ai-core | `agent/core/tools.rs` — `log_tool_result` / `emit_tool_result` | counter + event | `agent.tool.result` | Success/failure by tool; already persisted | P0 | none |
| A23 | spec-ai-core | `agent/safety.rs` — `RunSafetyBudget` limit hits | counter + event | `agent.safety.limit_hit` | Critical: which limit fired (tokens, loops, tools, bytes) | P0 | none |
| A24 | spec-ai-core | `agent/safety.rs` — per-run budget recorders | counter + histogram | `agent.safety.model_calls` / `agent.safety.tool_calls` / `llm.tokens` | Budget consumption and token spend during run | P0 | none |
| A25 | spec-ai-core | `agent/core/memory.rs` — `recall_memories` | span + histogram | `agent.memory.recall` | Semantic recall latency and hit counts | P0 | none |
| A26 | spec-ai-core | `agent/core/memory.rs` — `store_message_with_reasoning` | span + counter | `agent.memory.store` | Persist + optional embed + auto_graph | P0 | none |
| A27 | spec-ai-core | `agent/core/prompt.rs` — `build_prompt` | span + histogram | `agent.prompt.build` / `agent.prompt.chars` | Prompt assembly size/time (context bloat) | P0 | none |
| A28 | spec-ai-core | `agent/core/goals.rs` — `create_goal_context` / `update_goal_status` | span + counter | `agent.goal` | Graph-driven planning success/failure | P1 | none |
| A29 | spec-ai-core | `agent/skills.rs` — `SkillScanner` | span + counter | `agent.skills.scan` | Skill discovery failures at startup | P2 | none |
| A30 | spec-ai-core | `agent/transcription.rs` + providers (`vttrs`) | span + histogram | `transcription.request` | External ASR latency/errors | P1 | none |
| A31 | spec-ai-core | `embeddings.rs` — `embed` / `embed_batch` | span + histogram | `embeddings.create` | Embedding API latency and batch size | P0 | none |
| A32 | spec-ai-core | `ocr.rs` — `NemotronOcr::extract` / `extract_image` | span + histogram + counter | `ocr.extract` | Local ONNX OCR latency, yield, failure rate | P0 | none |
| A33 | spec-ai-core | `mesh.rs` — `MeshClient` register/heartbeat/send/get/ack | span + counter + gauge | `mesh.registry` / `mesh.message` | Join, liveness, messaging, inbox depth | P0 | none |
| A34 | spec-ai-core | `bootstrap_self.rs` — `run_with_plugins_mode` + per-plugin loop | span + counter | `bootstrap.run` / `bootstrap.plugin.run` | End-to-end bootstrap and per-plugin node/edge counts | P0 | none |
| A35 | spec-ai-core | `spec.rs` / `engine.rs` — `run_spec` | span + counter | `agent.run_spec` | Spec-driven runs vs freeform chat | P1 | none |
| A36 | spec-ai-core | `agent/output.rs` + `emit_event` — `RunEvent` variants | event | `agent.run_event.*` | Bridge existing machine-readable run events 1:1 to OTel | P0 | none |
| A37 | spec-ai-core | `agent/core/execution.rs` — early-terminate / SDK `tool_calls` | counter | `agent.loop.early_terminate` / `agent.tool_calls.requested` | Completion without tools vs tool-call volume | P1 | none |
| A38 | spec-ai-core | `agent/core/execution.rs` — `evaluate_graph_for_next_action` | span + counter | `agent.graph.recommend` | Graph steering latency and recommendation presence | P1 | none |
| A39 | spec-ai-core | `agent/core/tools.rs` — `prompt_for_tool_permission` | span + counter | `agent.tool.ask_user` | Interactive approval wait / non-interactive denials | P1 | none |
| A40 | spec-ai-core | `agent/core/memory.rs` — graph expand / keyword fallback | span + counter | `agent.memory.graph_expand` / `agent.memory.recall.fallback` | Graph fanout cost and embeddings-unavailable rate | P1 | none |
| A41 | spec-ai-core | `agent/core/memory.rs` — `build_graph_for_message` | span + counter | `agent.graph.auto_build` | Auto-graph construction cost per message | P1 | none |
| A42 | spec-ai-core | `agent/safety.rs` — `check_delegation_depth` | counter | `agent.safety.delegation_depth_exceeded` | Mesh/collective recursion guard hits | P1 | none |
| A43 | spec-ai-core | `agent/builder.rs` — default allow-all policy injection | event | `policy.default_allow_injected` | Security-relevant default when persistence has no rules | P1 | none |
| A44 | spec-ai-core | `agent/function_calling.rs` — parse tool calls | counter | `llm.tool_call.parse` / `llm.tool_call.parse_failed` | Tool-call schema/parse reliability | P1 | none |
| A45 | spec-ai-core | `ocr.rs` — `NemotronOcr::load` | span + counter | `ocr.model.load` | Heavy model cold-start impact | P1 | none |
| A46 | spec-ai-core | `embeddings.rs` — input truncation | counter | `embeddings.input.truncated` | Silent truncation affecting recall quality | P2 | none |
| A47 | spec-ai-core | `bootstrap_self/plugins/*` — rust_cargo / universal_code | span + histogram | `bootstrap.plugin.*` | Per-plugin bootstrap phase cost and scale | P1 | none |
| A48 | spec-ai-core | `neocortex/unified_agent.rs` — `UnifiedCortexAgent::run_step` | span | `neocortex.unified.run_step` | Unified cortex turn latency (distinct from laminar adapter) | P1 | none |
| A49 | spec-ai-core | providers — HTTP/status error branches | event + counter | `llm.request.error` | Error taxonomy by provider/status for alerts | P0 | none |
| T01 | spec-ai-core | `tools/mod.rs` — `ToolRegistry::execute_with_context` | span + histogram | `tool.execute` | Central tool dispatcher (all builtins/plugins/MCP) | P0 | none |
| T02 | spec-ai-core | `tools/mod.rs` — `load_plugins` | span + counter | `tool.plugin.load` | Plugin load success/fail/override counts | P1 | none |
| T03 | spec-ai-core | `tools/mod.rs` — `load_mcp_servers` | span + counter | `tool.mcp.connect` | MCP server connect failures (already logged) | P0 | none |
| T04 | spec-ai-core | `tools/mcp.rs` — `McpManager::connect_stdio` / tool invoke | span + histogram | `tool.mcp.call` | Per-MCP-tool RPC latency | P0 | none |
| T05 | spec-ai-core | `tools/plugin_adapter.rs` — plugin tool execute | span + counter | `plugin.tool.execute` | FFI/plugin boundary latency and failures | P0 | none |
| T06 | spec-ai-core | `tools/builtin/shell.rs` + `bash.rs` | span + counter | `tool.shell.execute` / `tool.bash.denied` | High-risk side effects; exit code, timeout, denylist | P0 | none |
| T07 | spec-ai-core | `tools/builtin/file_read.rs` / `file_write.rs` / `file_extract.rs` | span + histogram | `tool.file.io` / `tool.file_extract.ocr` | I/O volume/latency; extract vs OCR path split | P1 | none |
| T08 | spec-ai-core | `tools/builtin/web_search.rs` / `web_scraper.rs` | span + histogram | `tool.web_search` / `tool.web_scrape` | External HTTP dependency latency/status/bytes | P1 | none |
| T09 | spec-ai-core | `tools/builtin/generate_code.rs` | span + token metrics | `tool.generate_code` | Nested model calls (debits safety budget) | P0 | none |
| T10 | spec-ai-core | `tools/builtin/audio_transcription.rs` | span + histogram | `tool.audio_transcribe` | Transcription session start/duration/errors | P1 | none |
| T11 | spec-ai-core | `tools/builtin/graph.rs` — CRUD + sync action | span + counter | `tool.graph.op` / `graph.sync.full` | Graph mutations and user-triggered sync via tool | P0 | none |
| T12 | spec-ai-core | `tools/builtin/mesh_communication.rs` — send/poll/query | span + histogram | `mesh.message.send` / `mesh.message.poll` | Agent mesh send latency and inbox depth | P0 | none |
| T13 | spec-ai-core | `tools/builtin/collective.rs` — delegate/propose/vote/workflow | span + counter | `mesh.delegate_task` / `mesh.proposal` / `mesh.workflow` | Collective entry points from agent tools | P0 | none |
| T14 | spec-ai-core | `tools/builtin/{rg,grep,search,prompt,skill,calculator}.rs` | histogram (shared attrs) | `tool.builtin` / `tool.prompt_user` | Code search hits; HITL wait on prompt_user | P2 | none |
| T15 | spec-ai-core | `tools/mod.rs` — registry size / delegation_depth | gauge | `tools.registry.size` / `tool.delegation.depth` | Tool inventory and nested collective depth | P1 | none |
| N01 | spec-ai-core | `neocortex/agent_adapter.rs` — `run_step` | span + histogram | `neocortex.agent.run` | SNN engine turn latency vs LLM path | P0 | none |
| N02 | spec-ai-core | `neocortex/core.rs` / kernel step | histogram / gauge | `neocortex.sim.step.duration` | Simulation step cost (hot path; sample carefully) | P1 | none |
| N03 | spec-ai-core | `neocortex/telemetry.rs` — sample emit | gauge / event bridge | `neocortex.telemetry.sample` | Bridge science samples → OTel metrics for dashboards | P2 | none |
| N04 | spec-ai-core | `neocortex/agent_adapter.rs` — save telemetry to DuckDB | counter | `neocortex.telemetry.persist_error` | Persist failures already warned; count them | P1 | none |
| N05 | spec-ai-core | `neocortex/experiments.rs` | span + event | `neocortex.experiment.run` | Experiment run lifecycle for research ops | P1 | none |
| N06 | spec-ai-core | `neocortex/effects.rs` — structural/weight events | counter | `neocortex.plasticity.events` | Plasticity/structural change rates | P2 | none |
| N07 | spec-ai-core | `neocortex/unified.rs` — unified step/config | span attrs | `neocortex.unified` | Configuration/mechanism bitmap as span attrs | P2 | none |
| N08 | spec-ai-core | `neocortex/kernel.rs` — `integrate_voltage`, `synaptic_currents`, `nmda_unblock`, `update_stdp_trace` | span + histogram | `neocortex.kernel.step` | Biophysical hot path per neuron per tick; sample, never span every call | P1 | none |
| N09 | spec-ai-core | `neocortex/neuron.rs` — `Neuron::apply_ff_drive` / `apply_fb_drive` / `integrate`, `firing_rate`, `isi_cv` | histogram + gauge | `neocortex.neuron.step` | Firing rate and ISI CV are the primary simulation health signals | P1 | none |
| N10 | spec-ai-core | `neocortex/synapse.rs` — `g_ampa` / `g_nmda` / `g_gaba`, `on_pre_spike` | histogram | `neocortex.synapse.update` | Synaptic conductance decay and weight dynamics | P2 | none |
| N11 | spec-ai-core | `neocortex/plasticity.rs` — `STDPEligibility::on_pre_spike`/`on_post_spike`/`consolidate`, `SynapticScaling::scale`, `BudgetScaling::normalize_outgoing` | span + counter | `neocortex.plasticity.stdp` / `neocortex.plasticity.scale` | Weight-change volume and consolidation rate (N06 counts events only) | P1 | none |
| N12 | spec-ai-core | `neocortex/structural.rs` — `StructuralPlasticity::step`, `MotifDetector::detect_ff_chains`/`detect_divergent`/`detect_convergent`, `RewiringStrategy::apply` | span + counter + gauge | `neocortex.structural.step` / `neocortex.structural.rewire` | Rewiring cost, motif detection, and net connectivity change | P1 | none |
| N13 | spec-ai-core | `neocortex/astrocyte.rs` — `Astrocyte::integrate`, `compute_population_k_influx`, `update_reversal_potentials` | histogram + counter | `neocortex.astrocyte.integrate` | Slow-timescale metabolic coupling; desync shows up as anomalies | P2 | none |
| N14 | spec-ai-core | `neocortex/adjacency.rs` — `Adjacency::add_synapse`, `NeuronAdjacency::degree` | gauge + counter | `neocortex.adjacency.degree` | Fan-in/fan-out distribution; the target set for structural rewiring | P2 | none |
| N15 | spec-ai-core | `neocortex/column.rs` — `CorticalColumnBuilder::build` (motif wiring) | span + counter | `neocortex.column.build` | Column assembly cold start; large motif counts dominate cost | P1 | none |
| N16 | spec-ai-core | `neocortex/views.rs` — `KuramotoOrderParameter::update_phases`/`compute_r`, `LFPProxy::compute`, `SpectralEnvelope::compute` | histogram + gauge | `neocortex.view.coherence` / `neocortex.view.lfp` | Coherence and LFP views feed `TelemetrySample`; bridge to the N03 sample exporter | P2 | none |
| N17 | spec-ai-core | `neocortex/coupling.rs` — `CouplingState::update_from_discrete` / `step`, `set_reward` / `set_surprise` | span + gauge | `neocortex.coupling.step` | Discrete↔laminar coupling drift and reward/surprise injection | P1 | none |
| N18 | spec-ai-core | `neocortex/discrete_memory.rs` — `SDR::overlap` / `jaccard` / `union` / `intersection`, `DistalSegment` | histogram + counter | `neocortex.memory.sdr` / `neocortex.memory.overlap` | Sparse-distributed recall quality (overlap/jaccard) drives discrete-memory accuracy | P1 | none |
| N19 | spec-ai-core | `neocortex/persistence.rs` — `SerializableSnapshot::save`/`load`, `CheckpointManager::maybe_save` / `load_latest`, `export_telemetry_csv` | span + counter | `neocortex.snapshot.save` / `neocortex.checkpoint` | Checkpoint cadence and load failures; snapshot size attrs explain slow saves | P1 | none |
| N20 | spec-ai-core | `neocortex/unified_config.rs` — `UnifiedCorticalConfig::validate` / `from_preset`, `MechanismSwitches::to_bitmap` | span + event | `neocortex.config.validate` | Invalid config or silent preset fallback before a run starts | P1 | none |
| N21 | spec-ai-core | `neocortex/decoder.rs` — `OnlineDecoder::predict` / `update` / `update_soft`, `DecoderTrainer::train_step` / `evaluate` | span + counter | `neocortex.decoder.predict` / `neocortex.decoder.train` | Decoding accuracy and online training cost | P2 | none |
| P01 | spec-ai-policy | `policy/mod.rs` — `PolicyEngine::check` | counter + histogram | `policy.check` / `policy.decision` | Allow/deny by action/resource; security SLIs | P0 | none |
| P02 | spec-ai-policy | `policy/mod.rs` — load/reload/save persistence | span + counter | `policy.reload` | Policy drift / reload failures | P1 | none |
| P03 | spec-ai-policy | `plugin/mod.rs` — policy plugin init/shutdown | counter + event | `policy.plugin` | Plugin policy extension failures | P1 | none |
| P04 | spec-ai-policy | `policy/mod.rs` — default deny / rule matched | counter | `policy.decision.default_deny` / `policy.rule.matched` | Unmatched default-deny rate and which rule fired | P0 | none |
| PL1 | spec-ai-plugin | `loader.rs` — `load_directory` / `load_plugin` | span + counter | `plugin.load` | Dynamic library discovery + per-lib ABI failures | P0 | none |
| PL2 | spec-ai-plugin | `abi.rs` — version mismatch / execute boundary | counter + span | `plugin.abi.version_mismatch` / `plugin.abi.tool.execute` | Incompatible plugins and FFI call boundary | P1 | none |
| PL3 | spec-ai-plugin | `error.rs` — `PluginError` at load sites | counter + event | `plugin.error` | Typed error taxonomy for ops dashboards | P1 | none |
| API01 | spec-ai-api | `api/server.rs` — `start` / listen TLS or HTTP | span + event | `http.server.start` | Server lifecycle, bind address, TLS mode | P0 | none |
| API02 | spec-ai-api | `api/server.rs` — `TraceLayer` (tower-http) | HTTP spans (ensure OTel bridge) | `http.server.request` | Already has TraceLayer; wire to OTel exporter (tower spans alone are not OTel export) | P0 | none (logs only) |
| API03 | spec-ai-api | `api/handlers.rs` — `query` | span + histogram | `http.route.query` | Primary agent HTTP entry; status + agent + duration | P0 | none |
| API04 | spec-ai-api | `api/handlers.rs` — `stream_query` | span + histogram | `http.route.stream` | Streaming query TTFT and disconnects | P0 | none |
| API05 | spec-ai-api | `api/handlers.rs` — `health_check` | gauge | `http.health` | Active sessions / readiness for load balancers | P1 | none |
| API06 | spec-ai-api | `api/handlers.rs` — `list_agents` | counter | `http.route.agents` | Discovery traffic | P2 | none |
| API07 | spec-ai-api | `api/handlers.rs` — `generate_token` / `hash_password` | counter + event | `auth.token` / `auth.hash` | Auth ops (no secrets in attrs) | P0 | none |
| API08 | spec-ai-api | `api/middleware.rs` — `auth_middleware` | counter | `auth.middleware` | Unauthorized vs ok rates | P0 | none |
| API09 | spec-ai-api | `api/auth.rs` — validate/verify | counter | `auth.validate` | Token validation failures | P0 | none |
| API10 | spec-ai-api | `api/tls.rs` — cert generate/load | event | `tls.cert` | Cert generation/save failures | P1 | none |
| API11 | spec-ai-api | `api/mesh.rs` — register/heartbeat/send/get/ack | span + counter | `mesh.registry` / `mesh.message` | Mesh membership and message throughput | P0 | none |
| API12 | spec-ai-api | `api/sync_handlers.rs` — request/apply/toggle/conflicts | span + counter | `sync.http` | Sync API error rates and latency | P0 | none |
| API13 | spec-ai-api | `api/graph_handlers.rs` — node/edge CRUD + changelog stream | span + histogram | `graph.http` | Graph API load and stream health | P1 | none |
| API14 | spec-ai-api | `api/graph_handlers.rs` — `bootstrap_graph` | span + histogram + counter | `graph.bootstrap` | Expensive repo ingest; size attrs explain load spikes | P0 | none |
| API15 | spec-ai-api | `sync/coordinator.rs` — `start` / sync cycle / retries | span + counter | `sync.coordinator` | Background sync success, retries, conflicts | P0 | none |
| API16 | spec-ai-api | `api/handlers.rs` — `create_agent` | span + counter | `http.route.agent.create` | Isolates agent-profile/build failures from run-step failures | P1 | none |
| API17 | spec-ai-api | `api/auth.rs` — `AuthService::new` / credential load | event + counter | `auth.init` | Startup auth disable/fallback is a silent security posture change | P0 | none |
| API18 | spec-ai-api | `api/mesh.rs` — `MeshRegistry` register/stale/leader | gauge + event | `mesh.instance.count` / `mesh.leader.change` | Leader failover and stale eviction | P0 | none |
| API19 | spec-ai-api | `api/mesh.rs` — message persist path | counter + event | `mesh.message.persist_failed` | Dropped durable messages break collective protocols | P0 | none |
| API20 | spec-ai-api | `api/mesh.rs` — `MeshClient` outbound ops | span + histogram | `mesh.client` | Member→leader RTT and error rates | P1 | none |
| API21 | spec-ai-api | `api/graph_handlers.rs` — `stream_changelog` | gauge + counter | `graph.changelog.subscribers` / `graph.changelog.poll_errors` | Long-lived SSE polls can leak or spam DB | P1 | none |
| API22 | spec-ai-api | `sync/coordinator.rs` — `run_sync_cycle` / `sync_with_peer` | span + histogram | `sync.cycle` / `sync.peer` | Per-peer RTT localizes partitions; cycle errors hide divergence | P0 | none |
| API23 | spec-ai-api | `sync/coordinator.rs` — `SyncCoordinator::sync_with_peer`, `api/sync_handlers.rs` — `handle_sync_request` | span + histogram | `sync.peer.request` | Cross-instance graph sync is the fan-out hop that orphans peer work; inject `traceparent` on the client and extract it on the peer | P0 | none |
| API24 | spec-ai-api | `api/server.rs` — `build_router` / `TraceLayer::new_for_http`, `api/middleware.rs` — `auth_middleware` | HTTP span (context extract) | `http.server.request` | The tower `TraceLayer` creates spans but never extracts an incoming `traceparent`; extraction must run before the handlers | P0 | none |
| API25 | spec-ai-core / spec-ai-api | `mesh.rs` — `MeshClient` (`send_message`, `get_messages`, `acknowledge_messages`), `api/mesh.rs` — mesh handlers | span + counter | `mesh.client.request` / `mesh.server.request` | Mesh hops join per-instance traces into one mesh-wide trace; heartbeat traffic must be sampled, not spanned per message | P1 | none |
| CLI01 | spec-ai-cli | `cli/mod.rs` — `run` command dispatch | span + event | `cli.invoke` | Entry mode: one-shot, specs, server, experiment, TUI | P1 | none |
| CLI02 | spec-ai-cli | `cli/one_shot.rs` — `run_one_shot` | span + histogram | `cli.one_shot` | Non-interactive run SLI (exit code, duration) | P0 | none |
| CLI03 | spec-ai-cli | `cli/specs.rs` — `run_spec_file` / `run_specs_command` | span + counter | `cli.spec.run` | Spec batch pass/fail | P0 | none |
| CLI04 | spec-ai-cli | `cli/server.rs` — `start_server` / `start_mesh_member` | span + event | `cli.server.start` | Server/mesh join lifecycle; leader vs auto-join | P0 | none |
| CLI05 | spec-ai-cli | `cli/repl.rs` — REPL start / turn | span | `cli.repl` | Interactive session boot and turn latency | P2 | none |
| CLI06 | spec-ai-cli | `experiments.rs` — experiment subcommands | span + event | `cli.experiment` | Research experiment runs | P1 | none |
| CLI07 | spec-ai-cli | `cli/one_shot.rs` — DuckDB lock conflict branch | event + counter | `cli.db_lock_conflict` | Contended DB locks are a common multi-instance failure | P0 | none |
| CLI08 | spec-ai-cli | `cli/server.rs` — port probe / health join detection | counter + histogram | `cli.server.port_probe` / `cli.mesh.join_detect` | Failed join detection causes exit or wrong topology | P1 | none |
| CLI09 | spec-ai-cli | `cli/server.rs` — heartbeat / cleanup background tasks | gauge + counter | `cli.mesh.heartbeat.failures` | Membership maintenance health for leaders | P1 | none |
| CLI10 | spec-ai-cli | `cli/server.rs` — graceful shutdown + deregister | span + event | `cli.server.shutdown` | Incomplete deregister leaves stale peers | P1 | none |
| CLI11 | spec-ai-cli | `cli/mod.rs` — approval mode override (`--auto` / `--dangerously-allow-all`) | event + counter | `cli.approval.override` | Security posture change per invocation (mode attr only, no args) | P1 | none |
| CLI12 | spec-ai-cli | `cli/mod.rs` — engine override + `FAST_MODE` resolution | event | `cli.flags.resolve` | Records effective engine/fast-mode so runs are comparable | P2 | none |
| CLI13 | spec-ai-cli | `cli/one_shot.rs` — `print_run_events` / `write_run_event` | counter + histogram | `cli.one_shot.event` | Event stream volume/format; stdout write errors break machine-readable output | P2 | none |
| CLI14 | spec-ai-cli | `cli/one_shot.rs` — `agent.load_mcp` before the run | span + counter | `cli.mcp.load` | One-shot mode loads MCP servers on every invocation; failures abort the run | P1 | none |
| CLI15 | spec-ai-cli | `cli/repl.rs` — `CliState::initialize_with_path_and_engine` | span + event | `cli.state.init` | Config load + agent build cold start, separate from the REPL turn loop | P1 | none |
| CLI16 | spec-ai-cli | `cli/repl.rs` — tracing subscriber init + MCP load | span + event | `cli.repl.bootstrap` | Effective log filter and MCP readiness before the first turn | P2 | none |
| CLI17 | spec-ai-cli | `cli/specs.rs` — `collect_spec_files` (walkdir + `SPEC_CACHE`) | span + counter | `cli.spec.discover` | Spec discovery cost, cache hit rate, skipped/ignored paths | P1 | none |
| CLI18 | spec-ai-cli | `cli/specs.rs` — `AgentSpec::from_file` parse | span + counter | `cli.spec.parse` | Malformed spec files abort the batch; parse errors are per-file | P1 | none |
| CLI19 | spec-ai-cli | `cli/specs.rs` — required-tool verification failure branch | counter + event | `cli.spec.required_tool_missing` | Spec declared a tool that never ran successfully (silent pass/fail flip) | P1 | none |
| CLI20 | spec-ai-cli | `cli/server.rs` — leader self-registration + capabilities | event + counter | `cli.mesh.self_register` | Leader role, advertised capabilities, profile count | P1 | none |
| CLI21 | spec-ai-cli | `cli/server.rs` — embeddings API key resolution (`ENV:` / file) | event | `cli.embeddings.key_source` | Whether a key was found, and via which source (never the key) | P1 | none |
| CLI22 | spec-ai-cli | `cli/server.rs` — tool registry construction (builtins + skills dirs + MCP) | span | `cli.tools.init` | Server-side tool inventory cold start | P1 | none |
| CLI23 | spec-ai-cli | `cli/server.rs` — TLS cert generation / fingerprint (`ApiServer::new`) | event | `cli.server.tls` | Cert provisioning failures at server boot | P2 | none |
| CLI24 | spec-ai-cli | `experiments.rs` — experiment config parse (TOML→JSON fallback) | span + counter | `cli.experiment.config_parse` | Format detection errors; silent JSON fallback on TOML files | P1 | none |
| CLI25 | spec-ai-cli | `experiments.rs` — suite loops (compare/ablate/sequence/anomaly/reward) | span + counter | `cli.experiment.run` | Per-experiment duration and failure rate inside a suite | P1 | none |
| CLI26 | spec-ai-cli | `experiments.rs` — telemetry CSV/JSONL artifact output | counter + event | `cli.experiment.artifact` | Where results were written and whether the write succeeded | P2 | none |
| CLI27 | spec-ai-cli | `cli/args.rs` — clap parse / argument validation | counter | `cli.args.parse_error` | Usage-error rate; distinguishes bad flags from runtime failures | P2 | none |
| CLI28 | spec-ai-cli | `cli/mod.rs` — `std::process::exit` call sites | event | `cli.exit` | Exit-code distribution by mode; spans must be flushed before exit | P1 | none |
| CORECLI01 | spec-ai-core | `cli/mod.rs` — `parse_command` | counter + event | `core.cli.command.parse` | Slash-command parsing drives the REPL; unknown commands fall back to help, so label the command variant only | P2 | none |
| CORECLI02 | spec-ai-core | `cli/mod.rs` — `CliState::initialize` / `initialize_with_path` / `initialize_with_path_and_engine` (shared `new_with_config_and_engine`) | span + event | `core.cli.state.init` | Core REPL cold start: config load, agent build, DB open — the library behind CLI15 | P1 | none |
| CORECLI03 | spec-ai-core | `cli/mod.rs` — `CliState::handle_line` | span + counter | `core.cli.command.handle` | Command and free-text dispatch; parent of the agent turn, attribute the command variant only | P1 | none |
| CORECLI04 | spec-ai-core | `cli/mod.rs` — `CliState::run_repl` | span + counter | `core.cli.repl` | Core REPL loop: paste mode, ESC interrupt, speech toggle, persistence checkpoint | P2 | none |
| CORECLI05 | spec-ai-core | `cli/mod.rs` — `CliState::maybe_speak_response` | event + counter | `core.cli.speech.playback` | macOS-only TTS path; a successful spawn is not proof of playback, and the spoken text must not be attached | P2 | none |
| CORECLI06 | spec-ai-core | `cli/formatting.rs` — `render_run_stats` | histogram | `core.cli.format.run_stats` | Run-stat rendering cost on the UI thread; extend to the other `render_*` helpers only if they dominate | P2 | none |
| CFG01 | spec-ai-config | `config/` — `AppConfig::load` / `load_from_file` | span + event | `config.load` | Parse/missing-config failures and silent default creation | P0 | none |
| CFG02 | spec-ai-config | `persistence/` — DuckDB open (`with_instance_id`) | span | `db.open` | DB open/dir create/migration chain root span | P0 | none |
| CFG03 | spec-ai-config | `persistence/migrations.rs` — `run` | span + event | `db.migrate` | Migration success/failure (data loss risk) | P0 | none |
| CFG04 | spec-ai-config | `persistence/mod.rs` — message insert/list/prune | histogram | `db.messages` | Hot-path message I/O latency | P1 | none |
| CFG05 | spec-ai-config | `persistence/mod.rs` — memory vector insert/recall | histogram | `db.memory` | Vector recall is CPU-heavy cosine scan today | P1 | none |
| CFG06 | spec-ai-config | `persistence/mod.rs` — `log_tool` | counter | `db.tool_log` | Tool audit log write failures | P1 | none |
| CFG07 | spec-ai-config | repositories (graph, mesh, policy, sync, transcriptions, neocortex_telemetry) | histogram (by repo) | `db.query` | Per-repository latency/errors via shared executor | P1 | none |
| CFG08 | spec-ai-config | `persistence/mod.rs` — `checkpoint` | span | `db.checkpoint` | Checkpoint duration under load / shutdown durability | P1 | none |
| CFG09 | spec-ai-config | `persistence/storage_adaptors/query.rs` — `QueryExecutor` | histogram + counter | `db.query.duration` / `db.query.errors` | Central SQL choke point; op attrs show contention | P0 | none |
| CFG10 | spec-ai-config | `persistence/migrations.rs` — FORCE CHECKPOINT after apply | span + event | `db.migrate.checkpoint` | Checkpoint failures leave WAL/schema inconsistencies | P0 | none |
| CFG11 | spec-ai-config | `config/` — `AppConfig::validate` / `AgentRegistry` misses | counter + event | `config.validate` / `config.agent.registry.miss` | Invalid providers and agent-not-found before runtime | P1 | none |
| CFG12 | spec-ai-config | `config/cache.rs` — `ConfigCache` store/load/changed | counter + event | `config.cache` | Effective-config drift across restarts | P2 | none |
| KG01 | spec-ai-knowledge-graph | `graph_store.rs` — insert/update/delete node/edge | span + counter | `graph.store.mutate` | Graph mutation throughput/errors | P1 | none |
| KG02 | spec-ai-knowledge-graph | `graph_store.rs` — `find_shortest_path` / `traverse_neighbors` | span + histogram | `graph.store.query` | Expensive graph queries; hop/depth attrs | P1 | none |
| KG03 | spec-ai-knowledge-graph | `graph_store.rs` — changelog append/get/prune | histogram + counter | `graph.changelog` | Changelog volume predicts sync bandwidth | P0 | none |
| KG04 | spec-ai-knowledge-graph | `vector_clock.rs` — compare/merge (via sync callers) | counter | `graph.clock.conflict` | Concurrency detection rate | P2 | none |
| KG05 | spec-ai-knowledge-graph | `graph_store.rs` — `graph_mark_*_deleted` tombstones | counter | `graph.tombstone.create` | Tombstones drive incremental sync correctness | P1 | none |
| KG06 | spec-ai-knowledge-graph | `graph_store.rs` — `graph_list_conflicts` | gauge + counter | `graph.conflicts.open` | Open conflict backlog for operators | P1 | none |
| KG07 | spec-ai-knowledge-graph | `graph_store.rs` — `get_graph_node` / `get_graph_edge` | span + histogram | `graph.store.get` | Point-read path (agent recall, API detail routes) | P1 | none |
| KG08 | spec-ai-knowledge-graph | `graph_store.rs` — `list_graph_nodes` / `list_graph_edges` | span + histogram | `graph.store.list` | Paginated listing (default `LIMIT 100`); result count + node_type attr | P1 | none |
| KG09 | spec-ai-knowledge-graph | `graph_store.rs` — `count_graph_nodes` / `count_graph_edges` | gauge | `graph.nodes` / `graph.edges` | Graph size per session; leading driver of query cost and sync payload size | P1 | none |
| KG10 | spec-ai-knowledge-graph | `graph_store.rs` — `graph_sync_state_get` / `graph_sync_state_update` | span + counter | `graph.sync_state` | Vector-clock storage per (instance, session, graph); sync correctness depends on it | P1 | none |
| KG11 | spec-ai-knowledge-graph | `graph_store.rs` — `graph_set_sync_enabled` / `graph_get_sync_enabled` | event + counter | `graph.sync.enabled` | Per-graph sync toggle; silent disablement explains "nothing syncs" | P1 | none |
| KG12 | spec-ai-knowledge-graph | `graph_store.rs` — `graph_set_sync_config` / `graph_get_sync_config` | span + event | `graph.sync.config` | Conflict-resolution strategy + sync interval changes; drift across instances | P1 | none |
| KG13 | spec-ai-knowledge-graph | `graph_store.rs` — `graph_changelog_prune` | span + counter | `graph.changelog.prune` | Long-running delete write; contends with sync reads and grows unbounded if it fails | P1 | none |
| KG14 | spec-ai-knowledge-graph | `graph_store.rs` — `*_with_sync` reads + `graph_update_*_sync_metadata` | span + counter | `graph.store.sync_read` / `graph.store.sync_meta_update` | Sync-aware read path and metadata writes used by the sync engine | P2 | none |
| KG15 | spec-ai-knowledge-graph | `vector_clock.rs` — `merge` / `compare` / `happens_before` / `is_concurrent` | counter + histogram | `graph.clock.merge` / `graph.clock.compare` | Direct clock ops (not just via sync callers); concurrent-ordering detection rate | P2 | none |
| GS01 | spec-ai-graph-sync | `engine.rs` — `sync_full` / `sync_incremental` / `apply_sync` | span + histogram | `sync.engine` | Full vs incremental sync duration + payload size | P0 | none |
| GS02 | spec-ai-graph-sync | `engine.rs` — conflict/apply failures | counter + event | `sync.conflict` | Manual-review conflicts (already warned) | P0 | none |
| GS03 | spec-ai-graph-sync | `resolver.rs` — `resolve_node_conflict` / `resolve_edge_conflict` | span + counter | `sync.resolve` | Auto-resolve vs manual outcomes | P0 | none |
| GS04 | spec-ai-graph-sync | `protocol.rs` — request/response/ack/conflict messages | counter | `sync.protocol.message` | Protocol message mix for mesh sync | P2 | none |
| GS05 | spec-ai-graph-sync | `engine.rs` — `decide_sync_strategy` | span + counter | `sync.strategy.decide` | Full vs incremental choice dominates transfer cost | P1 | none |
| GS06 | spec-ai-graph-sync | `resolver.rs` — semantic / type-mismatch detection | event + counter | `sync.conflict.semantic` | Hard conflicts need alertable events beyond warn logs | P1 | none |
| GS07 | spec-ai-graph-sync | `persistence.rs` — `SyncPersistence` trait implementation | histogram + counter | `sync.persistence` | DB boundary for the sync engine; currently only visible indirectly via KG03 | P1 | none |
| GS08 | spec-ai-graph-sync | `resolver.rs` — `merge_json_properties` / `apply_type_specific_merge` | span + counter | `sync.merge` | Actual merge path (deep JSON + per-type rules); merge failures cause divergence | P1 | none |
| GS09 | spec-ai-graph-sync | `resolver.rs` — `get_conflict_log` / `clear_conflict_log` | gauge + counter | `sync.conflict.backlog` | Unresolved conflict backlog and clear rate | P1 | none |
| GS10 | spec-ai-core | `sync/persistence_impl.rs` — `SyncPersistenceAdapter` (`impl SyncPersistence`) | span + histogram + counter | `sync.persistence` | Core-side DB adapter behind the sync engine; one boundary with a bounded operation label, not a span per forwarded method | P1 | none |
| COL01 | spec-ai-collective | `orchestration.rs` — workflow start / stage complete/fail | span + histogram + counter | `collective.workflow` / `collective.workflow.stage` | Multi-agent workflow stage latency and failure SLOs | P0 | none |
| COL02 | spec-ai-collective | `delegation.rs` — route / accept / complete / fail | span + counter | `collective.delegation` | End-to-end delegated task lifecycle | P0 | none |
| COL03 | spec-ai-collective | `consensus.rs` — propose / vote / resolve / expire | span + counter | `collective.consensus` | Quorum outcomes and expiry | P0 | none |
| COL04 | spec-ai-collective | `specialization.rs` — routing / stale cleanup / gaps | gauge + counter | `collective.specialist` | Specialist availability and uncovered domains | P1 | none |
| COL05 | spec-ai-collective | `capability.rs` — `record_task_outcome` / route | counter + histogram | `collective.capability` | Domain proficiency updates and routing misses | P1 | none |
| COL06 | spec-ai-collective | `learning.rs` — strategy add/import/query/share | counter + histogram | `collective.learning` | Shared strategy growth and retrieval latency | P1 | none |
| COL07 | spec-ai-collective | `delegation.rs` — `cleanup_expired` | counter | `collective.delegation.expired` | Expired tasks indicate deadline/mesh delay | P1 | none |
| COL08 | spec-ai-collective | `orchestration.rs` — active executions gauge | gauge | `collective.workflow.active` | In-flight workflow backlog | P1 | none |
| UI01 | spec-ai-tui-app | `lib.rs` — `run_tui_with_engine` / `AppRunner::run`, `handlers.rs` — `submit_text` | span | `tui.turn` | Interactive UI → agent latency; the parent span for UI05/UI06 | P1 | none |
| UI02 | spec-ai-oui-app | `receiver.rs` — `OtlpTraceReceiver::export` (OTLP trace service only) | counter + histogram | `oui.otel.ingest` | Consumer-side: ingest rate, parse errors; traces only, there is no OTLP logs/metrics receiver | P1 | partial |
| UI03 | spec-ai-oui-app | `lib.rs` — `run_with_otlp` / `run_demo` | event | `oui.app.lifecycle` | Spatial session starts (mock-data mode by default, so this is a demo-mode marker) | P2 | none |
| UI04 | spec-ai-tui-app | `backend.rs` — `run_backend_loop` startup (`initialize_cli_state`, `load_mcp`, `load_history`) | span + event | `tui.backend.init` | Time until `BackendEvent::Initialized`; startup failures otherwise surface only as a generic error context | P1 | none |
| UI05 | spec-ai-tui-app | `backend.rs` — `BackendRequest::Submit` dispatch in `run_backend_loop` | span | `tui.backend.request` | One request end to end; attributes: command kind, path, images count, outcome | P1 | none |
| UI06 | spec-ai-tui-app | `backend.rs` — streaming loop (`run_step_streaming*`, `stream.next()`) | histogram + counter | `tui.stream.ttft` / `tui.stream.chunks` / `tui.stream.duration` | Time to first token, chunk count, finish reason, mid-stream errors | P1 | none |
| UI07 | spec-ai-tui-app | `backend.rs` — `finalize_streaming_step` | span | `tui.stream.finalize` | History and persistence after streaming; a failure here arrives after deltas were already shown | P2 | none |
| UI08 | spec-ai-tui-app | `backend.rs` — `Command::RunSpec` / `AgentSpec::from_file` | event | `tui.spec.run` | Spec run outcome; a malformed spec file terminates the whole backend loop | P2 | none |
| UI09 | spec-ai-tui-app | `backend.rs` — `event_tx.send` call sites | counter | `tui.backend.event.dropped` | Every send discards its result, so a stalled UI is invisible | P2 | none |
| UI10 | spec-ai-tui-app | `handlers.rs` — `submit_text` | counter + event | `tui.submit` | Message vs slash vs copy submits; copy commands never reach the backend | P1 | none |
| UI11 | spec-ai-tui-app | `handlers.rs` — `handle_input_key` / `handle_chat_key` | counter | `tui.input.action` | App-level intent mix (submit, slash, menu next, escape, focus change, clear) | P2 | none |
| UI12 | spec-ai-tui-app | `handlers.rs` — `read_clipboard_image` / `write_clipboard_text` | histogram + counter | `tui.clipboard` | Synchronous PNG encode and clipboard work on the UI thread | P2 | none |
| UI13 | spec-ai-tui-app | `handlers.rs` — `slash_menu_commands` → `completion_commands_for_model` → `fetch_lmstudio_json` | histogram + counter | `tui.slash.model_completion` | Blocking DNS/TCP with 500 ms timeouts on the UI thread, several times per keystroke while typing `/model` | P1 | none |
| UI14 | spec-ai-tui-app | `state.rs` — `drain_backend_events` / `apply_backend_event` | counter + histogram | `tui.backend.event.applied` / `tui.backend.drain.batch` | Event mix and per-drain backlog on the tick path | P2 | none |
| UI15 | spec-ai-tui-app | `state.rs` — `apply_backend_event` transitions (`busy`, `streaming_message_idx`, `Error`) | event + histogram | `tui.state.transition` / `tui.busy.duration` | Busy duration from submit to clear; error context reduced to a label, never the raw input | P2 | none |
| UI16 | spec-ai-tui-app | `state.rs` — `append_messages`, `models.rs` — `ChatMessage::from_backend` | counter | `tui.messages.appended` | Message mix and skipped duplicate user echoes; `StreamEnd` discards `new_messages` | P2 | none |
| UI17 | spec-ai-oui-app | `receiver.rs` — `OtlpTraceReceiver::export` | span + counter | `oui.otel.export` | One span per OTLP RPC with batch size; channel sends are dropped silently | P1 | partial |
| UI18 | spec-ai-oui-app | `telemetry.rs` — `Trace::add_span` / `Trace::service_name` | counter | `oui.trace.assemble` | Trace map assembly; the service name comes from the root span only | P2 | none |
| UI19 | spec-ai-oui-app | `state.rs` — `AppState::process_telemetry` | histogram + counter | `oui.state.apply` | Per-event UI apply cost; service stats are rebuilt and spans cloned for every event | P1 | none |
| UI20 | spec-ai-oui-app | `lib.rs` — `run_app` render block (`begin_frame` → `render_app` → `end_frame`) | histogram | `oui.render.frame` | Frame time against the 100 ms tick budget | P1 | none |
| UI21 | spec-ai-oui-app | `state.rs` — `traces` / `services` maps | gauge | `oui.state.traces` / `oui.state.services` | Maps never evict although the feed is capped; growth visibility for operators | P2 | none |
| UI22 | spec-ai-oui | `renderer/terminal/backend.rs` — `TerminalBackend::begin_frame` / `end_frame` | histogram + counter | `oui.render.backend.frame` | Per-cell clear plus a full W×H diff scan on every frame | P2 | none |
| UI23 | spec-ai-oui | `renderer/terminal/backend.rs` — `TerminalBackend::refresh_size`, `renderer/terminal/projection.rs` — `Projection` | counter + histogram | `oui.render.resize` / `oui.render.project` | Resize storms and projection cost while the camera moves | P2 | none |
| UI24 | spec-ai-oui | `app/framework.rs` — `OpticalAppRunner::run` | histogram + counter | `oui.app.loop` | Shared optical loop: event poll, tick update, render, overrun against the tick rate | P1 | none |
| UI25 | spec-ai-oui | `input/simulator.rs` — `InputSimulator::process_key` | counter | `oui.input.event` | Unified optical event mix (key, tick, resize) | P2 | none |
| UI26 | spec-ai-oui | `input/gaze.rs` — `GazeState::update` | counter + histogram | `oui.input.gaze` | Gaze sampling assumes a fixed frame rate; dwell/enter/exit mix | P2 | none |
| UI27 | spec-ai-oui | `input/gesture.rs` — `GestureEvent::is_select` / `is_navigation` | counter | `oui.input.gesture` | Recognized gesture mix and selection rate | P2 | none |
| UI28 | spec-ai-oui | `input/head.rs` — `HeadPose::update` / `detect_gesture` | counter | `oui.input.head` | Head pose updates and head-gesture recognition mix | P2 | none |
| UI29 | spec-ai-oui | `input/voice.rs` — `parse_intent` | counter | `oui.input.voice` | Voice intent recognition rate and unrecognized commands | P2 | none |
| UI30 | spec-ai-oui | `context/mod.rs` — `DisplayContext::update`, `context/density.rs` — `DensityManager::update` | counter | `oui.context.update` | Frame context and density transitions driven by attention state | P2 | none |
| UI31 | spec-ai-oui | `spatial/anchor.rs` — `SpatialAnchor::world_position` / `calculate_visibility` | histogram | `oui.spatial.visibility` | Anchor resolution and fade cost per rendered element | P2 | none |
| UI32 | spec-ai-oui | `animation/tween.rs` — `Tween::update` / `value` | counter | `oui.animation.tween` | Tween advancement and completion rate | P2 | none |
| UI33 | spec-ai-oui | `widget/traits.rs` — `OpticalWidget::update` / `render` (`widget/hud/compass.rs`, `widget/hud/reticle.rs`) | counter (sampled) | `oui.widget.render` | Per-widget cost on the per-tick render path; counters only, never spans | P2 | none |
| TUI01 | spec-ai-tui | `event/event_loop.rs` — `EventLoop::next` / `run` | histogram + counter | `tui.event.loop` | Input-to-handler latency and tick overruns at the configured tick rate | P1 | none |
| TUI02 | spec-ai-tui | `event/input.rs` — key/char decoding, resize events | counter | `tui.input.event` | Input event mix (key, char, resize, paste); resize storms indicate slow redraw | P2 | none |
| TUI03 | spec-ai-tui | `terminal/backend.rs` — `Terminal` draw/clear/`move_cursor`, `refresh_size` | histogram + counter | `tui.render.frame` | Frame time; a slow terminal is the classic TUI complaint and invisible today | P1 | none |
| TUI04 | spec-ai-tui | `terminal/raw_mode.rs` — `RawModeGuard` enter/exit | event | `tui.raw_mode` | Terminal left in raw mode on panic/abort; guard lifecycle must be observable | P1 | none |
| TUI05 | spec-ai-tui | `buffer/buffer.rs` — `Buffer::set_string` / buffer diff apply | histogram | `tui.buffer.write` | Per-frame cell write cost; scales with response length | P2 | none |
| TUI06 | spec-ai-tui | `app/framework.rs` — `AppRunner::run` / tick handler | span + histogram | `tui.app.tick` | Tick duration and handler overrun against the tick budget | P2 | none |
| TUI07 | spec-ai-tui | `widget/builtin/editor.rs` — `EditorState` insert / paste / history | counter + histogram | `tui.editor` | Large-paste and history-navigation cost in the composer | P2 | none |
| TUI08 | spec-ai-tui | `widget/builtin/slash_menu.rs` — command filter / selection | counter | `tui.slash_menu` | Command discovery usage (which slash commands are actually reachable) | P2 | none |
| TUI09 | spec-ai-tui | `widget/focus.rs` — `FocusManager` register / cycle | counter | `tui.focus` | Focus traps in modal widgets and unfocusable panels | P2 | none |
| TUI10 | spec-ai-tui | `style/markdown.rs` — `parse_markdown` | span + histogram | `tui.markdown.parse` | Markdown rendering of model output; grows with response size | P2 | none |
| TUI11 | spec-ai-tui | `widget/builtin/{input,status,overlay,paragraph,block}.rs` — widget render | histogram (shared attrs) | `tui.widget.render` | Per-widget render cost behind the frame time | P2 | none |
| TUI12 | spec-ai-tui | `layout/flex.rs` / `layout/constraint.rs` — layout resolve | histogram | `tui.layout.resolve` | Layout recomputation cost on resize and content change | P2 | none |
| OTEL01 | spec-ai-otel | `lib.rs` — `ToolkitBuilder::build` (provider + exporter construction) | span + event | `otel.sdk.build` | Toolkit bootstrap: the SDK is implemented but no crate depends on it yet, so nothing installs a provider | P0 | partial |
| OTEL02 | workspace | Process resource attrs at init | resource | `service.name`, `service.version`, `service.instance.id` | Correlate all signals across mesh instances | P0 | none |
| OTEL03 | spec-ai-otel | `lib.rs` — `ToolkitConfig::validate` / `SamplingConfig::validate` | event + counter | `otel.config.validation_failed` | Blank service name, out-of-range ratio, zero timeout/interval and non-HTTP(S) endpoint are rejected before providers exist | P1 | partial |
| OTEL04 | spec-ai-otel | `lib.rs` — `build_tracer_provider` / `build_logger_provider` / `build_meter_provider`, `build_otlp_*_exporter` | event + counter | `otel.exporter.build_failed` | Exporter and provider construction errors abort toolkit startup; endpoint credentials must never be recorded | P1 | partial |
| OTEL05 | spec-ai-otel | `lib.rs` — `ConfigSampler::should_sample` | counter | `otel.sampling.decisions` | Ratio and parent-based sampling drive export volume; label the strategy and decision only, never the trace id | P2 | partial |
| OTEL06 | spec-ai-otel | `lib.rs` — `TraceExporter` / `LogExporter` / `MetricExporter` traits, `Dyn*Exporter::export` | counter + histogram | `otel.export.errors` / `otel.export.duration` | Per-signal export failures are the first thing operators need; diagnostics must not recurse through the same log bridge | P0 | partial |
| OTEL07 | spec-ai-otel | `lib.rs` — `BatchSpanProcessor::new`, `SimpleLogProcessor::new`, `PeriodicReader::builder` | counter | `otel.export.dropped_items` | Queue loss inside the SDK processors is invisible to the toolkit and is distinct from sampler drops | P1 | partial |
| OTEL08 | spec-ai-otel | `lib.rs` — `Toolkit::force_flush` / `force_flush_failures` | counter + histogram | `otel.lifecycle.errors` / `otel.lifecycle.duration` | Flush failures at exit silently discard buffered spans; operation=`force_flush` | P0 | partial |
| OTEL09 | spec-ai-otel | `lib.rs` — `Toolkit::shutdown` / `shutdown_with_timeout` / `shutdown_failures_with_timeout` | counter + histogram | `otel.lifecycle.errors` / `otel.lifecycle.duration` | Shutdown failures and timeouts lose the tail of a trace; operation=`shutdown`, the timeout is applied per provider | P0 | partial |
| OTEL10 | spec-ai-otel | `lib.rs` — `Toolkit::tracing_layer` / `log_bridge_layer` | event | `otel.subscriber.install` | Both layers exist but no binary installs them; they replace the existing `.init()` paths rather than adding a second subscriber | P0 | partial |
| OTEL11 | spec-ai-otel | `lib.rs` — `Toolkit::inject_context` / `inject_current_context` / `extract_context` | counter | `otel.propagation.inject` / `otel.propagation.extract` | W3C tracecontext is implemented but unused; inject and extract counts show where propagation is missing | P1 | partial |


---

## Recommended instrumentation order

1. **SDK bootstrap** (`spec-ai-otel`): tracer/meter/logger providers, OTLP HTTP export, `tracing` bridge, resource attrs (`service.*`, instance id); install the layers in the binary entry points before the existing `tracing_subscriber` calls (OTEL01, OTEL10).
2. **SDK self-observability**: config validation, exporter build/export errors, flush and shutdown failures (OTEL03–OTEL09). Install these alongside the toolkit so a broken export pipeline is visible instead of silent.
3. **Agent spine**: `agent.run` → `llm.request` → `agent.tool.execute` → safety limit events; promote `agent_timing` logs to histograms; bridge `RunEvent` → OTel events.
4. **HTTP API**: bridge tower `TraceLayer` to OTel; enrich `/query` and `/stream` with agent/session attrs; auth counters.
5. **Cross-process propagation**: inject/extract W3C `traceparent` on the sync peer hop, the router middleware, and mesh client/server calls (API23–API25, OTEL11). Without this, peer-side sync work is orphaned from the originating trace.
6. **Sync + mesh**: coordinator cycles, per-peer sync, conflict counters, mesh register/leader/heartbeat/message persist.
7. **Persistence**: DB open/migrate/checkpoint + `QueryExecutor` latency (messages, memory, tool_log, changelog), plus the core sync adapter (GS10).
8. **Collective**: delegation lifecycle, consensus resolve, workflow stages.
9. **Secondary**: embeddings, OCR, transcription, plugins/MCP, neocortex bridge, neocortex internals (sampled, step-level only), CLI.
10. **Interactive surfaces**: core REPL (CORECLI01–CORECLI06), TUI app backend/stream path (UI04–UI16), the TUI framework frame/input path (TUI01, TUI03, TUI04), and the OUI producer/consumer sides (UI17–UI33); widget- and input-level rows are diagnostic only.

## Suggested shared attributes

| Attribute | Where |
|-----------|--------|
| `session.id` | Agent runs, API queries, persistence |
| `agent.name` | Agent/tool/policy |
| `run.id` | Already created in `run_step_internal` |
| `gen_ai.system` / `gen_ai.request.model` | Providers |
| `gen_ai.usage.input_tokens` / `output_tokens` | From `TokenUsage` |
| `tool.name` / `tool.success` | Tool execution |
| `policy.decision` | Allow/deny |
| `safety.limit` | Limit hit name |
| `mesh.instance.id` | Mesh/sync |
| `db.system` = `duckdb` | Persistence |
| `http.route` / `http.status_code` | API |

## Out of scope / caution

- Do **not** put prompts, tool args with secrets, passwords, or raw tokens in span attributes.
- Neocortex per-step sampling at full rate can overwhelm exporters; sample or aggregate. The internals rows (N08 neuron step, N09 kernel step) sit inside per-neuron, per-tick loops: emit counters/gauges at the *step* level and only sample a small fraction of individual neuron calls as spans.
- Builtin calculator/echo tools are low value unless covered by the shared `tool.execute` span.
- Graph size gauges (`graph.nodes`, `graph.edges`, KG09) and backlog gauges (`graph.conflicts.open`, `sync.conflict.backlog`, KG06/GS09) grow monotonically per session. Do not publish them per `session.id` without a bounded dimension: use an aggregate label (graph name only) or reset on session end, otherwise metric cardinality and exporter memory grow without bound.
- `graph_changelog_prune` (KG13) is a long-running delete write against the same tables the sync engine reads; a prune that silently fails leaves the changelog growing and will eventually dominate sync transfer size. It needs its own error counter, not just a duration.
- Sampling decisions (OTEL05) are made on every span creation, inside the hot path. Count them with bounded labels (strategy, decision) and never emit a diagnostic span from the sampler; a sampler drop is not an exporter drop, so keep OTEL05 separate from OTEL06/OTEL07.
- Exporter diagnostics must not recurse: reporting an OTLP export failure through the same log bridge that the exporter feeds will amplify one failure into a loop. Emit export failures to an independent sink or counter.
- Toolkit shutdown uses a per-provider timeout, not a total deadline, and the exporter adapters ignore the timeout argument. Report it as `shutdown` with a timeout attribute rather than claiming a hard cutoff (OTEL09).
- Every binary that exits through `std::process::exit` skips destructors, so spans and metrics buffered in the provider are lost. The CLI exit path (CLI28) needs an explicit `force_flush` + `shutdown`; the same applies to any future path that calls `process::exit` before the toolkit is dropped.
- Unbounded labels are the fastest way to break a metrics backend. Keep metric attributes to bounded enums (command variant, event kind, provider, priority, finish reason) and never attach raw user input, prompts, message content, error context strings, model names from local runtimes, or span/trace ids to metrics.
- The OUI consumer keeps per-process maps of traces and services that never evict, and the TUI/OUI render paths run on a fixed tick. Publish counts and histograms only: no per-frame spans, no per-chunk spans, and no gauges keyed by `session.id` or `trace_id`.
- The TUI app backend hands work to the UI thread over an mpsc channel (UI01 → UI05). The span context has to travel with the request, otherwise the request span will not nest under the turn span and the two rows will disagree.
- Propagating `traceparent` across processes puts a trace identifier in an HTTP header. Send it as a header only, never inside a JSON payload that may also carry user content, and never log the raw carrier.

## Related docs

- `docs/telemetry-schema.md` — neocortex simulation sample schema (not OTel)
- `crates/spec-ai-otel/` — implemented SDK crate (toolkit, samplers, OTLP exporters, `tracing` bridge); not yet wired into any binary
- `crates/spec-ai-oui-app/src/telemetry.rs` — UI trace model expecting producer spans
