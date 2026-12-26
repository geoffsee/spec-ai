use super::*;
use crate::agent::model::ToolCall;
use std::collections::HashMap;
use tracing::Instrument;

/// Number of identical failed `rg`, `file_edit`, or `search` calls allowed before the
/// retry-loop guard stops further identical retries and forces a change of approach.
const MAX_IDENTICAL_FAILED_RETRIES: usize = 2;

/// Number of empty-input pre-call rejections (`rg` without `pattern` when `files != true`,
/// or `search` without `query`) allowed across *any* argument variations before the
/// retry-loop guard stops further empty-input calls immediately.
const MAX_EMPTY_INPUT_RETRIES: usize = 1;

/// Default number of identical `search` calls (whether successful or failed) allowed
/// without an intervening file mutation before the retry-loop guard intercepts the next
/// identical call and nudges the model to change approach before `max_repeated_tool_calls`
/// terminates the run.
const MAX_IDENTICAL_SEARCH_REPEATS: usize = 2;

/// Tracks identical failed `rg`, `file_edit`, and `search` calls — as well as repeated
/// identical `search` calls with no intervening file edits — within a single turn to
/// stop runaway retry loops before they waste tokens or trip `max_repeated_tool_calls`.
struct RetryLoopGuard {
    failed_counts: HashMap<String, usize>,
    search_call_counts: HashMap<String, usize>,
    search_repeat_limit: usize,
}

impl Default for RetryLoopGuard {
    fn default() -> Self {
        Self {
            failed_counts: HashMap::new(),
            search_call_counts: HashMap::new(),
            search_repeat_limit: MAX_IDENTICAL_SEARCH_REPEATS,
        }
    }
}

impl RetryLoopGuard {
    /// Creates a guard whose `search` repeat limit is strictly below
    /// `max_repeated_tool_calls` (when `max_repeated_tool_calls > 1`) so repeated
    /// identical `search` calls are intercepted with a recoverable nudge before the
    /// fatal safety limit terminates the run.
    fn with_max_repeated_tool_calls(max_repeated_tool_calls: usize) -> Self {
        let search_repeat_limit =
            MAX_IDENTICAL_SEARCH_REPEATS.min(max_repeated_tool_calls.saturating_sub(1).max(1));
        Self {
            failed_counts: HashMap::new(),
            search_call_counts: HashMap::new(),
            search_repeat_limit,
        }
    }

    fn is_guarded_tool(tool_name: &str) -> bool {
        matches!(tool_name, "rg" | "file_edit" | "search")
    }

    fn empty_input_bucket_key(tool_name: &str, args: &Value) -> Option<&'static str> {
        match tool_name {
            "rg" => {
                if args.get("files").and_then(Value::as_bool) == Some(true) {
                    return None;
                }
                let has_pattern = args
                    .get("pattern")
                    .and_then(Value::as_str)
                    .is_some_and(|pat| !pat.trim().is_empty());
                if has_pattern {
                    None
                } else {
                    Some("rg:__empty_pattern__")
                }
            },
            "search" => {
                let has_query = args
                    .get("query")
                    .and_then(Value::as_str)
                    .is_some_and(|q| !q.trim().is_empty());
                if has_query {
                    None
                } else {
                    Some("search:__empty_query__")
                }
            },
            _ => None,
        }
    }

    fn failure_limit(tool_name: &str, args: &Value) -> usize {
        if Self::empty_input_bucket_key(tool_name, args).is_some() {
            MAX_EMPTY_INPUT_RETRIES
        } else {
            MAX_IDENTICAL_FAILED_RETRIES
        }
    }

    fn canonical_key(tool_name: &str, args: &Value) -> String {
        if let Some(bucket) = Self::empty_input_bucket_key(tool_name, args) {
            return bucket.to_string();
        }
        let canonical = canonicalize_json(args);
        let serialized = serde_json::to_string(&canonical).unwrap_or_else(|_| args.to_string());
        let hash = blake3::hash(serialized.as_bytes()).to_hex().to_string();
        format!("{tool_name}:{hash}")
    }

    fn change_approach_hint(tool_name: &str) -> &'static str {
        match tool_name {
            "rg" => {
                "Change approach: escape regex metacharacters, pass fixed_strings=true for literal text, set files=true to list file paths, or read a specific file directly with file_read."
            },
            "file_edit" => {
                "Change approach: re-read the file with file_read to verify exact lines, include more unique surrounding context, or rewrite the file with file_write."
            },
            "search" => {
                "You already ran this exact search query. Change the query, use `rg` (or `rg` with `files=true` to list files) or `file_read` on a specific path, or proceed to editing."
            },
            _ => "Change approach instead of retrying the same arguments.",
        }
    }

    /// Rejects empty or missing `rg` patterns (when `files != true`) or `search` queries
    /// before invoking the tool.
    fn validate_before_call(tool_name: &str, args: &Value) -> Option<String> {
        match Self::empty_input_bucket_key(tool_name, args) {
            Some("rg:__empty_pattern__") => Some(
                "rg rejected before execution: 'pattern' must be a non-empty string unless 'files: true' is set. Pass a concrete search pattern (or fixed_strings=true for literal text), set 'files: true' to list file paths in a directory, or call 'file_read' to read a specific file."
                    .to_string(),
            ),
            Some("search:__empty_query__") => Some(
                "search rejected before execution: 'query' must be a non-empty string. Pass a concrete search query, or use `rg` (with a pattern, or `files: true` to list files) / `file_read` on a specific path instead."
                    .to_string(),
            ),
            _ => None,
        }
    }

    /// Returns a stop-and-change-approach error if an empty-input validation failure has
    /// already occurred once (across any argument variation), if an identical `rg`,
    /// `file_edit`, or `search` call has already failed `MAX_IDENTICAL_FAILED_RETRIES`
    /// times, or if an identical `search` call has already been executed
    /// `search_repeat_limit` times without an intervening file mutation.
    fn check_blocked(&self, tool_name: &str, args: &Value) -> Option<String> {
        if !Self::is_guarded_tool(tool_name) {
            return None;
        }
        let key = Self::canonical_key(tool_name, args);
        let failed_count = self.failed_counts.get(&key).copied().unwrap_or(0);
        let fail_limit = Self::failure_limit(tool_name, args);

        if let Some(bucket) = Self::empty_input_bucket_key(tool_name, args)
            && failed_count >= fail_limit
        {
            return Some(match bucket {
                "rg:__empty_pattern__" => format!(
                    "RETRY_LOOP_STOPPED: 'rg' was already rejected {failed_count} time(s) for an empty 'pattern'. Do NOT call 'rg' with an empty 'pattern' again (changing path, type, or flags will still be rejected). Pass a non-empty 'pattern', set 'files: true' to list file paths, or use 'file_read' to read a specific file."
                ),
                "search:__empty_query__" => format!(
                    "RETRY_LOOP_STOPPED: 'search' was already rejected {failed_count} time(s) for an empty 'query'. Do NOT call 'search' with an empty 'query' again. Pass a non-empty 'query', or use 'rg' (with a pattern or 'files: true') / 'file_read' instead."
                ),
                _ => format!(
                    "RETRY_LOOP_STOPPED: '{tool_name}' was already rejected {failed_count} time(s) for empty required input. {}",
                    Self::change_approach_hint(tool_name)
                ),
            });
        }

        if tool_name == "search" {
            let search_count = self.search_call_counts.get(&key).copied().unwrap_or(0);
            let effective_count = search_count.max(failed_count);
            if failed_count >= fail_limit || effective_count >= self.search_repeat_limit {
                let repeat_count = effective_count + 1;
                tracing::info!(
                    event = "retry_loop_guard_search_blocked",
                    tool_name = "search",
                    repeat_count = repeat_count,
                    prior_calls = effective_count,
                    failed_calls = failed_count,
                    "Blocked repeated identical search call before max_repeated_tool_calls"
                );
                let detail = if failed_count >= fail_limit {
                    format!(
                        "Identical 'search' call already failed {failed_count} times with the same arguments."
                    )
                } else {
                    format!(
                        "You already ran this exact 'search' query {effective_count} times with the same arguments and no intervening file edits."
                    )
                };
                return Some(format!(
                    "RETRY_LOOP_STOPPED: {detail} Do NOT retry it unchanged. {}",
                    Self::change_approach_hint(tool_name)
                ));
            }
            return None;
        }

        if failed_count >= fail_limit {
            Some(format!(
                "RETRY_LOOP_STOPPED: Identical '{tool_name}' call already failed {failed_count} times with the same arguments. Do NOT retry it unchanged. {}",
                Self::change_approach_hint(tool_name)
            ))
        } else {
            None
        }
    }

    /// Records a failed `rg`, `file_edit`, or `search` call. When the failure count reaches
    /// the applicable threshold (`1` for empty-input rejections, `2` for identical tool
    /// failures), returns an explicit warning instructing the model to stop and change
    /// approach.
    fn record_failure(&mut self, tool_name: &str, args: &Value) -> Option<String> {
        if !Self::is_guarded_tool(tool_name) {
            return None;
        }
        let fail_limit = Self::failure_limit(tool_name, args);
        let is_empty_bucket = Self::empty_input_bucket_key(tool_name, args).is_some();
        let key = Self::canonical_key(tool_name, args);
        if tool_name == "search" {
            *self.search_call_counts.entry(key.clone()).or_insert(0) += 1;
        }
        let entry = self.failed_counts.entry(key).or_insert(0);
        *entry += 1;
        if *entry >= fail_limit {
            if is_empty_bucket {
                Some(format!(
                    "RETRY_LOOP_WARNING: '{tool_name}' was rejected for empty required input. Any further '{tool_name}' call with an empty pattern/query will be blocked immediately regardless of other flags. {}",
                    Self::change_approach_hint(tool_name)
                ))
            } else {
                Some(format!(
                    "RETRY_LOOP_WARNING: This exact '{tool_name}' call has now failed {} times. Stop retrying identical arguments. {}",
                    *entry,
                    Self::change_approach_hint(tool_name)
                ))
            }
        } else {
            None
        }
    }

    /// Tracks successful `search` calls for identical-repeat detection, and clears tracked
    /// failures and search repeat counts when a file mutation succeeds so subsequent calls
    /// against updated file contents are evaluated fresh.
    fn record_success(&mut self, tool_name: &str, args: &Value) {
        if matches!(tool_name, "file_edit" | "file_write") {
            self.failed_counts.clear();
            self.search_call_counts.clear();
        } else if tool_name == "search" {
            let key = Self::canonical_key(tool_name, args);
            *self.search_call_counts.entry(key).or_insert(0) += 1;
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
            "otel.kind" = "server",
            "spec_ai.dataflow.kind" = "recurrent",
            "spec_ai.dataflow.state" = "turn_active",
            "spec_ai.dataflow.trigger" = "user_input",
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
        let tools_available = self.has_callable_tool().await;
        let mut goal_context = Some(self.create_goal_context(
            user_message_id,
            input,
            self.profile.enable_graph,
            tools_available,
        )?);

        // Step 4: Agent loop with tool execution
        let mut tool_invocations = Vec::new();
        let final_response: String;
        let finish_reason: Option<String>;
        let mut auto_response: Option<String> = None;
        let mut reasoning: Option<String> = None;
        let mut reasoning_summary: Option<String> = None;

        // Heuristic auto-tools (e.g. `ls -a` for trivial "list files in this directory")
        // only belong with interactive graph-driven short-circuits. Coding agents with
        // enable_graph=false or headless/one-shot runs with auto_tool_enabled=false must
        // reach the normal model/tool loop.
        let auto_tool_allowed = self.profile.enable_graph && self.auto_tool_enabled;
        if auto_tool_allowed {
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

        let skip_model = auto_tool_allowed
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
                        retry_guard: RetryLoopGuard::with_max_repeated_tool_calls(
                            self.safety_config.max_repeated_tool_calls,
                        ),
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

    #[spec_ai_otel::dataflow_span(
        name = "agent.model_loop",
        kind = "internal",
        flow = "recurrent",
        parent = "agent.turn",
        edges = [
            "boundary:agent.safety.loop_iteration",
            "boundary:agent.tool.authorize",
            "recurrent:agent.model_loop"
        ],
        reads = [
            "tool_loop_transcript",
            "file_read_ledger",
            "retry_loop_guard",
            "safety_budget",
            "project_instructions",
            "job_runtime"
        ],
        writes = [
            "tool_loop_transcript",
            "file_read_ledger",
            "retry_loop_guard",
            "graph_nodes",
            "graph_edges"
        ],
        state = "model_loop",
        trigger = "prompt_ready"
    )]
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
        loop {
            if let Err(hit) = safety.record_loop_iteration() {
                final_response = RunSafetyBudget::safety_response(&hit);
                finish_reason = Some(hit.finish_reason());
                break;
            }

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
            if rendered.pruned_count > 0 || rendered.checkpoint_advanced {
                spec_ai_otel::instrument::record_counter(
                    "agent.loop.prune_checkpoint",
                    1,
                    &[spec_ai_otel::KeyValue::new(
                        "checkpoint_advanced",
                        rendered.checkpoint_advanced,
                    )],
                );
                spec_ai_otel::instrument::record_histogram(
                    "agent.loop.prune_chars_saved",
                    rendered.chars_saved as f64,
                    &[],
                );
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

            // Generate response using model
            let generation_config = safety.clamp_generation_config(&self.build_generation_config());
            if let Err(hit) = safety.record_model_call(current_prompt) {
                final_response = RunSafetyBudget::safety_response(&hit);
                finish_reason = Some(hit.finish_reason());
                break;
            }
            let model_timer = Instant::now();
            // A03: `gen_ai.client.infer` span + duration histogram, token
            // counters, and error counter for the main provider call.
            let infer_span = tracing::info_span!(
                "gen_ai.client.infer",
                "gen_ai.system" = self.provider.kind().as_str(),
                "gen_ai.operation.name" = "chat",
            );
            let mut all_images = attachments.to_vec();
            all_images.extend(state.tool_images.iter().cloned());
            let response_result = self
                .generate_interactive_response(
                    run_id,
                    current_prompt,
                    &all_images,
                    &generation_config,
                )
                .instrument(infer_span)
                .await;
            self.log_timing("run_step.main_model_call", model_timer);
            match &response_result {
                Ok(response) => self.record_response(
                    self.provider.as_ref(),
                    self.usage_purpose,
                    current_prompt,
                    response,
                ),
                Err(_) => crate::agent::usage::record(
                    &self.persistence,
                    &self.session_id,
                    Some(run_id),
                    self.provider.as_ref(),
                    self.usage_purpose,
                    current_prompt,
                    "",
                    None,
                    None,
                ),
            }
            match &response_result {
                Ok(response) => {
                    if let Some(u) = &response.usage {
                        crate::agent::telemetry::record_llm_tokens(
                            self.provider.kind().as_str(),
                            u.prompt_tokens as u64,
                            u.completion_tokens as u64,
                            u.cached_tokens as u64,
                        );
                    }
                    if let Some(reason) = &response.finish_reason {
                        spec_ai_otel::instrument::record_counter(
                            "gen_ai.finish_reason",
                            1,
                            &[spec_ai_otel::KeyValue::new(
                                "finish_reason",
                                reason
                                    .split('(')
                                    .next()
                                    .unwrap_or(reason)
                                    .trim()
                                    .to_string(),
                            )],
                        );
                    }
                },
                Err(_) => {
                    crate::agent::telemetry::record_llm_error(
                        self.provider.kind().as_str(),
                        "request",
                    );
                },
            }
            spec_ai_otel::instrument::record_histogram(
                "gen_ai.client.infer.duration",
                model_timer.elapsed().as_secs_f64() * 1000.0,
                &[
                    spec_ai_otel::KeyValue::new("gen_ai.system", self.provider.kind().as_str()),
                    spec_ai_otel::KeyValue::new(
                        "outcome",
                        if response_result.is_ok() {
                            "success"
                        } else {
                            "error"
                        },
                    ),
                ],
            );
            let response = match response_result {
                Ok(response) => response,
                Err(error) => {
                    #[cfg(feature = "openai")]
                    if tool_validation_retries < Self::MAX_TOOL_USE_RETRIES
                        && Self::is_tool_validation_error(&error)
                    {
                        tool_validation_retries += 1;
                        spec_ai_otel::instrument::record_counter(
                            "agent.llm.tool_use_failed_retry",
                            1,
                            &[spec_ai_otel::KeyValue::new("path", "tool_loop")],
                        );
                        warn!(
                            retry = tool_validation_retries,
                            max_retries = Self::MAX_TOOL_USE_RETRIES,
                            error = %error,
                            "Provider returned tool_use_failed; retrying with format-repair nudge"
                        );
                        // Never parse or execute the provider's failed_generation.
                        // A fresh call uses the same approval and safety checks.
                        transcript.push_notice(Self::TOOL_USE_FAILED_NUDGE);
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
                    tracing::Span::current().record("otel.status_code", "error");
                    return Err(error).context("Failed to generate response from model");
                },
            };

            // Accumulate usage
            if let Err(hit) =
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
                if let Some(hit) = self
                    .process_sdk_tool_calls(
                        run_id,
                        sdk_tool_calls,
                        &mut transcript,
                        &mut file_read_ledger,
                        safety,
                        &mut state,
                    )
                    .await
                {
                    final_response = RunSafetyBudget::safety_response(&hit);
                    finish_reason = Some(hit.finish_reason());
                    safety_stop = Some(hit);
                    break;
                }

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

        if safety_stop.is_some() || safety.limit_hit().is_some() {
            tracing::Span::current().record("spec_ai.dataflow.truncated", "true");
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
                let reason = if rejection_msg.contains("RETRY_LOOP_STOPPED") {
                    "retry_loop_stopped"
                } else {
                    "pre_call_validation"
                };
                spec_ai_otel::instrument::record_counter(
                    "agent.tool.retry_guard_blocked",
                    1,
                    &[
                        spec_ai_otel::KeyValue::new("tool", tool_name.clone()),
                        spec_ai_otel::KeyValue::new("reason", reason),
                    ],
                );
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
                spec_ai_otel::instrument::record_counter("agent.tool.file_read_dedup", 1, &[]);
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
                        state
                            .retry_guard
                            .record_success(tool_name, resolved_args.as_ref());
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
    const MAX_TOOL_USE_RETRIES: usize = 2;

    #[cfg(feature = "openai")]
    const TOOL_USE_FAILED_NUDGE: &'static str = "\n\nTOOL_VALIDATION_ERROR: The provider rejected \
        your tool call (tool_use_failed). No tools from that response were executed. Use only the \
        exact function names and argument schemas in request.tools, and ensure tool arguments are \
        valid, properly escaped JSON (for large edits, prefer file_write instead of a large \
        file_edit payload). Do not invent tools, namespaces, or dotted method names. Correct the \
        call and continue the user's task.";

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

    async fn generate_interactive_response(
        &self,
        run_id: &str,
        prompt: &str,
        attachments: &[ImageAttachment],
        config: &GenerationConfig,
    ) -> Result<crate::agent::model::ModelResponse> {
        if self.event_sender.is_none() {
            return self
                .provider
                .generate_with_attachments(prompt, attachments, config)
                .await;
        }
        self.emit_event(RunEvent::MessageStarted {
            run_id: run_id.into(),
        });
        let (tx, mut rx) = mpsc::channel(32);
        let generation = self
            .provider
            .generate_with_deltas(prompt, attachments, config, tx);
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
                        spec_ai_otel::instrument::record_counter(
                            "agent.llm.tool_use_failed_retry",
                            1,
                            &[spec_ai_otel::KeyValue::new("path", "streaming")],
                        );
                        warn!(
                            retry = tool_validation_retries,
                            max_retries = Self::MAX_TOOL_USE_RETRIES,
                            error = %error,
                            "Provider returned tool_use_failed starting stream; retrying with format-repair nudge"
                        );
                        prompt.push_str(Self::TOOL_USE_FAILED_NUDGE);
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
    fn rejects_empty_missing_or_whitespace_rg_pattern_unless_files_mode_is_set() {
        let msg = RetryLoopGuard::validate_before_call("rg", &json!({}))
            .expect("missing pattern without files=true must be rejected");
        assert!(
            !msg.contains("glob"),
            "must not reference unregistered glob tool: {msg}"
        );
        assert!(
            msg.contains("files: true"),
            "should advertise files: true mode: {msg}"
        );
        assert!(msg.contains("file_read"), "should mention file_read: {msg}");

        assert!(RetryLoopGuard::validate_before_call("rg", &json!({"pattern": ""})).is_some());
        assert!(
            RetryLoopGuard::validate_before_call("rg", &json!({"pattern": "   \t\n"})).is_some()
        );
        assert!(RetryLoopGuard::validate_before_call("rg", &json!({"pattern": null})).is_some());
        assert!(
            RetryLoopGuard::validate_before_call("rg", &json!({"files": true})).is_none(),
            "files: true must allow omitted pattern"
        );
        assert!(
            RetryLoopGuard::validate_before_call(
                "rg",
                &json!({"files": true, "pattern": "", "type": "rust"})
            )
            .is_none(),
            "files: true must allow empty pattern"
        );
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
        guard.record_success("file_write", &json!({"path": "src/lib.rs"}));
        assert!(guard.check_blocked("file_edit", &edit_args).is_none());
    }

    #[test]
    fn multi_variant_empty_rg_patterns_hit_retry_loop_stopped_on_second_attempt() {
        let mut guard = RetryLoopGuard::default();
        let first_empty = json!({"path": "repo", "pattern": "", "type": null});

        let first_msg = guard
            .check_blocked("rg", &first_empty)
            .or_else(|| RetryLoopGuard::validate_before_call("rg", &first_empty))
            .expect("first empty pattern should be rejected");
        assert!(
            first_msg.contains("rg rejected before execution") && !first_msg.contains("glob"),
            "attempt 1: {first_msg}"
        );
        let warn = guard.record_failure("rg", &first_empty);
        assert!(
            warn.as_deref()
                .is_some_and(|w| w.contains("RETRY_LOOP_WARNING")),
            "expected immediate 1-strike warning on empty pattern, got: {warn:?}"
        );

        // Toggling sibling fields (`fixed_strings`, `type`, `max_count`, `path`) while keeping
        // `pattern: ""` must immediately hit RETRY_LOOP_STOPPED on attempt 2.
        let variants = [
            json!({"path": "repo", "pattern": "", "fixed_strings": true}),
            json!({"path": "repo", "pattern": "", "type": "rust", "max_count": 1000}),
            json!({"path": "repo/src/policy.rs", "pattern": "   ", "type": "rust"}),
            json!({}),
        ];
        for (idx, variant) in variants.iter().enumerate() {
            let blocked = guard
                .check_blocked("rg", variant)
                .or_else(|| RetryLoopGuard::validate_before_call("rg", variant))
                .expect("mutated empty-pattern variant must be blocked");
            assert!(
                blocked.contains("RETRY_LOOP_STOPPED")
                    && blocked.contains("files: true")
                    && !blocked.contains("glob"),
                "variant {idx} should hit RETRY_LOOP_STOPPED without mentioning glob, got: {blocked}"
            );
        }

        // Switching to `files: true` or providing a real `pattern` succeeds immediately.
        assert!(
            guard
                .check_blocked(
                    "rg",
                    &json!({"path": "repo", "files": true, "type": "rust"})
                )
                .is_none()
        );
        assert!(
            guard
                .check_blocked("rg", &json!({"path": "repo", "pattern": "PolicyEngine"}))
                .is_none()
        );
    }

    #[test]
    fn multi_variant_empty_search_queries_hit_retry_loop_stopped_on_second_attempt() {
        let mut guard = RetryLoopGuard::default();
        let first = json!({"query": "", "root": "crates/spec-ai-core"});
        let msg = guard
            .check_blocked("search", &first)
            .or_else(|| RetryLoopGuard::validate_before_call("search", &first))
            .expect("empty search query must be rejected");
        assert!(msg.contains("search rejected before execution") && !msg.contains("glob"));
        assert!(guard.record_failure("search", &first).is_some());

        let mutated = json!({"query": "  ", "root": "crates/spec-ai-cli", "regex": true});
        let blocked = guard
            .check_blocked("search", &mutated)
            .expect("2nd empty search query with mutated root/flags must be blocked");
        assert!(blocked.contains("RETRY_LOOP_STOPPED") && !blocked.contains("glob"));
    }

    #[test]
    fn retry_loop_guard_blocks_repeated_identical_search_before_max_repeated_tool_calls() {
        // With max_repeated_tool_calls = 3 (as in spec-ai.config.toml), the 3rd identical
        // search call must be intercepted with a recoverable nudge before a 4th call could
        // trip max_repeated_tool_calls.
        let mut guard = RetryLoopGuard::with_max_repeated_tool_calls(3);
        let args = json!({"query": "RetryLoopGuard", "root": "crates/spec-ai-core"});
        let args_reordered = json!({"root": "crates/spec-ai-core", "query": "RetryLoopGuard"});

        assert!(guard.check_blocked("search", &args).is_none());
        guard.record_success("search", &args);
        assert!(guard.check_blocked("search", &args).is_none());
        guard.record_success("search", &args_reordered);

        let blocked = guard
            .check_blocked("search", &args)
            .expect("3rd identical search call should be intercepted");
        assert!(
            blocked.contains("RETRY_LOOP_STOPPED")
                && blocked.contains("rg")
                && blocked.contains("file_read")
                && blocked.contains("editing"),
            "expected actionable search nudge, got: {blocked}"
        );

        // With a tighter max_repeated_tool_calls = 2, the 2nd identical search call must
        // be intercepted so the model receives the nudge before the fatal limit fires.
        let mut tight_guard = RetryLoopGuard::with_max_repeated_tool_calls(2);
        assert!(tight_guard.check_blocked("search", &args).is_none());
        tight_guard.record_success("search", &args);
        let tight_blocked = tight_guard
            .check_blocked("search", &args)
            .expect("2nd identical search should be intercepted when max_repeated_tool_calls=2");
        assert!(tight_blocked.contains("RETRY_LOOP_STOPPED"));

        // An intervening file mutation resets search repeat tracking.
        guard.record_success("file_edit", &json!({"path": "src/lib.rs"}));
        assert!(guard.check_blocked("search", &args).is_none());
    }

    #[test]
    fn retry_loop_guard_blocks_repeated_failed_search_and_rejects_empty_query() {
        assert!(RetryLoopGuard::validate_before_call("search", &json!({})).is_some());
        assert!(RetryLoopGuard::validate_before_call("search", &json!({"query": ""})).is_some());
        assert!(
            RetryLoopGuard::validate_before_call("search", &json!({"query": "  \t\n"})).is_some()
        );
        assert!(
            RetryLoopGuard::validate_before_call("search", &json!({"query": "fn main"})).is_none()
        );

        let mut guard = RetryLoopGuard::default();
        let bad_regex = json!({"query": "[unclosed", "regex": true});

        assert!(guard.check_blocked("search", &bad_regex).is_none());
        assert!(guard.record_failure("search", &bad_regex).is_none());
        assert!(guard.check_blocked("search", &bad_regex).is_none());

        let warning = guard
            .record_failure("search", &bad_regex)
            .expect("2nd failed search should emit warning");
        assert!(warning.contains("RETRY_LOOP_WARNING"));

        let blocked = guard
            .check_blocked("search", &bad_regex)
            .expect("3rd failed search should be blocked");
        assert!(
            blocked.contains("RETRY_LOOP_STOPPED")
                && blocked.contains("rg")
                && blocked.contains("file_read"),
            "expected actionable search block message, got: {blocked}"
        );
    }

    #[test]
    fn retry_loop_guard_allows_distinct_search_queries() {
        let mut guard = RetryLoopGuard::with_max_repeated_tool_calls(3);
        let queries = [
            json!({"query": "RetryLoopGuard"}),
            json!({"query": "max_repeated_tool_calls"}),
            json!({"query": "RetryLoopGuard", "root": "crates/spec-ai-core"}),
            json!({"query": "RetryLoopGuard", "root": "crates/spec-ai-cli"}),
            json!({"query": "RetryLoopGuard", "file_extensions": ["rs"]}),
        ];

        for query in &queries {
            assert!(
                guard.check_blocked("search", query).is_none(),
                "distinct query should not be blocked: {query}"
            );
            guard.record_success("search", query);
        }

        // A second call to one of the earlier distinct queries is still allowed (count 1 -> 2),
        // while a different query remains unblocked.
        assert!(guard.check_blocked("search", &queries[0]).is_none());
        assert!(guard.check_blocked("search", &queries[1]).is_none());
    }

    struct MultiToolBatchProvider {
        calls: std::sync::atomic::AtomicUsize,
        captured_prompts: std::sync::Mutex<Vec<String>>,
        batch: Vec<ToolCall>,
    }

    #[async_trait::async_trait]
    impl ModelProvider for MultiToolBatchProvider {
        async fn generate(
            &self,
            prompt: &str,
            _config: &GenerationConfig,
        ) -> Result<crate::agent::model::ModelResponse> {
            self.captured_prompts
                .lock()
                .unwrap()
                .push(prompt.to_string());
            let step = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if step == 0 {
                Ok(crate::agent::model::ModelResponse {
                    content: String::new(),
                    model: "batch-test".to_string(),
                    usage: None,
                    reasoning: None,
                    finish_reason: Some("tool_calls".to_string()),
                    tool_calls: Some(self.batch.clone()),
                })
            } else {
                Ok(crate::agent::model::ModelResponse {
                    content: "All batched reads processed.".to_string(),
                    model: "batch-test".to_string(),
                    usage: None,
                    reasoning: None,
                    finish_reason: Some("stop".to_string()),
                    tool_calls: None,
                })
            }
        }

        async fn stream(
            &self,
            _prompt: &str,
            _config: &GenerationConfig,
        ) -> Result<Pin<Box<dyn Stream<Item = Result<ModelStreamItem>> + Send>>> {
            anyhow::bail!("not used")
        }

        fn metadata(&self) -> crate::agent::model::ProviderMetadata {
            crate::agent::model::ProviderMetadata {
                name: "batch-test".to_string(),
                supported_models: vec!["batch-test".to_string()],
                supports_streaming: false,
            }
        }

        fn kind(&self) -> crate::agent::model::ProviderKind {
            crate::agent::model::ProviderKind::Mock
        }
    }

    #[tokio::test]
    async fn multi_tool_call_turn_executes_all_calls_and_preserves_transcript_order() {
        let dir = tempfile::tempdir().unwrap();
        let file_a = dir.path().join("alpha.txt");
        let file_b = dir.path().join("beta.txt");
        let missing = dir.path().join("missing.txt");
        std::fs::write(&file_a, "ALPHA_CONTENT_123").unwrap();
        std::fs::write(&file_b, "BETA_CONTENT_456").unwrap();

        let batch = vec![
            ToolCall {
                id: "call_1".to_string(),
                function_name: "file_read".to_string(),
                arguments: json!({"path": file_a.to_string_lossy()}),
            },
            ToolCall {
                id: "call_2".to_string(),
                function_name: "file_read".to_string(),
                arguments: json!({"path": file_b.to_string_lossy()}),
            },
            ToolCall {
                id: "call_3".to_string(),
                function_name: "file_read".to_string(),
                arguments: json!({"path": missing.to_string_lossy()}),
            },
        ];

        let provider = Arc::new(MultiToolBatchProvider {
            calls: std::sync::atomic::AtomicUsize::new(0),
            captured_prompts: std::sync::Mutex::new(Vec::new()),
            batch,
        });
        let db_path = dir.path().join("batch.duckdb");
        let persistence = Persistence::new(&db_path).unwrap();
        let registry = Arc::new(ToolRegistry::with_builtin_tools_options(
            None,
            None,
            None,
            Vec::new(),
            crate::tools::BuiltinToolsOptions { interactive: false },
        ));
        let mut policy_engine = PolicyEngine::new();
        policy_engine.add_rule(crate::policy::PolicyRule {
            agent: "*".to_string(),
            action: "tool_call".to_string(),
            resource: "*".to_string(),
            effect: crate::policy::PolicyEffect::Allow,
        });
        let mut agent = AgentCore::new(
            AgentProfile {
                enable_graph: false,
                graph_memory: false,
                auto_graph: false,
                graph_steering: false,
                ..AgentProfile::default()
            },
            provider.clone(),
            None,
            persistence,
            "multi-tool-batch-session".to_string(),
            None,
            registry,
            Arc::new(policy_engine),
            false,
            Vec::new(),
        );
        agent.set_working_dir(Some(dir.path().to_path_buf()));
        agent.set_approval_override(Some(ApprovalMode::AllowAll));

        let output = agent
            .run_step("Read alpha, beta, and missing")
            .await
            .unwrap();

        assert_eq!(output.response, "All batched reads processed.");
        assert_eq!(
            provider.calls.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "all 3 tool calls should complete in a single round-trip before the final turn"
        );
        assert_eq!(output.tool_invocations.len(), 3);
        assert!(output.tool_invocations[0].success);
        assert!(output.tool_invocations[1].success);
        assert!(!output.tool_invocations[2].success);

        let prompts = provider.captured_prompts.lock().unwrap();
        assert_eq!(prompts.len(), 2);
        let second_prompt = &prompts[1];
        let pos_call_1 = second_prompt
            .find("TOOL_CALL call_1: file_read")
            .expect("call_1 missing from transcript");
        let pos_alpha = second_prompt
            .find("ALPHA_CONTENT_123")
            .expect("alpha content missing from transcript");
        let pos_call_2 = second_prompt
            .find("TOOL_CALL call_2: file_read")
            .expect("call_2 missing from transcript");
        let pos_beta = second_prompt
            .find("BETA_CONTENT_456")
            .expect("beta content missing from transcript");
        let pos_call_3 = second_prompt
            .find("TOOL_CALL call_3: file_read")
            .expect("call_3 missing from transcript");
        let pos_err_3 = second_prompt[pos_call_3..]
            .find("TOOL_ERROR:")
            .expect("call_3 error missing from transcript")
            + pos_call_3;

        assert!(
            pos_call_1 < pos_alpha
                && pos_alpha < pos_call_2
                && pos_call_2 < pos_beta
                && pos_beta < pos_call_3
                && pos_call_3 < pos_err_3,
            "batched tool calls and results must remain strictly ordered in transcript:\n{second_prompt}"
        );
    }
}
