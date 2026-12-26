use super::*;

impl AgentCore {
    fn approval_mode_for_tool(&self, tool_name: &str) -> ApprovalMode {
        self.approval_override
            .unwrap_or_else(|| self.approval_config.mode_for_tool(tool_name))
    }

    async fn is_tool_available(&self, tool_name: &str) -> bool {
        self.tool_registry.has(tool_name) && self.is_tool_allowed(tool_name).await
    }

    /// Whether at least one registered tool is callable under the agent
    /// profile (`allowed_tools`/`denied_tools`) and the policy engine.
    pub(super) async fn has_callable_tool(&self) -> bool {
        for tool_name in self.tool_registry.list() {
            if self.is_tool_allowed(&tool_name).await {
                return true;
            }
        }
        false
    }

    #[spec_ai_otel::dataflow_span(
        name = "agent.tool.authorize",
        kind = "internal",
        flow = "boundary",
        parent = "agent.model_loop",
        edges = ["feedforward:policy.check"],
        reads = ["tool_registry", "tool_permission_cache", "policy_set"],
        writes = ["tool_permission_cache"],
        state = "authorizing_tool",
        trigger = "tool_call_requested"
    )]
    async fn authorize_tool_call(
        &self,
        run_id: &str,
        tool_name: &str,
        args: &Value,
        safety: Option<&RunSafetyBudget>,
    ) -> Result<ToolApproval> {
        if !self.tool_registry.has(tool_name) {
            let reason = format!("Tool '{}' is not registered", tool_name);
            return Ok(self.deny_without_prompt(run_id, tool_name, args, reason));
        }

        // Checked before policy and approval so plan mode never prompts.
        if let Err(reason) = self.tool_registry.check_plan_mode(tool_name, args) {
            return Ok(self.deny_without_prompt(run_id, tool_name, args, reason));
        }

        if !self.is_tool_allowed(tool_name).await {
            let reason = format!(
                "Tool '{}' is disabled by agent allowed_tools/denied_tools or policy",
                tool_name
            );
            return Ok(self.deny_without_prompt(run_id, tool_name, args, reason));
        }

        let mode = self.approval_mode_for_tool(tool_name);
        self.emit_event(RunEvent::ApprovalRequested {
            run_id: run_id.to_string(),
            tool_name: tool_name.to_string(),
            arguments: args.clone(),
            mode: mode.as_str().to_string(),
        });

        let approval = match mode {
            ApprovalMode::Allow | ApprovalMode::AllowAll => ToolApproval {
                approved: true,
                reason: "approved by approval configuration".to_string(),
                mode,
            },
            ApprovalMode::Deny => ToolApproval {
                approved: false,
                reason: "denied by approval configuration".to_string(),
                mode,
            },
            ApprovalMode::Ask => {
                let approved = self.prompt_for_tool_permission(tool_name, args).await?;
                ToolApproval {
                    approved,
                    reason: if approved {
                        "approved by user".to_string()
                    } else {
                        "denied by user or non-interactive approval prompt".to_string()
                    },
                    mode,
                }
            },
            ApprovalMode::Auto => self.auto_approve_tool_call(tool_name, args, safety).await?,
        };

        self.emit_approval_decision(run_id, tool_name, args, &approval);
        Ok(approval)
    }

    fn deny_without_prompt(
        &self,
        run_id: &str,
        tool_name: &str,
        args: &Value,
        reason: String,
    ) -> ToolApproval {
        let approval = ToolApproval {
            approved: false,
            reason,
            mode: ApprovalMode::Deny,
        };
        self.emit_event(RunEvent::ApprovalRequested {
            run_id: run_id.to_string(),
            tool_name: tool_name.to_string(),
            arguments: args.clone(),
            mode: approval.mode.as_str().to_string(),
        });
        self.emit_approval_decision(run_id, tool_name, args, &approval);
        approval
    }

    fn emit_approval_decision(
        &self,
        run_id: &str,
        tool_name: &str,
        args: &Value,
        approval: &ToolApproval,
    ) {
        let _ = args;
        tracing::info_span!("agent.tool.approval", %run_id, %tool_name, approved = approval.approved, mode = approval.mode.as_str()).in_scope(|| {});
        // A19: approval decisions (mode + outcome; security audit trail).
        crate::agent::telemetry::record_tool_approval(approval.mode.as_str(), approval.approved);
        self.emit_event(RunEvent::ApprovalDecision {
            run_id: run_id.to_string(),
            tool_name: tool_name.to_string(),
            approved: approval.approved,
            reason: approval.reason.clone(),
            mode: approval.mode.as_str().to_string(),
        });
    }

    pub(super) async fn auto_approve_tool_call(
        &self,
        tool_name: &str,
        args: &Value,
        safety: Option<&RunSafetyBudget>,
    ) -> Result<ToolApproval> {
        let args_json = serde_json::to_string(args).unwrap_or_else(|_| args.to_string());
        let description = self
            .tool_registry
            .get(tool_name)
            .map(|tool| tool.description().to_string())
            .unwrap_or_default();
        let prompt = format!(
            "Decide whether to approve this tool call. Return only strict JSON with fields approve (boolean) and reason (string). Do not call any tools.\n\nTool: {}\nDescription: {}\nArguments: {}",
            tool_name, description, args_json
        );

        if let Some(safety) = safety {
            if let Err(hit) = safety.record_model_call(&prompt) {
                return Ok(ToolApproval {
                    approved: false,
                    reason: hit.message,
                    mode: ApprovalMode::Auto,
                });
            }
        }

        let config = GenerationConfig {
            temperature: Some(0.0),
            max_tokens: Some(128),
            stop_sequences: None,
            top_p: Some(1.0),
            frequency_penalty: None,
            presence_penalty: None,
            effort: self.effort,
        };

        let response = match crate::agent::usage::generate(
            &self.persistence,
            &self.session_id,
            self.current_run_id.as_deref(),
            self.provider.as_ref(),
            crate::persistence::usage::UsagePurpose::AutoApproval,
            &prompt,
            &config,
        )
        .await
        {
            Ok(response) => response,
            Err(err) => {
                return Ok(ToolApproval {
                    approved: false,
                    reason: format!("auto approval model call failed: {}", err),
                    mode: ApprovalMode::Auto,
                });
            },
        };

        if let Some(tool_calls) = response.tool_calls {
            if !tool_calls.is_empty() {
                return Ok(ToolApproval {
                    approved: false,
                    reason: "auto approval denied because the model attempted a tool call"
                        .to_string(),
                    mode: ApprovalMode::Auto,
                });
            }
        }

        let parsed = match serde_json::from_str::<Value>(response.content.trim()) {
            Ok(value) => value,
            Err(err) => {
                return Ok(ToolApproval {
                    approved: false,
                    reason: format!("auto approval returned malformed JSON: {}", err),
                    mode: ApprovalMode::Auto,
                });
            },
        };

        let approved = match parsed.get("approve").and_then(Value::as_bool) {
            Some(value) => value,
            None => {
                return Ok(ToolApproval {
                    approved: false,
                    reason: "auto approval JSON did not include boolean field 'approve'"
                        .to_string(),
                    mode: ApprovalMode::Auto,
                });
            },
        };

        let reason = parsed
            .get("reason")
            .and_then(Value::as_str)
            .filter(|reason| !reason.trim().is_empty())
            .unwrap_or(if approved {
                "auto approval approved"
            } else {
                "auto approval denied"
            })
            .to_string();

        Ok(ToolApproval {
            approved,
            reason,
            mode: ApprovalMode::Auto,
        })
    }

    /// Check if a tool is allowed by the agent profile and policy engine
    pub(super) async fn is_tool_allowed(&self, tool_name: &str) -> bool {
        // Check cache first to avoid repeated permission lookups
        {
            let cache = self.tool_permission_cache.read().await;
            if let Some(&allowed) = cache.get(tool_name) {
                return allowed;
            }
        }

        // First check profile-level permissions (backward compatibility)
        let profile_allowed = self.profile.is_tool_allowed(tool_name);
        debug!(
            "Profile check for tool '{}': allowed={}, allowed_tools={:?}, denied_tools={:?}",
            tool_name, profile_allowed, self.profile.allowed_tools, self.profile.denied_tools
        );
        if !profile_allowed {
            self.tool_permission_cache
                .write()
                .await
                .insert(tool_name.to_string(), false);
            return false;
        }

        // Then check policy engine
        let agent_name = self.agent_name.as_deref().unwrap_or("agent");
        let decision = self.policy_engine.check(agent_name, "tool_call", tool_name);
        debug!(
            "Policy check for tool '{}': decision={:?}",
            tool_name, decision
        );

        let allowed = matches!(decision, PolicyDecision::Allow);
        // A20: policy decision rates by outcome.
        crate::agent::telemetry::record_tool_policy_decision(if allowed {
            "allow"
        } else {
            "deny"
        });
        self.tool_permission_cache
            .write()
            .await
            .insert(tool_name.to_string(), allowed);
        allowed
    }

    /// Prompt user for permission to use a tool
    #[tracing::instrument(name = "agent.tool.ask_user", skip_all, fields(tool_name = %tool_name))]
    async fn prompt_for_tool_permission(&self, tool_name: &str, args: &Value) -> Result<bool> {
        info!("Requesting user permission for tool: {}", tool_name);
        // A39: interactive approval wait vs non-interactive denial.

        // Get the tool to show its description
        let tool_description = self
            .tool_registry
            .get(tool_name)
            .map(|t| t.description().to_string())
            .unwrap_or_else(|| "No description available".to_string());

        if let Some(sender) = &self.approval_sender {
            let (response, decision) = tokio::sync::oneshot::channel();
            if sender
                .send(crate::agent::output::ToolApprovalRequest {
                    tool_name: tool_name.into(),
                    description: tool_description,
                    arguments: args.clone(),
                    cacheable: true,
                    response,
                })
                .is_err()
            {
                return Ok(false);
            }
            return Ok(decision.await.unwrap_or(false));
        }

        if !std::io::stdin().is_terminal() {
            warn!(
                "Denying tool '{}' because approval mode is ask but stdin is not interactive",
                tool_name
            );
            return Ok(false);
        }

        let args_json = serde_json::to_string(args).unwrap_or_else(|_| args.to_string());
        let mut stderr = std::io::stderr();
        writeln!(
            stderr,
            "\nTool approval requested\nTool: {}\nDescription: {}\nArguments: {}\nAllow this tool call? [y/N]",
            tool_name, tool_description, args_json
        )?;
        stderr.flush()?;

        let response = tokio::task::spawn_blocking(|| -> std::io::Result<String> {
            let mut response = String::new();
            std::io::stdin().read_line(&mut response)?;
            Ok(response)
        })
        .await??;
        let allowed = matches!(
            response.trim().to_ascii_lowercase().as_str(),
            "y" | "yes" | "true" | "approve" | "approved"
        );

        info!(
            "User {} tool '{}'",
            if allowed { "allowed" } else { "denied" },
            tool_name
        );

        Ok(allowed)
    }

    /// Add a tool to the allowed list
    async fn add_allowed_tool(&mut self, tool_name: &str) {
        let tools = self.profile.allowed_tools.get_or_insert_with(Vec::new);
        if !tools.contains(&tool_name.to_string()) {
            tools.push(tool_name.to_string());
            info!("Added '{}' to allowed tools list", tool_name);
        }
        // Clear cache to force recheck
        self.tool_permission_cache.write().await.remove(tool_name);
    }

    /// Add a tool to the denied list
    async fn add_denied_tool(&mut self, tool_name: &str) {
        let tools = self.profile.denied_tools.get_or_insert_with(Vec::new);
        if !tools.contains(&tool_name.to_string()) {
            tools.push(tool_name.to_string());
            info!("Added '{}' to denied tools list", tool_name);
        }
        // Clear cache to force recheck
        self.tool_permission_cache.write().await.remove(tool_name);
    }

    /// Execute a tool and log the result
    pub(super) async fn execute_tool(
        &self,
        run_id: &str,
        tool_name: &str,
        args: &Value,
        safety: Option<RunSafetyBudget>,
    ) -> Result<ToolResult> {
        self.execute_tool_key(run_id, tool_name, args, safety, None)
            .await
    }

    pub(super) fn resolve_tool_args_for_working_dir<'a>(
        &self,
        tool_name: &str,
        args: &'a Value,
    ) -> std::borrow::Cow<'a, Value> {
        let Some(cwd) = self.working_dir.as_deref() else {
            return std::borrow::Cow::Borrowed(args);
        };
        let Some(obj) = args.as_object() else {
            return std::borrow::Cow::Borrowed(args);
        };

        let rewrite_key = |key: &str, default_to_cwd: bool, trim_str: bool| -> Option<Value> {
            let new_val =
                compute_rewritten_path_value(cwd, obj.get(key), default_to_cwd, trim_str)?;
            let mut cloned = obj.clone();
            cloned.insert(key.to_string(), Value::String(new_val));
            Some(Value::Object(cloned))
        };

        let updated = match tool_name {
            "file_read" | "file_write" => {
                if obj.contains_key("path") {
                    rewrite_key("path", false, false)
                } else if obj.contains_key("file_path") {
                    rewrite_key("file_path", false, false)
                } else {
                    None
                }
            },
            "file_edit" => rewrite_file_edit_args(cwd, obj),
            "file_extract" => {
                if obj.contains_key("path") {
                    rewrite_key("path", false, true)
                } else if obj.contains_key("file_path") {
                    rewrite_key("file_path", false, true)
                } else {
                    None
                }
            },
            "grep" | "rg" => rewrite_key("path", true, false),
            "search" => rewrite_key("root", true, false),
            "shell" | "bash" => rewrite_key("working_dir", true, false),
            _ => None,
        };

        match updated {
            Some(val) => std::borrow::Cow::Owned(val),
            None => std::borrow::Cow::Borrowed(args),
        }
    }

    pub(super) async fn execute_tool_key(
        &self,
        run_id: &str,
        tool_name: &str,
        raw_args: &Value,
        safety: Option<RunSafetyBudget>,
        invocation: Option<&str>,
    ) -> Result<ToolResult> {
        let resolved_args = self.resolve_tool_args_for_working_dir(tool_name, raw_args);
        let args = resolved_args.as_ref();

        self.emit_event(RunEvent::ToolCall {
            run_id: run_id.to_string(),
            tool_name: tool_name.to_string(),
            arguments: args.clone(),
        });

        let approval = self
            .authorize_tool_call(run_id, tool_name, args, safety.as_ref())
            .await?;
        if !approval.approved {
            let result = ToolResult::failure(format!(
                "Tool '{}' was denied: {}",
                tool_name, approval.reason
            ));
            self.log_tool_result(run_id, tool_name, args, &result)?;
            self.emit_tool_result(run_id, tool_name, &result);
            return Ok(result);
        }

        if let Some(result) = self.apply_directory_instructions(tool_name, args) {
            self.log_tool_result(run_id, tool_name, args, &result)?;
            self.emit_tool_result(run_id, tool_name, &result);
            return Ok(result);
        }

        if let Some(safety) = safety.as_ref() {
            if let Err(hit) = safety.record_tool_call(tool_name, args) {
                return Err(anyhow::anyhow!(hit.message));
            }
        }

        let output_sink = self.event_sender.clone().map(|sender| {
            let run_id = run_id.to_string();
            let tool_name = tool_name.to_string();
            Arc::new(move |stream, chunk: &str| {
                let _ = sender.send(RunEvent::ToolOutput {
                    run_id: run_id.clone(),
                    tool_name: tool_name.clone(),
                    stream,
                    chunk: chunk.to_string(),
                });
            }) as crate::tools::ToolOutputSink
        });

        // Execute the tool (convert execution failures into ToolResult failures)
        let exec_result = self
            .tool_registry
            .execute_with_context(
                tool_name,
                args.clone(),
                ToolExecutionContext {
                    safety,
                    persistence: Some(self.persistence.clone()),
                    effort: self.effort,
                    delegation_depth: 0,
                    run_id: Some(run_id.into()),
                    invocation_key: Some(format!(
                        "{run_id}:{}",
                        invocation.map(str::to_string).unwrap_or_else(|| self
                            .tool_sequence
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                            .to_string())
                    )),
                    output_sink,
                    session_id: Some(self.session_id.clone()),
                    file_root: self.working_dir.as_ref().map(|cwd| {
                        self.persistence
                            .project_root()
                            .map(std::path::Path::to_path_buf)
                            .unwrap_or_else(|| cwd.clone())
                    }),
                },
            )
            .await;
        let result = match exec_result {
            Ok(res) => res,
            Err(err) => ToolResult::failure(err.to_string()),
        };

        self.log_tool_result(run_id, tool_name, args, &result)?;
        self.emit_tool_result(run_id, tool_name, &result);

        Ok(result)
    }

    /// Load AGENTS.md instructions for the directory a tool targets that the
    /// model has not seen in this run. A file change is held back until the
    /// model has seen them and returns a failure carrying the instructions;
    /// all targeted calls wait until the model has received the instructions.
    fn apply_directory_instructions(&self, tool_name: &str, args: &Value) -> Option<ToolResult> {
        let instructions = self.instructions.as_ref()?;
        let (dir, files) = instructions.take_new_for_tool(tool_name, args)?;
        let rendered = crate::instructions::render(&files, &instructions.scope_label(&dir));
        instructions.queue(rendered.clone());
        Some(ToolResult::failure(format!(
            "Tool '{tool_name}' was not run: project instructions apply to {} and had not been loaded yet. Review these instructions, then repeat the call if it still complies.\n\n{rendered}",
            instructions.scope_label(&dir)
        )))
    }

    /// Nested instructions queued by tool calls, for the next model call.
    pub(super) fn take_pending_instructions(&self) -> Option<String> {
        self.instructions.as_ref()?.take_pending()
    }

    pub(super) fn begin_instruction_run(&self) {
        if let Some(instructions) = &self.instructions {
            instructions.begin_run();
        }
    }

    pub(super) fn log_tool_result(
        &self,
        run_id: &str,
        tool_name: &str,
        args: &Value,
        result: &ToolResult,
    ) -> Result<()> {
        let result_json = serde_json::to_value(result)?;

        let error_str = result.error.as_deref();
        self.persistence
            .log_tool(
                &self.session_id,
                self.agent_name.as_deref().unwrap_or("unknown"),
                run_id,
                tool_name,
                args,
                &result_json,
                result.success,
                error_str,
            )
            .context("Failed to log tool execution")?;

        Ok(())
    }

    pub(super) fn emit_tool_result(&self, run_id: &str, tool_name: &str, result: &ToolResult) {
        // A22: tool result success/failure by tool.
        crate::agent::telemetry::record_tool_result(result.success);
        self.emit_event(RunEvent::ToolResult {
            run_id: run_id.to_string(),
            tool_name: tool_name.to_string(),
            success: result.success,
            output: if result.output.trim().is_empty() {
                None
            } else {
                Some(result.output.clone())
            },
            error: result.error.clone(),
        });
    }

    pub(super) fn format_auto_tool_response(tool_name: &str, output: Option<&str>) -> String {
        let sanitized = output.unwrap_or("").trim();
        if sanitized.is_empty() {
            return format!("Executed `{}` successfully.", tool_name);
        }

        if tool_name == "file_read" {
            if let Ok(value) = serde_json::from_str::<Value>(sanitized) {
                let path = value.get("path").and_then(|v| v.as_str()).unwrap_or("file");
                let content = value.get("content").and_then(|v| v.as_str()).unwrap_or("");

                // Truncate very large files for display
                let max_chars = 4000;
                let display_content = if content.len() > max_chars {
                    let mut snippet = content[..max_chars].to_string();
                    snippet.push_str("\n...\n[truncated]");
                    snippet
                } else {
                    content.to_string()
                };

                return format!("Contents of {}:\n{}", path, display_content);
            }
        }

        if tool_name == "search" {
            if let Some(response) = Self::format_search_response(sanitized) {
                return response;
            }
        }

        if tool_name == "shell" || tool_name == "bash" {
            if let Ok(value) = serde_json::from_str::<Value>(sanitized) {
                let std_out = value
                    .get("stdout")
                    .and_then(|v| v.as_str())
                    .unwrap_or(sanitized);
                let command = value.get("command").and_then(|v| v.as_str()).unwrap_or("");
                let stderr = value
                    .get("stderr")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                    .unwrap_or("");
                let mut response = String::new();
                if !command.is_empty() {
                    response.push_str(&format!("Command `{}` output:\n", command));
                }
                response.push_str(std_out.trim_end());
                if !stderr.is_empty() {
                    response.push_str("\n\nstderr:\n");
                    response.push_str(stderr);
                }
                if response.trim().is_empty() {
                    return "Command completed without output.".to_string();
                }
                return response;
            }
        }

        sanitized.to_string()
    }

    fn format_search_response(sanitized: &str) -> Option<String> {
        let value = serde_json::from_str::<Value>(sanitized).ok()?;
        let query = value.get("query").and_then(|v| v.as_str()).unwrap_or("");

        let results = value.get("results").and_then(|v| v.as_array())?;
        if results.is_empty() {
            return Some(if query.is_empty() {
                "Search returned no results.".to_string()
            } else {
                format!("Search for {:?} returned no results.", query)
            });
        }

        let mut lines = Vec::new();
        if query.is_empty() {
            lines.push("Search results:".to_string());
        } else {
            lines.push(format!("Search results for {:?}:", query));
        }

        for entry in results.iter().take(5) {
            let path = entry
                .get("path")
                .and_then(|v| v.as_str())
                .unwrap_or("<unknown>");
            let line = entry.get("line").and_then(|v| v.as_u64()).unwrap_or(0);
            let snippet = entry
                .get("snippet")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .replace('\n', " ");

            lines.push(format!("- {}:{} - {}", path, line, snippet));
        }

        Some(lines.join("\n"))
    }

    pub fn available_skills(&self) -> &[crate::agent::skills::SkillMetadata] {
        &self.available_skills
    }

    /// Load tools from configured MCP servers
    pub async fn load_mcp(&self, config: &spec_ai_config::config::McpConfig) -> Result<()> {
        self.tool_registry.load_mcp_servers(config).await
    }

    /// Get the tool registry
    pub fn tool_registry(&self) -> &ToolRegistry {
        &self.tool_registry
    }

    /// Get the policy engine
    pub fn policy_engine(&self) -> &PolicyEngine {
        &self.policy_engine
    }

    /// Set a new policy engine (useful for reloading policies)
    pub fn set_policy_engine(&mut self, policy_engine: Arc<PolicyEngine>) {
        if let Some(services) = &self.job_services {
            *services.policy.write().unwrap() = policy_engine.clone();
        }
        if let Some(runtime) = &self.job_runtime {
            runtime.replace_policy(&self.session_id, policy_engine.clone());
        }
        self.policy_engine = policy_engine;
        self.tool_permission_cache = Arc::new(RwLock::new(HashMap::new()));
    }

    /// Enable or disable speech-oriented prompting
    pub fn set_speak_responses(&mut self, enabled: bool) {
        #[cfg(target_os = "macos")]
        {
            self.speak_responses = enabled;
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = enabled;
            self.speak_responses = false;
        }
    }

    /// Generate and store an embedding for arbitrary text (e.g., transcriptions)
    /// Returns the embedding_id if successful, None otherwise
    pub async fn generate_embedding(&self, text: &str) -> Option<i64> {
        let client = self.embeddings_client.as_ref()?;
        if text.trim().is_empty() {
            return None;
        }
        let mut embeddings = match client.embed_batch(&[text]).await {
            Ok(embeddings) => embeddings,
            Err(err) => {
                warn!("Failed to generate embedding: {}", err);
                return None;
            },
        };
        let embedding = embeddings.pop().filter(|embedding| !embedding.is_empty())?;
        let embedding_model = format!("{}:{}", client.provider_name(), client.model());
        match self.persistence.insert_memory_vector_for_model(
            &self.session_id,
            None,
            &embedding,
            Some(&embedding_model),
        ) {
            Ok(emb_id) => Some(emb_id),
            Err(err) => {
                warn!("Failed to persist embedding: {}", err);
                None
            },
        }
    }
}

fn compute_rewritten_path_value(
    cwd: &std::path::Path,
    existing: Option<&Value>,
    default_to_cwd: bool,
    trim_str: bool,
) -> Option<String> {
    match existing {
        None | Some(Value::Null) => default_to_cwd.then(|| cwd.to_string_lossy().into_owned()),
        Some(Value::String(raw)) => {
            let normalized = if trim_str { raw.trim() } else { raw.as_str() };
            if normalized.trim().is_empty() {
                return default_to_cwd.then(|| cwd.to_string_lossy().into_owned());
            }
            let candidate = std::path::Path::new(normalized);
            if candidate.is_absolute() {
                return (trim_str && normalized != raw).then(|| normalized.to_string());
            }
            Some(cwd.join(candidate).to_string_lossy().into_owned())
        },
        // Leave non-string values untouched so the tool argument parser rejects them.
        Some(_) => None,
    }
}

fn rewrite_path_or_file_path(
    cwd: &std::path::Path,
    map: &mut serde_json::Map<String, Value>,
) -> bool {
    for key in ["path", "file_path"] {
        if let Some(new_val) = compute_rewritten_path_value(cwd, map.get(key), false, false) {
            map.insert(key.to_string(), Value::String(new_val));
            return true;
        }
    }
    false
}

fn rewrite_file_edit_args(
    cwd: &std::path::Path,
    obj: &serde_json::Map<String, Value>,
) -> Option<Value> {
    let mut cloned = obj.clone();
    let mut changed = rewrite_path_or_file_path(cwd, &mut cloned);
    if let Some(Value::Array(edits)) = cloned.get_mut("edits") {
        for item in edits.iter_mut().filter_map(Value::as_object_mut) {
            if rewrite_path_or_file_path(cwd, item) {
                changed = true;
            }
        }
    }
    changed.then_some(Value::Object(cloned))
}
