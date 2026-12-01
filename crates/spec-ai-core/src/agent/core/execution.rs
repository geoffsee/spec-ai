use super::*;
use tracing::Instrument;

impl AgentCore {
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
        self.emit_event(RunEvent::RunStarted {
            run_id: run_id.to_string(),
            instruction: input.to_string(),
        });
        let total_timer = Instant::now();
        let safety = self.start_safety_budget();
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
        let mut final_response: String;
        let mut finish_reason: Option<String>;
        let mut auto_response: Option<String> = None;
        let mut reasoning: Option<String> = None;
        let mut reasoning_summary: Option<String> = None;
        let mut approval_denied = false;
        #[cfg(feature = "openai")]
        let mut tool_validation_retries = 0;

        // Attempt to auto-satisfy simple goals before invoking the model
        if let Some(goal) = goal_context.as_mut() {
            if goal.requires_tool {
                if let Some((tool_name, tool_args)) =
                    Self::infer_goal_tool_action(goal.text.as_str())
                {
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
                                if let Err(err) =
                                    self.update_goal_status(goal, "completed", true, None)
                                {
                                    warn!("Failed to update goal status: {}", err);
                                } else {
                                    goal.satisfied = true;
                                }
                            }
                            auto_response = Some(Self::format_auto_tool_response(
                                &tool_name,
                                invocation.output.as_deref(),
                            ));
                            tool_invocations.push(invocation);
                        }
                        Err(err) => {
                            if let Some(hit) = safety.limit_hit() {
                                safety_stop = Some(hit);
                            } else {
                                cortex_outcome.tool_errors += 1;
                                warn!("Auto tool execution '{}' failed: {}", tool_name, err);
                            }
                        }
                    }
                }
            }
        }

        let skip_model = goal_context
            .as_ref()
            .map(|goal| goal.requires_tool && goal.satisfied && auto_response.is_some())
            .unwrap_or(false);

        // Fast-model routing (when enabled) happens only if we still need a model response
        let mut fast_model_final: Option<(String, f32)> = None;
        let mut accumulated_usage: Option<TokenUsage> = None;

        if safety_stop.is_none() && !skip_model {
            if let Some(task_type) = self.detect_task_type(input) {
                let complexity = self.estimate_task_complexity(input);
                if self.should_use_fast_model(&task_type, complexity) {
                    let fast_timer = Instant::now();
                    let fast_result = self.fast_reasoning(&safety, &task_type, input).await;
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
                                if let Some(acc) = accumulated_usage.as_mut() {
                                    acc.add(&u);
                                } else {
                                    accumulated_usage = Some(u);
                                }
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
                        }
                        Err(err) => {
                            if let Some(hit) = safety.limit_hit() {
                                safety_stop = Some(hit);
                            } else {
                                cortex_outcome.provider_error = true;
                                cortex_outcome.fast_escalated = true;
                                warn!("Fast reasoning failed for task {}: {}", task_type, err);
                            }
                        }
                    }
                }
            }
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
            loop {
                if let Err(hit) = safety.record_loop_iteration() {
                    final_response = RunSafetyBudget::safety_response(&hit);
                    finish_reason = Some(hit.finish_reason());
                    break;
                }

                if let Some(runtime) = &self.job_runtime {
                    let failures = runtime.take_unreported_failures(&self.session_id);
                    if !failures.is_empty() {
                        prompt.push_str(&format!(
                            "\n\nJOB_FAILURE: Background jobs you started have failed. Diagnose and fix the cause, then continue the user's task.\n{}",
                            runtime.describe_failures(&self.session_id, &failures)
                        ));
                    }
                }

                // Generate response using model
                let generation_config =
                    safety.clamp_generation_config(&self.build_generation_config());
                if let Err(hit) = safety.record_model_call(&prompt) {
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
                let response_result = self
                    .generate_interactive_response(run_id, &prompt, attachments, &generation_config)
                    .instrument(infer_span)
                    .await;
                self.log_timing("run_step.main_model_call", model_timer);
                match &response_result {
                    Ok(response) => {
                        if let Some(u) = &response.usage {
                            crate::agent::telemetry::record_llm_tokens(
                                self.provider.kind().as_str(),
                                u.prompt_tokens as u64,
                                u.completion_tokens as u64,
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
                    }
                    Err(_) => {
                        crate::agent::telemetry::record_llm_error(
                            self.provider.kind().as_str(),
                            "request",
                        );
                    }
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
                        if tool_validation_retries < 2 && Self::is_tool_validation_error(&error) {
                            tool_validation_retries += 1;
                            // Never parse or execute the provider's failed_generation.
                            // A fresh call uses the same approval and safety checks.
                            prompt.push_str(
                                "\n\nTOOL_VALIDATION_ERROR: The provider rejected your tool call. \
                                 No tools from that response were executed. Use only the exact \
                                 function names and argument schemas in request.tools. Do not \
                                 invent tools, namespaces, or dotted method names. Correct the \
                                 call and continue the user's task.",
                            );
                            continue;
                        }
                        cortex_outcome.provider_error = true;
                        cortex_outcome.tool_successes +=
                            tool_invocations.iter().filter(|t| t.success).count();
                        cortex_outcome.tool_errors +=
                            tool_invocations.iter().filter(|t| !t.success).count();
                        cortex_outcome.safety_stop = safety.limit_hit().is_some();
                        self.finish_cortex_turn(cortex_outcome, "main").await;
                        return Err(error).context("Failed to generate response from model");
                    }
                };

                // Accumulate usage
                if let Some(u) = response.usage {
                    if let Err(hit) = safety.record_token_usage(&u) {
                        final_response = RunSafetyBudget::safety_response(&hit);
                        finish_reason = Some(hit.finish_reason());
                        break;
                    }
                    if let Some(acc) = accumulated_usage.as_mut() {
                        acc.add(&u);
                    } else {
                        accumulated_usage = Some(u);
                    }
                }

                finish_reason = response.finish_reason.clone();
                final_response = response.content.clone();
                reasoning = response.reasoning.clone();

                // Summarize reasoning if present
                if let Some(ref reasoning_text) = reasoning {
                    let (summary, summary_usage) =
                        self.summarize_reasoning(&safety, reasoning_text).await;
                    reasoning_summary = summary;
                    if let Some(hit) = safety.limit_hit() {
                        final_response = RunSafetyBudget::safety_response(&hit);
                        finish_reason = Some(hit.finish_reason());
                        break;
                    }
                    // Accumulate summary usage
                    if let Some(u) = summary_usage {
                        if let Err(hit) = safety.record_token_usage(&u) {
                            final_response = RunSafetyBudget::safety_response(&hit);
                            finish_reason = Some(hit.finish_reason());
                            break;
                        }
                        if let Some(acc) = accumulated_usage.as_mut() {
                            acc.add(&u);
                        } else {
                            accumulated_usage = Some(u);
                        }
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
                    let goal_needs_tool = goal_context
                        .as_ref()
                        .is_some_and(|g| g.requires_tool && !g.satisfied && !approval_denied);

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
                    // Process all tool calls from SDK response
                    for tool_call in sdk_tool_calls {
                        let tool_name = &tool_call.function_name;
                        let tool_args = &tool_call.arguments;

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
                        prompt.push_str(&format!(
                            "\n\nTOOL_CALL {}: {} arguments {}",
                            tool_call.id, tool_name, tool_args
                        ));
                        match exec_result {
                            Ok(result) => {
                                let invocation = ToolInvocation::from_result(
                                    tool_name,
                                    tool_args.clone(),
                                    &result,
                                );
                                let tool_output = invocation.output.clone().unwrap_or_default();
                                let was_success = invocation.success;
                                let error_message = invocation
                                    .error
                                    .clone()
                                    .unwrap_or_else(|| "Tool execution failed".to_string());
                                approval_denied |= error_message
                                    .starts_with(&format!("Tool '{tool_name}' was denied:"));
                                tool_invocations.push(invocation);
                                if let Err(hit) = safety.record_tool_output(&result.output) {
                                    final_response = RunSafetyBudget::safety_response(&hit);
                                    finish_reason = Some(hit.finish_reason());
                                    safety_stop = Some(hit);
                                    break;
                                }

                                if let Some(goal) = goal_context.as_mut() {
                                    if let Err(err) = self.record_goal_tool_result(
                                        goal, tool_name, tool_args, &result,
                                    ) {
                                        warn!("Failed to record goal progress: {}", err);
                                    }
                                    if result.success && goal.requires_tool && !goal.satisfied {
                                        let required_tools =
                                            Self::required_safe_tools_for_text(&goal.text);
                                        let all_required_tools_satisfied = required_tools
                                            .is_empty()
                                            || required_tools.iter().all(|required_tool| {
                                                tool_invocations.iter().any(|invocation| {
                                                    invocation.name == *required_tool
                                                        && invocation.success
                                                })
                                            });

                                        if let Err(err) = self.update_goal_status(
                                            goal,
                                            "in_progress",
                                            all_required_tools_satisfied,
                                            None,
                                        ) {
                                            warn!("Failed to update goal status: {}", err);
                                        }
                                    }
                                }

                                if was_success {
                                    // Add tool result to prompt for next iteration
                                    prompt.push_str(&format!(
                                        "\n\nTOOL_RESULT from {}:\n{}\n\nBased on this result, please continue.",
                                        tool_name, tool_output
                                    ));
                                    if let Some(goal) = goal_context.as_ref() {
                                        let pending_tools: Vec<&str> =
                                            Self::required_safe_tools_for_text(&goal.text)
                                                .into_iter()
                                                .filter(|required_tool| {
                                                    !tool_invocations.iter().any(|invocation| {
                                                        invocation.name == *required_tool
                                                            && invocation.success
                                                    })
                                                })
                                                .collect();
                                        if !pending_tools.is_empty() {
                                            prompt.push_str(&format!(
                                                "\n\nREQUIRED_TOOLS_PENDING: {}. Please call the pending tool(s) before finalizing.",
                                                pending_tools.join(", ")
                                            ));
                                        }
                                    }
                                } else {
                                    let continuation = if matches!(
                                        tool_name.as_str(),
                                        "start_process" | "spawn_agent"
                                    ) && !approval_denied
                                    {
                                        "Diagnose and fix the cause before retrying, then continue the task. Do not resubmit the same job unchanged."
                                    } else {
                                        "Please continue without this tool."
                                    };
                                    prompt.push_str(&format!(
                                        "\n\nTOOL_ERROR: {}\n\n{}",
                                        error_message, continuation
                                    ));
                                    if approval_denied {
                                        prompt.push_str("\nThe required action was denied. Do not repeat or bypass it. Explain the blocker instead of claiming completion.");
                                    }
                                }
                            }
                            Err(e) => {
                                if let Some(hit) = safety.limit_hit() {
                                    final_response = RunSafetyBudget::safety_response(&hit);
                                    finish_reason = Some(hit.finish_reason());
                                    safety_stop = Some(hit);
                                    break;
                                }
                                let error_msg =
                                    format!("Error executing tool '{}': {}", tool_name, e);
                                warn!("{}", error_msg);
                                prompt.push_str(&format!(
                                    "\n\nTOOL_ERROR: {}\n\nPlease continue without this tool.",
                                    error_msg
                                ));
                                tool_invocations.push(ToolInvocation {
                                    name: tool_name.clone(),
                                    arguments: tool_args.clone(),
                                    success: false,
                                    output: None,
                                    error: Some(error_msg),
                                });
                            }
                        }
                    }

                    if safety_stop.is_some() {
                        break;
                    }

                    if goal_context.as_ref().is_some_and(|goal| {
                        goal.requires_tool
                            && goal.satisfied
                            && !Self::required_safe_tools_for_text(&goal.text).is_empty()
                    }) {
                        if final_response.trim().is_empty() {
                            if let Some(invocation) =
                                tool_invocations.iter().rev().find(|invocation| {
                                    invocation.success && invocation.output.is_some()
                                })
                            {
                                final_response = Self::format_auto_tool_response(
                                    &invocation.name,
                                    invocation.output.as_deref(),
                                );
                                finish_reason = Some("tool_completed".to_string());
                            }
                        }
                        break;
                    }

                    // Continue loop to process tool results
                    continue;
                }

                if let Some(goal) = goal_context.as_ref() {
                    if goal.requires_tool && !goal.satisfied && !approval_denied {
                        prompt.push_str(
                            "\n\nGOAL_STATUS: pending. The user request requires executing an allowed tool. Please call an appropriate tool.",
                        );
                        continue;
                    }
                }

                // No tool calls found or response includes final answer, break
                break;
            }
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

        if let Some(goal) = goal_context.as_mut() {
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
            }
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

    #[cfg(feature = "openai")]
    fn is_tool_validation_error(error: &anyhow::Error) -> bool {
        use async_openai::error::OpenAIError;
        matches!(
            error.downcast_ref::<OpenAIError>(),
            Some(OpenAIError::ApiError(response))
                if response.status_code.as_u16() == 400
                    && response.api_error.code.as_deref() == Some("tool_use_failed")
                    && response.api_error.message.to_ascii_lowercase()
                        .contains("tool call validation failed")
        )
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
        let prompt = self.build_prompt(input, &recalled_messages).await?;

        // Step 3: Start streaming from the provider. Do this before mutating
        // conversation state so callers can safely fall back to non-streaming
        // generation if the provider cannot start a stream.
        let generation_config = safety.clamp_generation_config(&self.build_generation_config());
        if let Err(hit) = safety.record_model_call(&prompt) {
            let user_message_id = self
                .store_message_with_embedding(MessageRole::User, input, None, embedding.as_deref())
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

        let stream = match self
            .provider
            .stream_with_attachments(&prompt, attachments, &generation_config)
            .await
        {
            Ok(stream) => stream,
            Err(error) => {
                self.finish_cortex_turn(
                    cortex::TurnOutcome {
                        provider_error: true,
                        ..Default::default()
                    },
                    "main",
                )
                .await;
                return Err(error).context("Failed to start streaming response from model");
            }
        };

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
        let run_id = format!("run-{}", Utc::now().timestamp_micros());
        let finalize_timer = Instant::now();
        let safety = self
            .streaming_safety
            .take()
            .unwrap_or_else(|| self.start_safety_budget());
        let mut accumulated_usage = token_usage;
        let mut effective_content = content.to_string();
        let mut effective_finish_reason = finish_reason;

        if let Some(usage) = &accumulated_usage {
            crate::agent::telemetry::record_llm_tokens(
                self.provider.kind().as_str(),
                usage.prompt_tokens as u64,
                usage.completion_tokens as u64,
            );
            if let Err(hit) = safety.record_token_usage(usage) {
                effective_content = RunSafetyBudget::safety_response(&hit);
                effective_finish_reason = Some(hit.finish_reason());
            }
        }

        // Parse reasoning if present in the final content
        let (reasoning, mut final_content) = parse_thinking_tokens(&effective_content);
        let mut reasoning_summary = None;

        if let Some(reasoning_text) = &reasoning {
            let (summary, summary_usage) = self.summarize_reasoning(&safety, reasoning_text).await;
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
            }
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

        Ok(AgentOutput {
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
        })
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
