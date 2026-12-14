use super::*;
use crate::agent::model::ToolCall;
use std::collections::HashMap;
use tracing::Instrument;

/// Number of identical failed `rg` or `file_edit` calls allowed before the
/// retry-loop guard stops further identical retries and forces a change of approach.
const MAX_IDENTICAL_FAILED_RETRIES: usize = 2;

/// Tracks identical failed `rg` and `file_edit` calls within a single turn to
/// stop runaway retry loops before they waste tokens.
#[derive(Default)]
struct RetryLoopGuard {
    failed_counts: HashMap<String, usize>,
}

impl RetryLoopGuard {
    fn is_guarded_tool(tool_name: &str) -> bool {
        matches!(tool_name, "rg" | "file_edit")
    }

    fn canonical_key(tool_name: &str, args: &Value) -> String {
        let canonical = canonicalize_json(args);
        let serialized = serde_json::to_string(&canonical).unwrap_or_else(|_| args.to_string());
        let hash = blake3::hash(serialized.as_bytes()).to_hex().to_string();
        format!("{tool_name}:{hash}")
    }

    fn change_approach_hint(tool_name: &str) -> &'static str {
        match tool_name {
            "rg" => {
                "Change approach: escape regex metacharacters, pass fixed_strings=true for literal text, simplify the pattern, or read the file directly with file_read."
            },
            "file_edit" => {
                "Change approach: re-read the file with file_read to verify exact lines, include more unique surrounding context, or rewrite the file with file_write."
            },
            _ => "Change approach instead of retrying the same arguments.",
        }
    }

    /// Rejects empty or missing `rg` patterns before invoking the tool.
    fn validate_before_call(tool_name: &str, args: &Value) -> Option<String> {
        if tool_name != "rg" {
            return None;
        }
        let pattern = args.get("pattern").and_then(Value::as_str);
        match pattern {
            Some(pat) if !pat.trim().is_empty() => None,
            _ => Some(
                "rg rejected before execution: 'pattern' must be a non-empty string. Provide a concrete search pattern (or fixed_strings=true for literal text), or use file_read / glob instead."
                    .to_string(),
            ),
        }
    }

    /// Returns a stop-and-change-approach error if an identical `rg` or `file_edit`
    /// call has already failed `MAX_IDENTICAL_FAILED_RETRIES` times in this turn.
    fn check_blocked(&self, tool_name: &str, args: &Value) -> Option<String> {
        if !Self::is_guarded_tool(tool_name) {
            return None;
        }
        let key = Self::canonical_key(tool_name, args);
        let count = self.failed_counts.get(&key).copied().unwrap_or(0);
        if count >= MAX_IDENTICAL_FAILED_RETRIES {
            Some(format!(
                "RETRY_LOOP_STOPPED: Identical '{tool_name}' call already failed {count} times with the same arguments. Do NOT retry it unchanged. {}",
                Self::change_approach_hint(tool_name)
            ))
        } else {
            None
        }
    }

    /// Records a failed `rg` or `file_edit` call. When the failure count reaches
    /// `MAX_IDENTICAL_FAILED_RETRIES`, returns an explicit warning instructing the
    /// model to stop and change approach.
    fn record_failure(&mut self, tool_name: &str, args: &Value) -> Option<String> {
        if !Self::is_guarded_tool(tool_name) {
            return None;
        }
        let key = Self::canonical_key(tool_name, args);
        let entry = self.failed_counts.entry(key).or_insert(0);
        *entry += 1;
        if *entry >= MAX_IDENTICAL_FAILED_RETRIES {
            Some(format!(
                "RETRY_LOOP_WARNING: This exact '{tool_name}' call has now failed {} times. Stop retrying identical arguments. {}",
                *entry,
                Self::change_approach_hint(tool_name)
            ))
        } else {
            None
        }
    }

    /// Clears tracked failures when a file mutation succeeds so subsequent calls
    /// against updated file contents are evaluated fresh.
    fn record_success(&mut self, tool_name: &str) {
        if matches!(tool_name, "file_edit" | "file_write") {
            self.failed_counts.clear();
        }
    }
}

fn canonicalize_json(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut sorted = serde_json::Map::with_capacity(map.len());
            for k in keys {
                sorted.insert(k.clone(), canonicalize_json(&map[k]));
            }
            Value::Object(sorted)
        },
        Value::Array(items) => Value::Array(items.iter().map(canonicalize_json).collect()),
        other => other.clone(),
    }
}

struct ModelLoopState {
    goal_context: Option<GoalContext>,
    tool_invocations: Vec<ToolInvocation>,
    cortex_outcome: cortex::TurnOutcome,
    accumulated_usage: Option<TokenUsage>,
    approval_denied: bool,
    tool_images: Vec<ImageAttachment>,
    retry_guard: RetryLoopGuard,
}

struct ModelLoopOutcome {
    state: ModelLoopState,
    final_response: String,
    finish_reason: Option<String>,
    reasoning: Option<String>,
    reasoning_summary: Option<String>,
    safety_stop: Option<SafetyLimitHit>,
}

fn accumulate_usage(accumulated: &mut Option<TokenUsage>, usage: TokenUsage) {
    match accumulated {
        Some(acc) => acc.add(&usage),
        None => *accumulated = Some(usage),
    }
}

/// Usage is accumulated only when the safety budget accepts it.
fn record_usage(
    safety: &RunSafetyBudget,
    accumulated: &mut Option<TokenUsage>,
    usage: TokenUsage,
) -> std::result::Result<(), SafetyLimitHit> {
    safety.record_token_usage(&usage)?;
    accumulate_usage(accumulated, usage);
    Ok(())
}

fn tool_succeeded(invocations: &[ToolInvocation], tool_name: &str) -> bool {
    invocations
        .iter()
        .any(|invocation| invocation.name == tool_name && invocation.success)
}

fn last_successful_output(invocations: &[ToolInvocation]) -> Option<&ToolInvocation> {
    invocations
        .iter()
        .rev()
        .find(|invocation| invocation.success && invocation.output.is_some())
}

impl AgentCore {
    fn record_turn_usage(
        &mut self,
        safety: &RunSafetyBudget,
        accumulated: &mut Option<TokenUsage>,
        usage: Option<TokenUsage>,
    ) -> std::result::Result<(), SafetyLimitHit> {
        let Some(u) = usage else {
            return Ok(());
        };
        let result = record_usage(safety, accumulated, u);
        self.last_turn_usage = accumulated.clone();
        result
    }

    /// Execute a single interaction step
    pub async fn run_step(&mut self, input: &str) -> Result<AgentOutput> {
        self.run_step_internal(input, &[]).await
    }

    /// Execute a single interaction step with image attachments.
    pub async fn run_step_with_attachments(
        &mut self,
        input: &str,
        attachments: &[ImageAttachment],
    ) -> Result<AgentOutput> {
        self.run_step_internal(input, attachments).await
    }

    async fn run_step_internal(
        &mut self,
        input: &str,
        attachments: &[ImageAttachment],
    ) -> Result<AgentOutput> {
        let run_id = format!("run-{}", Utc::now().timestamp_micros());
        let agent_name = self.agent_name.as_deref().unwrap_or("unnamed");
        let session_id = self.session_id.clone();
        let span = tracing::info_span!(
            "agent.run",
            run_id = %run_id,
            session_id = %session_id,
            agent_name = %agent_name,
            "cortex.mode" = tracing::field::Empty,
            "cortex.healthy" = tracing::field::Empty,
            "cortex.reward" = tracing::field::Empty,
            "cortex.chosen_route" = tracing::field::Empty,
            "cortex.novelty" = tracing::field::Empty,
            "cortex.population_rate_hz" = tracing::field::Empty,
            "cortex.active_fraction" = tracing::field::Empty,
            "cortex.latency_ms" = tracing::field::Empty,
        );

        let result = self
            .run_step_internal_instrumented(&run_id, input, attachments)
            .instrument(span)
            .await;
        if result.is_err() && self.cortex.as_ref().is_some_and(|c| c.is_active()) {
            self.finish_cortex_turn(cortex::TurnOutcome::default(), "main")
                .await;
        }
        result
    }

    async fn run_step_internal_instrumented(
        &mut self,
        run_id: &str,
        input: &str,
        attachments: &[ImageAttachment],
    ) -> Result<AgentOutput> {
        self.current_run_id = Some(run_id.to_string());
        self.last_turn_usage = None;
        self.emit_event(RunEvent::RunStarted {
            run_id: run_id.to_string(),
            instruction: input.to_string(),
        });
        let total_timer = Instant::now();
        let safety = self.start_safety_budget();
        self.begin_instruction_run();
        let mut safety_stop: Option<SafetyLimitHit> = None;
        let mut cortex_outcome = cortex::TurnOutcome::default();

        let embedding = self.begin_cortex_turn(input).await;
        let (memory_k, graph_depth) = self.cortex_recall_limits();

        // Step 1: Recall relevant memories
        let recall_timer = Instant::now();
        let recall_result = self
            .recall_memories_with_embedding(
                input,
                embedding.as_deref(),
                memory_k,
                graph_depth,
                self.cortex.is_some(),
            )
            .await?;
        self.log_timing("run_step.recall_memories", recall_timer);
        let recalled_messages = recall_result.messages;
        let recall_stats = recall_result.stats;

        // Step 2: Build prompt with context
        let prompt_timer = Instant::now();
        let mut prompt = self.build_prompt(input, &recalled_messages).await?;
        self.log_timing("run_step.build_prompt", prompt_timer);

        // Step 3: Store user message
        let store_user_timer = Instant::now();
        let user_message_id = self
            .store_message_with_embedding(MessageRole::User, input, None, embedding.as_deref())
            .await?;
        self.log_timing("run_step.store_user_message", store_user_timer);

        // Track user goal context (graph-driven planning)
        let mut goal_context =
            Some(self.create_goal_context(user_message_id, input, self.profile.enable_graph)?);

        // Step 4: Agent loop with tool execution
        let mut tool_invocations = Vec::new();
        let final_response: String;
        let finish_reason: Option<String>;
        let mut auto_response: Option<String> = None;
        let mut reasoning: Option<String> = None;
        let mut reasoning_summary: Option<String> = None;

        // Heuristic auto-tools (e.g. `ls -a` for "list"+"directory") only belong
        // with graph-driven short-circuits. Coding agents with enable_graph=false
        // must reach the normal model/tool loop.
        if self.profile.enable_graph {
            if let Some(goal) = goal_context.as_mut().filter(|goal| goal.requires_tool) {
                let (response, invocation, stop, errors) =
                    self.try_auto_goal_tool(run_id, goal, &safety).await;
                auto_response = response;
                if let Some(invocation) = invocation {
                    tool_invocations.push(invocation);
                }
                safety_stop = stop;
                cortex_outcome.tool_errors += errors;
            }
        }

        let skip_model = self.profile.enable_graph
            && goal_context
                .as_ref()
                .map(|goal| goal.requires_tool && goal.satisfied && auto_response.is_some())
                .unwrap_or(false);

        // Fast-model routing (when enabled) happens only if we still need a model response
        let mut fast_model_final: Option<(String, f32)> = None;
        let mut accumulated_usage: Option<TokenUsage> = None;

        if safety_stop.is_none() && !skip_model {
            let (result, usage, stop) = self
                .try_fast_model(input, &safety, &mut prompt, &mut cortex_outcome)
                .await;
            fast_model_final = result;
            accumulated_usage = usage;
            self.last_turn_usage = accumulated_usage.clone();
            safety_stop = stop;
        }

        if let Some(hit) = safety_stop.clone() {
            final_response = RunSafetyBudget::safety_response(&hit);
            finish_reason = Some(hit.finish_reason());
        } else if skip_model {
            // A05: goal short-circuit (no LLM cost).
            spec_ai_otel::instrument::record_counter(
                "agent.auto_tool.completions",
                1,
                &[spec_ai_otel::KeyValue::new("outcome", "success")],
            );
            final_response = auto_response.unwrap_or_else(|| "Task completed.".to_string());
            finish_reason = Some("auto_tool".to_string());
        } else if let Some((fast_text, confidence)) = fast_model_final {
            final_response = fast_text;
            finish_reason = Some(format!("fast_model ({:.0}%)", (confidence * 100.0).round()));
        } else {
            let outcome = self
                .run_model_loop(
                    run_id,
                    prompt,
                    attachments,
                    &safety,
                    ModelLoopState {
                        goal_context,
                        tool_invocations,
                        cortex_outcome,
                        accumulated_usage,
                        approval_denied: false,
                        tool_images: Vec::new(),
                        retry_guard: RetryLoopGuard::default(),
                    },
                )
                .await?;
            ModelLoopOutcome {
                state: ModelLoopState {
                    goal_context,
                    tool_invocations,
                    cortex_outcome,
                    accumulated_usage,
                    ..
                },
                final_response,
                finish_reason,
                reasoning,
                reasoning_summary,
                safety_stop,
            } = outcome;
        }
        // Step 5: Store assistant response with reasoning if available
        let store_assistant_timer = Instant::now();
        let response_message_id = self
            .store_message_with_reasoning(
                MessageRole::Assistant,
                &final_response,
                reasoning.as_deref(),
            )
            .await?;
        self.log_timing("run_step.store_assistant_message", store_assistant_timer);

        self.finalize_goal(goal_context.as_mut(), response_message_id);

        // Step 6: Update conversation history
        self.conversation_history.push(Message {
            id: user_message_id,
            session_id: self.session_id.clone(),
            role: MessageRole::User,
            content: input.to_string(),
            created_at: Utc::now(),
        });

        self.conversation_history.push(Message {
            id: response_message_id,
            session_id: self.session_id.clone(),
            role: MessageRole::Assistant,
            content: final_response.clone(),
            created_at: Utc::now(),
        });

        // Step 7: Re-evaluate knowledge graph to recommend next action
        // Skip graph evaluation for very short conversations (< 3 messages) as there's insufficient context
        let next_action_recommendation =
            if self.profile.enable_graph && self.conversation_history.len() >= 3 {
                let graph_timer = Instant::now();
                let recommendation = self.evaluate_graph_for_next_action(
                    user_message_id,
                    response_message_id,
                    &final_response,
                    &tool_invocations,
                )?;
                self.log_timing("run_step.evaluate_graph_for_next_action", graph_timer);
                recommendation
            } else {
                None
            };

        tracing::info_span!("agent.turn.outcome", %run_id, finish_reason = finish_reason.as_deref().unwrap_or("unset"), next_action_recommended = next_action_recommendation.is_some()).in_scope(|| {});

        // Persist steering insight as a synthetic system message for future turns
        if let Some(ref recommendation) = next_action_recommendation {
            tracing::debug!("Knowledge graph recommends next action: {}", recommendation);
            let system_content = format!("Graph recommendation: {}", recommendation);
            let system_store_timer = Instant::now();
            let system_message_id = self
                .store_message(MessageRole::System, &system_content)
                .await?;
            self.log_timing("run_step.store_system_message", system_store_timer);

            self.conversation_history.push(Message {
                id: system_message_id,
                session_id: self.session_id.clone(),
                role: MessageRole::System,
                content: system_content,
                created_at: Utc::now(),
            });
        }

        let graph_debug = match self.snapshot_graph_debug_info() {
            Ok(info) => Some(info),
            Err(err) => {
                warn!("Failed to capture graph debug info: {}", err);
                None
            },
        };

        self.log_timing("run_step.total", total_timer);
        let run_outcome = if safety_stop.is_none() {
            spec_ai_otel::Outcome::Success
        } else {
            spec_ai_otel::Outcome::Error
        };
        spec_ai_otel::instrument::record_agent_run(
            total_timer.elapsed().as_secs_f64() * 1000.0,
            run_outcome,
        );

        cortex_outcome.tool_successes += tool_invocations.iter().filter(|t| t.success).count();
        cortex_outcome.tool_errors += tool_invocations.iter().filter(|t| !t.success).count();
        cortex_outcome.safety_stop = safety.limit_hit().is_some();
        let chosen_route = if skip_model {
            "auto_tool"
        } else if cortex_outcome.fast_accepted {
            "fast"
        } else {
            "main"
        };
        self.finish_cortex_turn(cortex_outcome, chosen_route).await;

        self.emit_event(RunEvent::MessageFinal {
            run_id: run_id.to_string(),
            content: final_response.clone(),
            finish_reason: finish_reason.clone(),
        });
        self.emit_event(RunEvent::RunCompleted {
            run_id: run_id.to_string(),
            success: safety_stop.is_none(),
            finish_reason: finish_reason.clone(),
        });

        Ok(AgentOutput {
            response: final_response,
            response_message_id: Some(response_message_id),
            token_usage: accumulated_usage,
            tool_invocations,
            finish_reason,
            recall_stats,
            run_id: run_id.to_string(),
            next_action: next_action_recommendation,
            reasoning,
            reasoning_summary,
            graph_debug,
            safety: safety.stats(),
            cortex: self.cortex_record().cloned(),
        })
    }

    fn finalize_goal(&self, goal_context: Option<&mut GoalContext>, response_message_id: i64) {
        let Some(goal) = goal_context else {
            return;
        };
        if goal.requires_tool {
            if goal.satisfied {
                if let Err(err) =
                    self.update_goal_status(goal, "completed", true, Some(response_message_id))
                {
                    warn!("Failed to finalize goal status: {}", err);
                }
            } else if let Err(err) =
                self.update_goal_status(goal, "blocked", false, Some(response_message_id))
            {
                warn!("Failed to record blocked goal status: {}", err);
            }
        } else if let Err(err) =
            self.update_goal_status(goal, "completed", true, Some(response_message_id))
        {
            warn!("Failed to finalize goal status: {}", err);
        }
    }

    async fn run_model_loop(
        &mut self,
        run_id: &str,
        base_prompt: String,
        attachments: &[ImageAttachment],
        safety: &RunSafetyBudget,
        mut state: ModelLoopState,
    ) -> Result<ModelLoopOutcome> {
        let mut transcript = pruning::ToolLoopTranscript::new(base_prompt);
        let mut file_read_ledger = pruning::FileReadLedger::default();
        let mut final_response;
        let mut finish_reason;
        let mut reasoning = None;
        let mut reasoning_summary = None;
        let mut safety_stop = None;
        #[cfg(feature = "openai")]
        let mut tool_validation_retries = 0;
        let mut step_idx: usize = 0;
        let mut pending_check_failure = false;
        let mut readonly_calls_since_check_fail: usize = 0;
        loop {
            if let Err(hit) = safety.record_loop_iteration() {
                final_response = RunSafetyBudget::safety_response(&hit);
                finish_reason = Some(hit.finish_reason());
                break;
            }
            step_idx = step_idx.saturating_add(1);

            if let Some(instructions) = self.take_pending_instructions() {
                transcript.push_notice(format!(
                    "\n\nPROJECT_INSTRUCTIONS for the directories you just worked in:\n{}",
                    instructions
                ));
            }

            if let Some(runtime) = &self.job_runtime {
                let failures = runtime.take_unreported_failures(&self.session_id);
                if !failures.is_empty() {
                    transcript.push_notice(format!(
                        "\n\nJOB_FAILURE: Background jobs you started have failed. Diagnose and fix the cause, then continue the user's task.\n{}",
                        runtime.describe_failures(&self.session_id, &failures)
                    ));
                }
            }

            let rendered = transcript.render(pruning::PruneConfig::from(&self.safety_config));
            if rendered.pruned_count > 0 {
                debug!(
                    run_id = %run_id,
                    pruned_tool_results = rendered.pruned_count,
                    superseded_file_reads = rendered.superseded_count,
                    chars_saved = rendered.chars_saved,
                    prune_watermark = rendered.prune_watermark,
                    checkpoint_epoch = rendered.checkpoint_epoch,
                    checkpoint_advanced = rendered.checkpoint_advanced,
                    "Pruned stale tool outputs before model call"
                );
            }
            let current_prompt = rendered.prompt.as_str();

            // Per-step cortex routing: if fast_reasoning + fast_provider + cortex advise
            // routing are enabled, ask the tinymind router whether this step can run on fast.
            let step_route_ctx: Option<(Vec<f32>, cortex::ToolLoopRouteDecision)> = if self
                .profile
                .fast_reasoning
                && self.fast_provider.is_some()
                && self.cortex.as_ref().is_some_and(|c| {
                    c.mode == crate::config::agent::CortexMode::Advise && c.config.route_with_cortex
                }) {
                let step_emb = self
                    .embed_tool_loop_step(step_idx, state.tool_invocations.last(), current_prompt)
                    .await;
                self.cortex
                    .as_mut()
                    .and_then(|c| c.decide_tool_loop_route(&step_emb))
                    .map(|decision| (step_emb, decision))
            } else {
                None
            };

            let use_fast = step_route_ctx.as_ref().is_some_and(|(_, d)| d.use_fast);
            if let Some((_, decision)) = &step_route_ctx {
                let route_name = if decision.use_fast { "fast" } else { "main" };
                spec_ai_otel::instrument::record_counter(
                    "cortex.tool_loop_route.decision",
                    1,
                    &[
                        spec_ai_otel::KeyValue::new("route", route_name),
                        spec_ai_otel::KeyValue::new("cold_start_probe", decision.cold_start_probe),
                    ],
                );
                info!(
                    target: "agent_cortex",
                    run_id = %run_id,
                    step = step_idx,
                    route = route_name,
                    p_fast = decision.probs[0],
                    p_main = decision.probs[1],
                    cold_start_probe = decision.cold_start_probe,
                    "Tool-loop router decision"
                );
            }

            // Generate response using chosen model (with automatic redo on main if fast
            // fails with a provider error or invalid/empty tool call).
            let generation_config = safety.clamp_generation_config(&self.build_generation_config());
            let mut all_images = attachments.to_vec();
            all_images.extend(state.tool_images.iter().cloned());

            let (response_result, served_by_fast, call_safety_stop) = self
                .call_model_with_fast_fallback(
                    run_id,
                    step_idx,
                    current_prompt,
                    &all_images,
                    &generation_config,
                    safety,
                    &mut state,
                    use_fast,
                    step_route_ctx.as_ref().map(|(e, _)| e.as_slice()),
                )
                .await;
            if let Some(hit) = call_safety_stop {
                final_response = RunSafetyBudget::safety_response(&hit);
                finish_reason = Some(hit.finish_reason());
                safety_stop = Some(hit);
                break;
            }
            let response = match response_result {
                Ok(response) => response,
                Err(error) => {
                    #[cfg(feature = "openai")]
                    if tool_validation_retries < Self::MAX_TOOL_USE_RETRIES
                        && Self::is_tool_validation_error(&error)
                    {
                        tool_validation_retries += 1;
                        warn!(
                            retry = tool_validation_retries,
                            max_retries = Self::MAX_TOOL_USE_RETRIES,
                            error = %error,
                            "Provider returned tool_use_failed; retrying with format-repair nudge"
                        );
                        // Never parse or execute the provider's failed_generation.
                        // A fresh call uses the same approval and safety checks.
                        transcript.push_notice(self.format_tool_use_failed_nudge());
                        continue;
                    }
                    let mut cortex_outcome = state.cortex_outcome;
                    cortex_outcome.provider_error = true;
                    cortex_outcome.tool_successes +=
                        state.tool_invocations.iter().filter(|t| t.success).count();
                    cortex_outcome.tool_errors +=
                        state.tool_invocations.iter().filter(|t| !t.success).count();
                    cortex_outcome.safety_stop = safety.limit_hit().is_some();
                    self.finish_cortex_turn(cortex_outcome, "main").await;
                    return Err(error).context("Failed to generate response from model");
                },
            };

            // Accumulate usage (already accumulated for accepted fast calls above).
            if !served_by_fast
                && let Err(hit) =
                    self.record_turn_usage(safety, &mut state.accumulated_usage, response.usage)
            {
                final_response = RunSafetyBudget::safety_response(&hit);
                finish_reason = Some(hit.finish_reason());
                break;
            }

            finish_reason = response.finish_reason.clone();
            final_response = response.content.clone();
            reasoning = response.reasoning.clone();

            // Summarize reasoning if present
            if let Some(ref reasoning_text) = reasoning {
                let (summary, summary_usage) =
                    self.summarize_reasoning(safety, reasoning_text).await;
                reasoning_summary = summary;
                if let Some(hit) = safety.limit_hit() {
                    final_response = RunSafetyBudget::safety_response(&hit);
                    finish_reason = Some(hit.finish_reason());
                    break;
                }
                // Accumulate summary usage
                if let Err(hit) =
                    self.record_turn_usage(safety, &mut state.accumulated_usage, summary_usage)
                {
                    final_response = RunSafetyBudget::safety_response(&hit);
                    finish_reason = Some(hit.finish_reason());
                    break;
                }
            }

            // Check for SDK-native tool calls (function calling)
            let sdk_tool_calls = response.tool_calls.clone().unwrap_or_default();

            // Early termination: if no tool calls and response is complete, break immediately
            if sdk_tool_calls.is_empty() {
                // Check if finish_reason indicates completion
                let is_complete = finish_reason.as_ref().is_some_and(|reason| {
                    let reason_lower = reason.to_lowercase();
                    reason_lower.contains("stop")
                        || reason_lower.contains("end_turn")
                        || reason_lower.contains("complete")
                        || reason_lower == "length"
                });

                // If no goal constraint requires tools, terminate early
                let goal_needs_tool = state
                    .goal_context
                    .as_ref()
                    .is_some_and(|g| g.requires_tool && !g.satisfied && !state.approval_denied);

                if is_complete && !goal_needs_tool {
                    self.train_fast_step_if_active(
                        served_by_fast,
                        step_route_ctx.as_ref().map(|(e, _)| e.as_slice()),
                        0,
                    );
                    // A37: completion without tools.
                    spec_ai_otel::instrument::record_counter(
                        "agent.loop.early_terminate",
                        1,
                        &[spec_ai_otel::KeyValue::new("outcome", "complete")],
                    );
                    debug!("Early termination: response complete with no tool calls needed");
                    break;
                }
            }

            if !sdk_tool_calls.is_empty() {
                // A37: SDK-native tool-call volume.
                spec_ai_otel::instrument::record_counter(
                    "agent.tool_calls.requested",
                    sdk_tool_calls.len() as u64,
                    &[spec_ai_otel::KeyValue::new("outcome", "requested")],
                );
                let invocations_before = state.tool_invocations.len();
                let tool_hit = self
                    .process_sdk_tool_calls(
                        run_id,
                        sdk_tool_calls,
                        &mut transcript,
                        &mut file_read_ledger,
                        safety,
                        &mut state,
                    )
                    .await;
                if served_by_fast
                    && let Some((ref step_emb, _)) = step_route_ctx
                    && let Some(cortex) = self.cortex.as_mut()
                {
                    // Treat non-shell tool errors (e.g. file_edit mismatch, bad rg regex,
                    // missing path) as a fast-model failure -> label main (1). Legitimate
                    // non-zero shell exits (cargo test / clippy failures) are valid calls.
                    let had_model_tool_error = state.tool_invocations[invocations_before..]
                        .iter()
                        .any(|inv| !inv.success && inv.name != "shell");
                    let label = usize::from(had_model_tool_error);
                    info!(
                        target: "agent_cortex",
                        run_id = %run_id,
                        step = step_idx,
                        route_label = label,
                        had_model_tool_error,
                        "Trained tool-loop router from fast-model tool execution"
                    );
                    cortex.train_tool_loop_route(step_emb, label);
                    let route_label = ["fast", "main"][label.min(1)];
                    spec_ai_otel::instrument::record_counter(
                        "cortex.tool_loop_route.train",
                        1,
                        &[spec_ai_otel::KeyValue::new("label", route_label)],
                    );
                }
                if let Some(hit) = tool_hit {
                    final_response = RunSafetyBudget::safety_response(&hit);
                    finish_reason = Some(hit.finish_reason());
                    safety_stop = Some(hit);
                    break;
                }

                // Track post-failure read/search thrashing: if a cargo/test/clippy
                // shell check failed and the model runs 4 consecutive read-only
                // calls without editing any file, inject a concise edit-progress hint.
                Self::update_read_thrash_hint(
                    &state.tool_invocations[invocations_before..],
                    &mut pending_check_failure,
                    &mut readonly_calls_since_check_fail,
                    &mut transcript,
                );

                let goal_completed = state.goal_context.as_ref().is_some_and(|goal| {
                    goal.requires_tool
                        && goal.satisfied
                        && !Self::required_safe_tools_for_text(&goal.text).is_empty()
                });
                if goal_completed
                    && final_response.trim().is_empty()
                    && let Some(invocation) = last_successful_output(&state.tool_invocations)
                {
                    final_response = Self::format_auto_tool_response(
                        &invocation.name,
                        invocation.output.as_deref(),
                    );
                    finish_reason = Some("tool_completed".to_string());
                }
                if goal_completed {
                    break;
                }

                // Continue loop to process tool results
                continue;
            }

            if let Some(goal) = state.goal_context.as_ref() {
                if goal.requires_tool && !goal.satisfied && !state.approval_denied {
                    transcript.push_notice(
                        "\n\nGOAL_STATUS: pending. The user request requires executing an allowed tool. Please call an appropriate tool.",
                    );
                    continue;
                }
            }

            // No tool calls found or response includes final answer, break
            break;
        }

        Ok(ModelLoopOutcome {
            state,
            final_response,
            finish_reason,
            reasoning,
            reasoning_summary,
            safety_stop,
        })
    }

    /// Runs each SDK tool call in order, stopping at the first safety limit hit.
    async fn process_sdk_tool_calls(
        &self,
        run_id: &str,
        tool_calls: Vec<ToolCall>,
        transcript: &mut pruning::ToolLoopTranscript,
        file_read_ledger: &mut pruning::FileReadLedger,
        safety: &RunSafetyBudget,
        state: &mut ModelLoopState,
    ) -> Option<SafetyLimitHit> {
        for tool_call in tool_calls {
            let tool_name = &tool_call.function_name;
            let tool_args = &tool_call.arguments;
            let resolved_args = self.resolve_tool_args_for_working_dir(tool_name, tool_args);

            if let Some(rejection_msg) = state
                .retry_guard
                .check_blocked(tool_name, resolved_args.as_ref())
                .or_else(|| RetryLoopGuard::validate_before_call(tool_name, resolved_args.as_ref()))
            {
                self.emit_event(RunEvent::ToolCall {
                    run_id: run_id.to_string(),
                    tool_name: tool_name.clone(),
                    arguments: resolved_args.as_ref().clone(),
                });
                if let Err(hit) = safety.record_tool_call(tool_name, resolved_args.as_ref()) {
                    return Some(hit);
                }
                let result = ToolResult::failure(rejection_msg);
                if let Err(err) =
                    self.log_tool_result(run_id, tool_name, resolved_args.as_ref(), &result)
                {
                    warn!("Failed to log pre-call rejected tool result: {}", err);
                }
                self.emit_tool_result(run_id, tool_name, &result);
                let (hit, _) = self.handle_tool_success(
                    &tool_call.id,
                    tool_name,
                    tool_args,
                    resolved_args.as_ref(),
                    &result,
                    transcript,
                    safety,
                    state,
                    false,
                );
                if let Some(hit) = hit {
                    return Some(hit);
                }
                continue;
            }

            if tool_name == "file_read"
                && let Some(prior_call_id) = file_read_ledger.lookup_unchanged(
                    resolved_args.as_ref(),
                    transcript,
                    self.safety_config.recent_tool_results_to_keep,
                    self.safety_config.stale_tool_result_max_chars,
                )
            {
                self.emit_event(RunEvent::ToolCall {
                    run_id: run_id.to_string(),
                    tool_name: tool_name.clone(),
                    arguments: resolved_args.as_ref().clone(),
                });
                if let Err(hit) = safety.record_tool_call(tool_name, resolved_args.as_ref()) {
                    return Some(hit);
                }
                let result = ToolResult::success(pruning::FileReadLedger::format_unchanged_hint(
                    &prior_call_id,
                ));
                if let Err(err) =
                    self.log_tool_result(run_id, tool_name, resolved_args.as_ref(), &result)
                {
                    warn!("Failed to log deduplicated file_read result: {}", err);
                }
                self.emit_tool_result(run_id, tool_name, &result);
                debug!(
                    run_id = %run_id,
                    tool_call_id = %tool_call.id,
                    prior_call_id = %prior_call_id,
                    "Short-circuited redundant file_read on unchanged file"
                );
                let (hit, _) = self.handle_tool_success(
                    &tool_call.id,
                    tool_name,
                    tool_args,
                    resolved_args.as_ref(),
                    &result,
                    transcript,
                    safety,
                    state,
                    true,
                );
                if let Some(hit) = hit {
                    return Some(hit);
                }
                continue;
            }

            let request = tracing::info_span!("agent.tool.request", %run_id, tool_call_id = %tool_call.id, tool_name = %tool_name, result = tracing::field::Empty);
            let tool_timer = Instant::now();
            let exec_result = self
                .execute_tool_key(
                    run_id,
                    tool_name,
                    tool_args,
                    Some(safety.clone()),
                    Some(&tool_call.id),
                )
                .instrument(request.clone())
                .await;
            request.record(
                "result",
                match &exec_result {
                    Ok(result) if result.success => "success",
                    Ok(_) => "unsuccessful",
                    Err(_) => "error",
                },
            );
            drop(request);
            self.log_timing("run_step.tool_execution.sdk", tool_timer);
            match exec_result {
                Ok(result) => {
                    let (hit, exchange_idx) = self.handle_tool_success(
                        &tool_call.id,
                        tool_name,
                        tool_args,
                        resolved_args.as_ref(),
                        &result,
                        transcript,
                        safety,
                        state,
                        false,
                    );
                    if result.success {
                        state.retry_guard.record_success(tool_name);
                    }
                    if tool_name == "file_read"
                        && result.success
                        && let Some(idx) = exchange_idx
                    {
                        file_read_ledger.record_read(resolved_args.as_ref(), &tool_call.id, idx);
                    } else {
                        file_read_ledger.invalidate_for_tool(tool_name, resolved_args.as_ref());
                    }
                    if let Some(hit) = hit {
                        return Some(hit);
                    }
                },
                Err(e) => {
                    file_read_ledger.invalidate_for_tool(tool_name, resolved_args.as_ref());
                    if let Some(hit) = safety.limit_hit() {
                        return Some(hit);
                    }
                    let mut error_msg = format!("Error executing tool '{}': {}", tool_name, e);
                    if let Some(warning) = state
                        .retry_guard
                        .record_failure(tool_name, resolved_args.as_ref())
                    {
                        error_msg.push('\n');
                        error_msg.push_str(&warning);
                    }
                    warn!("{}", error_msg);
                    transcript.push_tool_error(
                        &tool_call.id,
                        tool_name,
                        tool_args,
                        format!(
                            "\n\nTOOL_ERROR: {}\n\nPlease continue without this tool.",
                            error_msg
                        ),
                    );
                    state.tool_invocations.push(ToolInvocation {
                        name: tool_name.clone(),
                        arguments: tool_args.clone(),
                        success: false,
                        output: None,
                        error: Some(error_msg),
                    });
                },
            }
        }
        None
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_tool_success(
        &self,
        tool_call_id: &str,
        tool_name: &str,
        tool_args: &Value,
        resolved_args: &Value,
        result: &ToolResult,
        transcript: &mut pruning::ToolLoopTranscript,
        safety: &RunSafetyBudget,
        state: &mut ModelLoopState,
        deduplicated: bool,
    ) -> (Option<SafetyLimitHit>, Option<usize>) {
        let invocation = ToolInvocation::from_result(tool_name, tool_args.clone(), result);
        let tool_output = invocation.output.clone().unwrap_or_default();
        let was_success = invocation.success;
        let error_message = invocation
            .error
            .clone()
            .unwrap_or_else(|| "Tool execution failed".to_string());
        state.approval_denied |=
            error_message.starts_with(&format!("Tool '{tool_name}' was denied:"));
        state.tool_invocations.push(invocation);
        if let Err(hit) = safety.record_tool_output(&result.output) {
            return (Some(hit), None);
        }

        if let Some(goal) = state.goal_context.as_mut() {
            if let Err(err) = self.record_goal_tool_result(goal, tool_name, tool_args, result) {
                warn!("Failed to record goal progress: {}", err);
            }
            if result.success && goal.requires_tool && !goal.satisfied {
                let required_tools = Self::required_safe_tools_for_text(&goal.text);
                let all_required_tools_satisfied = required_tools.is_empty()
                    || required_tools.iter().all(|required_tool| {
                        tool_succeeded(&state.tool_invocations, required_tool)
                    });

                if let Err(err) =
                    self.update_goal_status(goal, "in_progress", all_required_tools_satisfied, None)
                {
                    warn!("Failed to update goal status: {}", err);
                }
            }
        }

        if was_success {
            let tool_output = self.attach_tool_images(tool_name, result, tool_output, state);
            let mut suffix = "\n\nBased on this result, please continue.".to_string();
            if let Some(goal) = state.goal_context.as_ref() {
                let pending_tools: Vec<&str> = Self::required_safe_tools_for_text(&goal.text)
                    .into_iter()
                    .filter(|required_tool| !tool_succeeded(&state.tool_invocations, required_tool))
                    .collect();
                if !pending_tools.is_empty() {
                    suffix.push_str(&format!(
                        "\n\nREQUIRED_TOOLS_PENDING: {}. Please call the pending tool(s) before finalizing.",
                        pending_tools.join(", ")
                    ));
                }
            }
            let exchange_idx = if deduplicated {
                transcript.push_deduplicated_tool_success(
                    tool_call_id,
                    tool_name,
                    tool_args,
                    tool_output,
                    suffix,
                )
            } else {
                transcript.push_tool_success(
                    tool_call_id,
                    tool_name,
                    tool_args,
                    tool_output,
                    suffix,
                )
            };
            (None, Some(exchange_idx))
        } else {
            let retry_warning = if !error_message.starts_with("RETRY_LOOP_STOPPED:") {
                state.retry_guard.record_failure(tool_name, resolved_args)
            } else {
                None
            };
            let continuation = if matches!(tool_name, "start_process" | "spawn_agent")
                && !state.approval_denied
            {
                "Diagnose and fix the cause before retrying, then continue the task. Do not resubmit the same job unchanged."
            } else if retry_warning.is_some() || error_message.starts_with("RETRY_LOOP_STOPPED:") {
                "Stop retrying the same tool call and change approach."
            } else {
                "Please continue without this tool."
            };
            let mut formatted = format!("\n\nTOOL_ERROR: {}", error_message);
            if let Some(warning) = retry_warning {
                formatted.push('\n');
                formatted.push_str(&warning);
            }
            formatted.push_str("\n\n");
            formatted.push_str(continuation);
            if state.approval_denied {
                formatted.push_str("\nThe required action was denied. Do not repeat or bypass it. Explain the blocker instead of claiming completion.");
            }
            transcript.push_tool_error(tool_call_id, tool_name, tool_args, formatted);
            (None, None)
        }
    }
    fn attach_tool_images(
        &self,
        source: &str,
        result: &ToolResult,
        mut output: String,
        state: &mut ModelLoopState,
    ) -> String {
        if !self.provider.supports_images() {
            return output;
        }
        let root = self
            .persistence
            .project_storage_dir()
            .map(|d| d.join("blobs"));
        let mut bytes: usize = state.tool_images.iter().map(|i| i.data.len()).sum();
        for image in result.images(root.as_deref()) {
            if !matches!(
                image.mime.as_str(),
                "image/png" | "image/jpeg" | "image/gif" | "image/webp"
            ) {
                continue;
            }
            if state.tool_images.len() >= 20 || bytes + image.data.len() > 20 * 1024 * 1024 {
                output.push_str("\n[image omitted: tool-loop attachment limit reached]");
                continue;
            }
            let placeholder = format!(
                "[image {} {} bytes from {source}: not supported by this provider]",
                image.mime,
                image.data.len()
            );
            output = output.replace(
                &placeholder,
                &placeholder.replace("not supported by this provider", "attached"),
            );
            bytes += image.data.len();
            state.tool_images.push(image);
        }
        output
    }
    async fn try_fast_model(
        &self,
        input: &str,
        safety: &RunSafetyBudget,
        prompt: &mut String,
        cortex_outcome: &mut cortex::TurnOutcome,
    ) -> (
        Option<(String, f32)>,
        Option<TokenUsage>,
        Option<SafetyLimitHit>,
    ) {
        let Some(task_type) = self.detect_task_type(input) else {
            return (None, None, None);
        };
        let complexity = self.estimate_task_complexity(input);
        if !self.should_use_fast_model(&task_type, complexity) {
            return (None, None, None);
        }
        let mut fast_model_final = None;
        let mut accumulated_usage: Option<TokenUsage> = None;
        let mut safety_stop = None;
        let fast_timer = Instant::now();
        let fast_result = self.fast_reasoning(safety, &task_type, input).await;
        self.log_timing("run_step.fast_reasoning_attempt", fast_timer);
        match fast_result {
            Ok((fast_text, confidence, usage)) => {
                // Accumulate usage even if we don't use the fast model result
                let mut fast_usage_limited = false;
                if let Some(u) = usage {
                    if let Err(hit) = safety.record_token_usage(&u) {
                        safety_stop = Some(hit);
                        fast_usage_limited = true;
                    }
                    accumulate_usage(&mut accumulated_usage, u);
                }

                if fast_usage_limited {
                    // Stop before making any additional model calls.
                } else if confidence >= self.escalation_threshold() {
                    cortex_outcome.fast_accepted = true;
                    fast_model_final = Some((fast_text, confidence));
                } else {
                    cortex_outcome.fast_escalated = true;
                    prompt.push_str(&format!(
                                    "\n\nFAST_MODEL_HINT (task={} confidence={:.0}%):\n{}\n\nRefine this hint and produce a complete answer.",
                                    task_type,
                                    (confidence * 100.0).round(),
                                    fast_text
                                ));
                }
            },
            Err(err) => {
                if let Some(hit) = safety.limit_hit() {
                    safety_stop = Some(hit);
                } else {
                    cortex_outcome.provider_error = true;
                    cortex_outcome.fast_escalated = true;
                    warn!("Fast reasoning failed for task {}: {}", task_type, err);
                }
            },
        }

        (fast_model_final, accumulated_usage, safety_stop)
    }

    async fn try_auto_goal_tool(
        &self,
        run_id: &str,
        goal: &mut GoalContext,
        safety: &RunSafetyBudget,
    ) -> (
        Option<String>,
        Option<ToolInvocation>,
        Option<SafetyLimitHit>,
        usize,
    ) {
        let Some((tool_name, tool_args)) = Self::infer_goal_tool_action(goal.text.as_str()) else {
            return (None, None, None, 0);
        };
        let mut auto_response = None;
        let mut tool_invocation = None;
        let mut safety_stop = None;
        let mut tool_errors = 0;
        let tool_timer = Instant::now();
        let tool_result = self
            .execute_tool(run_id, &tool_name, &tool_args, Some(safety.clone()))
            .await;
        self.log_timing("run_step.tool_execution.auto", tool_timer);
        match tool_result {
            Ok(result) => {
                let invocation =
                    ToolInvocation::from_result(&tool_name, tool_args.clone(), &result);
                if let Err(err) = safety.record_tool_output(&result.output) {
                    safety_stop = Some(err);
                }
                if let Err(err) =
                    self.record_goal_tool_result(goal, &tool_name, &tool_args, &result)
                {
                    warn!("Failed to record goal progress: {}", err);
                }
                if result.success {
                    if let Err(err) = self.update_goal_status(goal, "completed", true, None) {
                        warn!("Failed to update goal status: {}", err);
                    } else {
                        goal.satisfied = true;
                    }
                }
                auto_response = Some(Self::format_auto_tool_response(
                    &tool_name,
                    invocation.output.as_deref(),
                ));
                tool_invocation = Some(invocation);
            },
            Err(err) => {
                if let Some(hit) = safety.limit_hit() {
                    safety_stop = Some(hit);
                } else {
                    tool_errors += 1;
                    warn!("Auto tool execution '{}' failed: {}", tool_name, err);
                }
            },
        }

        (auto_response, tool_invocation, safety_stop, tool_errors)
    }

    #[cfg(feature = "openai")]
    const MAX_TOOL_USE_RETRIES: usize = 4;

    #[cfg(feature = "openai")]
    const TOOL_USE_FAILED_NUDGE: &'static str = "\n\nTOOL_VALIDATION_ERROR: The provider rejected \
        your tool call (tool_use_failed). No tools from that response were executed. Use only the \
        exact function names and argument schemas in request.tools, and ensure tool arguments are \
        valid, properly escaped JSON (for large edits, prefer file_write instead of a large \
        file_edit payload). Do not invent tools, namespaces, or dotted method names. Correct the \
        call and continue the user's task.";

    #[cfg(feature = "openai")]
    fn format_tool_use_failed_nudge(&self) -> String {
        let mut names = self.tool_registry.list();
        names.sort();
        if names.is_empty() {
            Self::TOOL_USE_FAILED_NUDGE.to_string()
        } else {
            format!(
                "{} Available tool names: {}.",
                Self::TOOL_USE_FAILED_NUDGE,
                names.join(", ")
            )
        }
    }

    #[cfg(feature = "openai")]
    fn is_tool_validation_error(error: &anyhow::Error) -> bool {
        use async_openai::error::OpenAIError;
        error
            .chain()
            .find_map(|cause| cause.downcast_ref::<OpenAIError>())
            .is_some_and(|openai_err| {
                matches!(
                    openai_err,
                    OpenAIError::ApiError(response)
                        if response.status_code.as_u16() == 400
                            && response.api_error.code.as_deref() == Some("tool_use_failed")
                )
            })
    }

    fn train_fast_step_if_active(
        &mut self,
        served_by_fast: bool,
        step_emb: Option<&[f32]>,
        label: usize,
    ) {
        if !served_by_fast {
            return;
        }
        let Some(emb) = step_emb else {
            return;
        };
        if let Some(cortex) = self.cortex.as_mut() {
            cortex.train_tool_loop_route(emb, label);
            spec_ai_otel::instrument::record_counter(
                "cortex.tool_loop_route.train",
                1,
                &[spec_ai_otel::KeyValue::new(
                    "label",
                    if label == 0 { "fast" } else { "main" },
                )],
            );
        }
    }

    fn update_read_thrash_hint(
        new_invocations: &[ToolInvocation],
        pending_check_failure: &mut bool,
        readonly_calls_since_check_fail: &mut usize,
        transcript: &mut pruning::ToolLoopTranscript,
    ) {
        if new_invocations.is_empty() {
            return;
        }
        let edited = new_invocations
            .iter()
            .any(|inv| inv.success && matches!(inv.name.as_str(), "file_edit" | "file_write"));
        if edited {
            *pending_check_failure = false;
            *readonly_calls_since_check_fail = 0;
            return;
        }
        let check_failed = new_invocations.iter().any(Self::is_failed_shell_check);
        if check_failed {
            *pending_check_failure = true;
            *readonly_calls_since_check_fail = 0;
            return;
        }
        let all_readonly = new_invocations.iter().all(|inv| {
            matches!(
                inv.name.as_str(),
                "file_read" | "rg" | "list_files" | "glob" | "find_files"
            )
        });
        if !*pending_check_failure || !all_readonly {
            return;
        }
        *readonly_calls_since_check_fail += new_invocations.len();
        if *readonly_calls_since_check_fail >= 4 {
            spec_ai_otel::instrument::record_counter("agent.loop.edit_progress_hint", 1, &[]);
            transcript.push_notice(
                "\n\nEDIT_PROGRESS_HINT: You have run multiple consecutive read/search calls since the last failing check without editing any file. Apply a targeted file_edit (or file_write) to fix the reported error/warning, then re-run the check.",
            );
            *readonly_calls_since_check_fail = 0;
        }
    }

    fn is_failed_shell_check(inv: &ToolInvocation) -> bool {
        if inv.name != "shell" {
            return false;
        }
        if !inv.success {
            return true;
        }
        inv.output.as_deref().is_some_and(|out| {
            out.contains("error[")
                || out.contains("error:")
                || out.contains("test result: FAILED")
                || out.contains("could not compile")
                || out.contains("exited with status")
        })
    }

    fn record_model_call_telemetry(
        &self,
        run_id: &str,
        provider: &dyn ModelProvider,
        prompt: &str,
        attempt: &Result<crate::agent::model::ModelResponse>,
        duration_ms: f64,
    ) {
        let provider_kind = provider.kind().as_str();
        match attempt {
            Ok(response) => {
                self.record_response(provider, self.usage_purpose, prompt, response);
                if let Some(u) = &response.usage {
                    crate::agent::telemetry::record_llm_tokens(
                        provider_kind,
                        u.prompt_tokens as u64,
                        u.completion_tokens as u64,
                        u.cached_tokens as u64,
                    );
                }
                if let Some(reason) = &response.finish_reason {
                    let label = reason
                        .split('(')
                        .next()
                        .unwrap_or(reason)
                        .trim()
                        .to_string();
                    spec_ai_otel::instrument::record_counter(
                        "gen_ai.finish_reason",
                        1,
                        &[spec_ai_otel::KeyValue::new("finish_reason", label)],
                    );
                }
            },
            Err(_) => {
                crate::agent::usage::record(
                    &self.persistence,
                    &self.session_id,
                    Some(run_id),
                    provider,
                    self.usage_purpose,
                    prompt,
                    "",
                    None,
                    None,
                );
                crate::agent::telemetry::record_llm_error(provider_kind, "request");
            },
        }
        spec_ai_otel::instrument::record_histogram(
            "gen_ai.client.infer.duration",
            duration_ms,
            &[
                spec_ai_otel::KeyValue::new("gen_ai.system", provider_kind),
                spec_ai_otel::KeyValue::new(
                    "outcome",
                    if attempt.is_ok() { "success" } else { "error" },
                ),
            ],
        );
    }

    #[allow(clippy::too_many_arguments)]
    async fn call_model_with_fast_fallback(
        &mut self,
        run_id: &str,
        step_idx: usize,
        current_prompt: &str,
        all_images: &[ImageAttachment],
        generation_config: &GenerationConfig,
        safety: &RunSafetyBudget,
        state: &mut ModelLoopState,
        mut use_fast: bool,
        step_emb: Option<&[f32]>,
    ) -> (
        Result<crate::agent::model::ModelResponse>,
        bool,
        Option<SafetyLimitHit>,
    ) {
        loop {
            if let Err(hit) = safety.record_model_call(current_prompt) {
                return (Err(anyhow::anyhow!("safety_limit_hit")), false, Some(hit));
            }
            let active_provider: Arc<dyn ModelProvider> = if use_fast {
                self.fast_provider
                    .clone()
                    .unwrap_or_else(|| self.provider.clone())
            } else {
                self.provider.clone()
            };
            let model_timer = Instant::now();
            let infer_span = tracing::info_span!(
                "gen_ai.client.infer",
                "gen_ai.system" = active_provider.kind().as_str(),
                "gen_ai.operation.name" = "chat",
            );
            let attempt = self
                .generate_interactive_response(
                    active_provider.as_ref(),
                    run_id,
                    current_prompt,
                    all_images,
                    generation_config,
                )
                .instrument(infer_span)
                .await;
            let stage = if use_fast {
                "run_step.fast_model_call"
            } else {
                "run_step.main_model_call"
            };
            self.log_timing(stage, model_timer);
            self.record_model_call_telemetry(
                run_id,
                active_provider.as_ref(),
                current_prompt,
                &attempt,
                model_timer.elapsed().as_secs_f64() * 1000.0,
            );

            if !use_fast {
                return (attempt, false, None);
            }
            let redo_reason = match &attempt {
                Err(_) => Some("provider_error"),
                Ok(resp) => {
                    if let Err(hit) = self.record_turn_usage(
                        safety,
                        &mut state.accumulated_usage,
                        resp.usage.clone(),
                    ) {
                        return (Err(anyhow::anyhow!("safety_limit_hit")), false, Some(hit));
                    }
                    self.fast_reply_needs_main_redo(resp, state)
                },
            };
            let Some(reason) = redo_reason else {
                return (attempt, true, None);
            };
            spec_ai_otel::instrument::record_counter(
                "cortex.tool_loop_route.redo",
                1,
                &[spec_ai_otel::KeyValue::new("reason", reason)],
            );
            info!(
                target: "agent_cortex",
                run_id = %run_id,
                step = step_idx,
                fast_redo = true,
                reason = reason,
                "Fast model call invalid or failed; redoing on main and training route=main"
            );
            self.train_fast_step_if_active(true, step_emb, 1);
            use_fast = false;
        }
    }

    /// Build a per-step feature embedding describing the current tool-loop state
    /// so `TinymindRouteHead` can distinguish routine reads from complex edits/repairs.
    async fn embed_tool_loop_step(
        &self,
        step_idx: usize,
        last_tool: Option<&ToolInvocation>,
        current_prompt: &str,
    ) -> Vec<f32> {
        let summary = if let Some(inv) = last_tool {
            let detail = inv.error.as_deref().or(inv.output.as_deref()).unwrap_or("");
            let snippet: String = detail.chars().take(240).collect();
            format!(
                "step={} prev_tool={} ok={} detail={}",
                step_idx, inv.name, inv.success, snippet
            )
        } else {
            let tail: String = current_prompt
                .chars()
                .rev()
                .take(240)
                .collect::<String>()
                .chars()
                .rev()
                .collect();
            format!("step={} initial prompt={}", step_idx, tail)
        };

        if let Some(ref client) = self.embeddings_client
            && let Ok(vec) = client.embed(&summary).await
            && !vec.is_empty()
        {
            return vec;
        }

        // Deterministic 64d FNV-1a token-hash fallback when no embedding backend is active.
        let mut vec = vec![0.0f32; 64];
        for token in summary.split_whitespace() {
            let mut h: u64 = 0xcbf29ce484222325;
            for b in token.as_bytes() {
                h ^= u64::from(*b);
                h = h.wrapping_mul(0x100000001b3);
            }
            let idx = (h as usize) % vec.len();
            vec[idx] += if (h >> 63) == 0 { 1.0 } else { -1.0 };
        }
        vec
    }

    /// Check whether a fast-model response should be immediately redone on `main`
    /// before executing any tools.
    fn fast_reply_needs_main_redo(
        &self,
        response: &crate::agent::model::ModelResponse,
        state: &ModelLoopState,
    ) -> Option<&'static str> {
        let tool_calls = response.tool_calls.as_deref().unwrap_or(&[]);
        if tool_calls.is_empty() {
            let goal_needs_tool = state
                .goal_context
                .as_ref()
                .is_some_and(|g| g.requires_tool && !g.satisfied && !state.approval_denied);
            if goal_needs_tool {
                return Some("missing_required_tool_call");
            }
            if response.content.trim().is_empty() {
                return Some("empty_response");
            }
            return None;
        }
        for tc in tool_calls {
            if !self.tool_registry.has(&tc.function_name) {
                return Some("unknown_tool");
            }
            let resolved = self.resolve_tool_args_for_working_dir(&tc.function_name, &tc.arguments);
            if state
                .retry_guard
                .check_blocked(&tc.function_name, resolved.as_ref())
                .is_some()
                || RetryLoopGuard::validate_before_call(&tc.function_name, resolved.as_ref())
                    .is_some()
            {
                return Some("invalid_or_blocked_tool_args");
            }
        }
        None
    }

    async fn generate_interactive_response(
        &self,
        provider: &dyn ModelProvider,
        run_id: &str,
        prompt: &str,
        attachments: &[ImageAttachment],
        config: &GenerationConfig,
    ) -> Result<crate::agent::model::ModelResponse> {
        if self.event_sender.is_none() {
            return provider
                .generate_with_attachments(prompt, attachments, config)
                .await;
        }
        self.emit_event(RunEvent::MessageStarted {
            run_id: run_id.into(),
        });
        let (tx, mut rx) = mpsc::channel(32);
        let generation = provider.generate_with_deltas(prompt, attachments, config, tx);
        tokio::pin!(generation);
        loop {
            tokio::select! {
                result = &mut generation => {
                    while let Ok(content) = rx.try_recv() {
                        self.emit_event(RunEvent::MessageDelta { run_id: run_id.into(), content });
                    }
                    return result;
                }
                Some(content) = rx.recv() => {
                    self.emit_event(RunEvent::MessageDelta { run_id: run_id.into(), content });
                }
            }
        }
    }

    /// Execute a structured spec by converting it into a single prompt.
    pub async fn run_spec(&mut self, spec: &AgentSpec) -> Result<AgentOutput> {
        debug!(
            "Executing structured spec '{}' (source: {:?})",
            spec.display_name(),
            spec.source_path()
        );
        let prompt = spec.to_prompt();
        self.run_step(&prompt).await
    }

    /// Return whether the active provider supports streaming responses.
    pub fn supports_streaming(&self) -> bool {
        self.provider.metadata().supports_streaming
    }

    /// Execute a streaming interaction step.
    ///
    /// Returns a stream of text chunks. After consuming the stream, call
    /// `finalize_streaming_step` with the accumulated content to store the
    /// assistant message and update conversation history.
    pub async fn run_step_streaming(
        &mut self,
        input: &str,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ModelStreamItem>> + Send>>> {
        // A07: span covers stream setup; total streaming duration is recorded
        // in `finalize_streaming_step`.
        let span = tracing::info_span!("agent.run.streaming", session_id = %self.session_id,
            "cortex.mode" = tracing::field::Empty,
            "cortex.healthy" = tracing::field::Empty,
            "cortex.reward" = tracing::field::Empty,
            "cortex.chosen_route" = tracing::field::Empty,
            "cortex.novelty" = tracing::field::Empty,
            "cortex.population_rate_hz" = tracing::field::Empty,
            "cortex.active_fraction" = tracing::field::Empty,
            "cortex.latency_ms" = tracing::field::Empty,
        );
        self.run_step_streaming_internal(input, &[])
            .instrument(span)
            .await
    }

    pub async fn run_step_streaming_with_attachments(
        &mut self,
        input: &str,
        attachments: &[ImageAttachment],
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ModelStreamItem>> + Send>>> {
        let span = tracing::info_span!("agent.run.streaming", session_id = %self.session_id,
            "cortex.mode" = tracing::field::Empty,
            "cortex.healthy" = tracing::field::Empty,
            "cortex.reward" = tracing::field::Empty,
            "cortex.chosen_route" = tracing::field::Empty,
            "cortex.novelty" = tracing::field::Empty,
            "cortex.population_rate_hz" = tracing::field::Empty,
            "cortex.active_fraction" = tracing::field::Empty,
            "cortex.latency_ms" = tracing::field::Empty,
        );
        self.run_step_streaming_internal(input, attachments)
            .instrument(span)
            .await
    }

    async fn run_step_streaming_internal(
        &mut self,
        input: &str,
        attachments: &[ImageAttachment],
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ModelStreamItem>> + Send>>> {
        let safety = self.start_safety_budget();
        self.streaming_safety = Some(safety.clone());
        self.last_turn_usage = None;
        self.begin_instruction_run();

        let embedding = self.begin_cortex_turn(input).await;
        let (memory_k, graph_depth) = self.cortex_recall_limits();

        // Step 1: Recall relevant memories
        let recall_result = self
            .recall_memories_with_embedding(
                input,
                embedding.as_deref(),
                memory_k,
                graph_depth,
                self.cortex.is_some(),
            )
            .await?;
        let recalled_messages = recall_result.messages;

        // Step 2: Build prompt with context
        #[cfg(feature = "openai")]
        let mut prompt = self.build_prompt(input, &recalled_messages).await?;
        #[cfg(not(feature = "openai"))]
        let prompt = self.build_prompt(input, &recalled_messages).await?;

        // Step 3: Start streaming from the provider. Do this before mutating
        // conversation state so callers can safely fall back to non-streaming
        // generation if the provider cannot start a stream.
        let generation_config = safety.clamp_generation_config(&self.build_generation_config());
        #[cfg(feature = "openai")]
        let mut tool_validation_retries = 0;
        let stream = loop {
            if let Err(hit) = safety.record_model_call(&prompt) {
                let user_message_id = self
                    .store_message_with_embedding(
                        MessageRole::User,
                        input,
                        None,
                        embedding.as_deref(),
                    )
                    .await?;
                self.conversation_history.push(Message {
                    id: user_message_id,
                    session_id: self.session_id.clone(),
                    role: MessageRole::User,
                    content: input.to_string(),
                    created_at: Utc::now(),
                });

                let response = RunSafetyBudget::safety_response(&hit);
                let stream = futures::stream::iter(vec![
                    Ok(ModelStreamItem::Content(response)),
                    Ok(ModelStreamItem::FinishReason(hit.finish_reason())),
                ]);
                return Ok(Box::pin(stream));
            }

            match self
                .provider
                .stream_with_attachments(&prompt, attachments, &generation_config)
                .await
            {
                Ok(stream) => break stream,
                Err(error) => {
                    #[cfg(feature = "openai")]
                    if tool_validation_retries < Self::MAX_TOOL_USE_RETRIES
                        && Self::is_tool_validation_error(&error)
                    {
                        tool_validation_retries += 1;
                        warn!(
                            retry = tool_validation_retries,
                            max_retries = Self::MAX_TOOL_USE_RETRIES,
                            error = %error,
                            "Provider returned tool_use_failed starting stream; retrying with format-repair nudge"
                        );
                        prompt.push_str(&self.format_tool_use_failed_nudge());
                        continue;
                    }
                    self.finish_cortex_turn(
                        cortex::TurnOutcome {
                            provider_error: true,
                            ..Default::default()
                        },
                        "main",
                    )
                    .await;
                    return Err(error).context("Failed to start streaming response from model");
                },
            }
        };

        self.streaming_prompt = Some(prompt);
        self.current_run_id = Some(format!("run-{}", Utc::now().timestamp_micros()));
        // Step 4: Store user message
        let user_message_id = self
            .store_message_with_embedding(MessageRole::User, input, None, embedding.as_deref())
            .await?;

        // Update conversation history with user message
        self.conversation_history.push(Message {
            id: user_message_id,
            session_id: self.session_id.clone(),
            role: MessageRole::User,
            content: input.to_string(),
            created_at: Utc::now(),
        });

        Ok(stream)
    }

    /// Finalize a streaming step by storing the assistant message.
    ///
    /// Call this after consuming the stream from `run_step_streaming`.
    pub async fn finalize_streaming_step(
        &mut self,
        content: &str,
        token_usage: Option<TokenUsage>,
        finish_reason: Option<String>,
    ) -> Result<AgentOutput> {
        let pending = std::pin::pin!(std::future::pending::<()>());
        let pending_dyn: std::pin::Pin<&mut (dyn std::future::Future<Output = ()> + Send)> =
            pending;
        self.finalize_streaming_step_with_cancel(
            content,
            token_usage,
            finish_reason,
            &|| false,
            pending_dyn,
        )
        .await
        .map(|opt| opt.expect("unbounded finalize_streaming_step cannot cancel"))
    }

    /// Finalize a streaming step while observing cancellation during interruptible
    /// pre-commit work (e.g. reasoning summarization). Once the storage commit point
    /// is reached, the assistant message and usage record commit atomically.
    pub async fn finalize_streaming_step_with_cancel(
        &mut self,
        content: &str,
        token_usage: Option<TokenUsage>,
        finish_reason: Option<String>,
        is_cancelled: &(dyn Fn() -> bool + Send + Sync),
        mut wait_cancel: std::pin::Pin<&mut (dyn std::future::Future<Output = ()> + Send)>,
    ) -> Result<Option<AgentOutput>> {
        let run_id = self
            .current_run_id
            .clone()
            .unwrap_or_else(|| format!("run-{}", Utc::now().timestamp_micros()));
        if let Some(prompt) = self.streaming_prompt.take() {
            let purpose = if self.usage_purpose == crate::persistence::usage::UsagePurpose::Main {
                crate::persistence::usage::UsagePurpose::Streaming
            } else {
                self.usage_purpose
            };
            crate::agent::usage::record(
                &self.persistence,
                &self.session_id,
                Some(&run_id),
                self.provider.as_ref(),
                purpose,
                &prompt,
                content,
                None,
                token_usage.as_ref(),
            );
        }
        if let Some(usage) = &token_usage {
            crate::agent::telemetry::record_llm_tokens(
                self.provider.kind().as_str(),
                usage.prompt_tokens as u64,
                usage.completion_tokens as u64,
                usage.cached_tokens as u64,
            );
        }

        if is_cancelled() {
            let _ = self.streaming_safety.take();
            return Ok(None);
        }

        let finalize_timer = Instant::now();
        let safety = self
            .streaming_safety
            .take()
            .unwrap_or_else(|| self.start_safety_budget());
        let mut accumulated_usage = token_usage;
        self.last_turn_usage = accumulated_usage.clone();
        let mut effective_content = content.to_string();
        let mut effective_finish_reason = finish_reason;

        if let Some(usage) = &accumulated_usage
            && let Err(hit) = safety.record_token_usage(usage)
        {
            effective_content = RunSafetyBudget::safety_response(&hit);
            effective_finish_reason = Some(hit.finish_reason());
        }

        // Parse reasoning if present in the final content
        let (reasoning, mut final_content) = parse_thinking_tokens(&effective_content);
        let mut reasoning_summary = None;

        if let Some(reasoning_text) = &reasoning {
            let (summary, summary_usage) = tokio::select! {
                biased;
                () = wait_cancel.as_mut() => return Ok(None),
                res = self.summarize_reasoning(&safety, reasoning_text) => res,
            };
            if is_cancelled() {
                return Ok(None);
            }
            reasoning_summary = summary;
            if let Some(hit) = safety.limit_hit() {
                final_content = RunSafetyBudget::safety_response(&hit);
                effective_finish_reason = Some(hit.finish_reason());
            }
            if let Some(u) = summary_usage {
                if let Err(hit) = safety.record_token_usage(&u) {
                    final_content = RunSafetyBudget::safety_response(&hit);
                    effective_finish_reason = Some(hit.finish_reason());
                }
                if let Some(acc) = accumulated_usage.as_mut() {
                    acc.add(&u);
                } else {
                    accumulated_usage = Some(u);
                }
                self.last_turn_usage = accumulated_usage.clone();
            }
        }

        if is_cancelled() {
            return Ok(None);
        }

        // Store the assistant message
        let message_id = self
            .store_message(MessageRole::Assistant, &final_content)
            .await?;

        // Update conversation history
        self.conversation_history.push(Message {
            id: message_id,
            session_id: self.session_id.clone(),
            role: MessageRole::Assistant,
            content: final_content.clone(),
            created_at: Utc::now(),
        });

        let graph_debug = self.snapshot_graph_debug_info().ok();

        spec_ai_otel::instrument::record_histogram(
            "agent.run.streaming.finalize",
            finalize_timer.elapsed().as_secs_f64() * 1000.0,
            &[spec_ai_otel::KeyValue::new("outcome", "success")],
        );

        self.finish_cortex_turn(
            cortex::TurnOutcome {
                safety_stop: safety.limit_hit().is_some(),
                provider_error: effective_finish_reason.as_deref() == Some("error"),
                ..Default::default()
            },
            "main",
        )
        .await;

        Ok(Some(AgentOutput {
            response: final_content,
            response_message_id: Some(message_id),
            token_usage: accumulated_usage,
            tool_invocations: Vec::new(), // Streaming currently doesn't support tools in this path
            finish_reason: effective_finish_reason,
            recall_stats: None, // Recall stats are lost in current streaming implementation
            run_id,
            next_action: None,
            reasoning,
            reasoning_summary,
            graph_debug,
            safety: safety.stats(),
            cortex: self.cortex_record().cloned(),
        }))
    }

    fn snapshot_graph_debug_info(&self) -> Result<GraphDebugInfo> {
        let mut info = GraphDebugInfo {
            enabled: self.profile.enable_graph,
            graph_memory_enabled: self.profile.graph_memory,
            auto_graph_enabled: self.profile.auto_graph,
            graph_steering_enabled: self.profile.graph_steering,
            node_count: 0,
            edge_count: 0,
            recent_nodes: Vec::new(),
        };

        if !self.profile.enable_graph {
            return Ok(info);
        }

        info.node_count = self.persistence.count_graph_nodes(&self.session_id)? as usize;
        info.edge_count = self.persistence.count_graph_edges(&self.session_id)? as usize;

        // Extract some relevant nodes for debug visualization.
        let nodes = self
            .persistence
            .list_graph_nodes(&self.session_id, None, Some(10))?;

        for node in nodes {
            info.recent_nodes.push(GraphDebugNode {
                id: node.id,
                label: node.label,
                node_type: node.node_type.as_str().to_string(),
            });
        }

        Ok(info)
    }
}

#[cfg(test)]
mod retry_guard_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rejects_empty_missing_or_whitespace_rg_pattern_before_call() {
        assert!(RetryLoopGuard::validate_before_call("rg", &json!({})).is_some());
        assert!(RetryLoopGuard::validate_before_call("rg", &json!({"pattern": ""})).is_some());
        assert!(
            RetryLoopGuard::validate_before_call("rg", &json!({"pattern": "   \t\n"})).is_some()
        );
        assert!(RetryLoopGuard::validate_before_call("rg", &json!({"pattern": null})).is_some());
        assert!(
            RetryLoopGuard::validate_before_call("rg", &json!({"pattern": "fn main"})).is_none()
        );
        assert!(RetryLoopGuard::validate_before_call("file_read", &json!({})).is_none());
    }

    #[test]
    fn blocks_identical_failed_rg_after_two_failures_and_allows_changed_approach() {
        let mut guard = RetryLoopGuard::default();
        let args = json!({"pattern": "mod tests {", "path": "src/lib.rs"});
        let args_reordered = json!({"path": "src/lib.rs", "pattern": "mod tests {"});

        assert!(guard.check_blocked("rg", &args).is_none());
        assert!(guard.record_failure("rg", &args).is_none());
        assert!(guard.check_blocked("rg", &args).is_none());

        let warning = guard.record_failure("rg", &args_reordered);
        assert!(
            warning
                .as_deref()
                .is_some_and(|w| w.contains("RETRY_LOOP_WARNING")),
            "expected warning on 2nd identical failure, got: {warning:?}"
        );

        let blocked = guard.check_blocked("rg", &args);
        assert!(
            blocked
                .as_deref()
                .is_some_and(|b| b.contains("RETRY_LOOP_STOPPED") && b.contains("fixed_strings")),
            "expected blocked on 3rd identical attempt, got: {blocked:?}"
        );

        // Changing approach (adding fixed_strings=true) is allowed.
        let fixed_args =
            json!({"pattern": "mod tests {", "path": "src/lib.rs", "fixed_strings": true});
        assert!(guard.check_blocked("rg", &fixed_args).is_none());
    }

    #[test]
    fn blocks_identical_failed_file_edit_and_resets_after_file_mutation() {
        let mut guard = RetryLoopGuard::default();
        let edit_args = json!({"path": "src/lib.rs", "old_string": "foo", "new_string": "bar"});

        assert!(guard.record_failure("file_edit", &edit_args).is_none());
        assert!(guard.record_failure("file_edit", &edit_args).is_some());
        assert!(
            guard
                .check_blocked("file_edit", &edit_args)
                .as_deref()
                .is_some_and(|b| b.contains("RETRY_LOOP_STOPPED") && b.contains("file_read"))
        );

        // Non-guarded tools are unaffected.
        assert!(
            guard
                .record_failure("shell", &json!({"cmd": "cargo test"}))
                .is_none()
        );
        assert!(
            guard
                .record_failure("shell", &json!({"cmd": "cargo test"}))
                .is_none()
        );
        assert!(
            guard
                .check_blocked("shell", &json!({"cmd": "cargo test"}))
                .is_none()
        );

        // Successful file_write resets tracked failures because file contents changed.
        guard.record_success("file_write");
        assert!(guard.check_blocked("file_edit", &edit_args).is_none());
    }

    #[test]
    fn repeated_empty_rg_patterns_hit_retry_loop_stopped_on_third_attempt() {
        let mut guard = RetryLoopGuard::default();
        let empty_args = json!({"pattern": "   "});

        for attempt in 1..=2 {
            let msg = guard
                .check_blocked("rg", &empty_args)
                .or_else(|| RetryLoopGuard::validate_before_call("rg", &empty_args))
                .expect("empty pattern should be rejected");
            assert!(
                msg.contains("rg rejected before execution"),
                "attempt {attempt}: {msg}"
            );
            guard.record_failure("rg", &empty_args);
        }

        let third = guard
            .check_blocked("rg", &empty_args)
            .or_else(|| RetryLoopGuard::validate_before_call("rg", &empty_args))
            .expect("third identical empty pattern should be blocked");
        assert!(
            third.contains("RETRY_LOOP_STOPPED"),
            "expected RETRY_LOOP_STOPPED on 3rd attempt, got: {third}"
        );
    }
}
