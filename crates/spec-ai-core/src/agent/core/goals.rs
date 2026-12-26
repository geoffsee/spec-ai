use super::*;

impl AgentCore {
    /// Use fast model for preliminary reasoning tasks
    pub(super) async fn fast_reasoning(
        &self,
        safety: &RunSafetyBudget,
        task: &str,
        input: &str,
    ) -> Result<(String, f32, Option<TokenUsage>)> {
        let total_timer = Instant::now();
        // A04: fast-model routing gets its own span + duration histogram.
        let fast_span = tracing::info_span!("agent.fast_reasoning", task = %task);
        let result = if let Some(ref fast_provider) = self.fast_provider {
            let prompt = format!(
                "You are a fast specialist model that assists a more capable agent.\nTask: {}\nInput: {}\n\nRespond with two lines:\nAnswer: <concise result>\nConfidence: <0-1 decimal>",
                task, input
            );

            let fast_temperature = if self.profile.fast_model_temperature.is_finite() {
                self.profile.fast_model_temperature.clamp(0.0, 2.0)
            } else {
                warn!(
                    "Invalid fast_model_temperature for agent {:?}, using {}",
                    self.agent_name, DEFAULT_FAST_TEMPERATURE
                );
                DEFAULT_FAST_TEMPERATURE
            };

            let config = safety.clamp_generation_config(&GenerationConfig {
                temperature: Some(fast_temperature),
                max_tokens: Some(256), // Keep responses short for speed
                stop_sequences: None,
                top_p: Some(DEFAULT_TOP_P),
                frequency_penalty: None,
                presence_penalty: None,
                effort: self.effort,
            });

            if let Err(hit) = safety.record_model_call(&prompt) {
                return Err(anyhow::anyhow!(hit.message));
            }

            let call_timer = Instant::now();
            let response_result = crate::agent::usage::generate(
                &self.persistence,
                &self.session_id,
                self.current_run_id.as_deref(),
                fast_provider.as_ref(),
                crate::persistence::usage::UsagePurpose::Fast,
                &prompt,
                &config,
            )
            .await;
            self.log_timing("fast_reasoning.generate", call_timer);
            let response = response_result?;
            if let Some(u) = &response.usage {
                crate::agent::telemetry::record_llm_tokens(
                    fast_provider.kind().as_str(),
                    u.prompt_tokens as u64,
                    u.completion_tokens as u64,
                    u.cached_tokens as u64,
                );
            }

            let confidence = Self::parse_confidence(&response.content).unwrap_or(0.7);
            let cleaned = Self::strip_fast_answer(&response.content);

            Ok((cleaned, confidence, response.usage))
        } else {
            // No fast model configured
            Ok((String::new(), 0.0, None))
        };

        self.log_timing("fast_reasoning.total", total_timer);
        spec_ai_otel::instrument::record_histogram(
            "agent.fast_reasoning.duration",
            total_timer.elapsed().as_secs_f64() * 1000.0,
            &[spec_ai_otel::KeyValue::new(
                "outcome",
                if result.is_ok() { "success" } else { "error" },
            )],
        );
        result
    }

    pub(super) fn detect_task_type(&self, input: &str) -> Option<String> {
        if !self.profile.fast_reasoning || self.fast_provider.is_none() {
            return None;
        }

        let text = input.to_lowercase();

        let candidates: [(&str, &[&str]); 6] = [
            ("entity_extraction", &["entity", "extract", "named"]),
            ("decision_routing", &["classify", "categorize", "route"]),
            (
                "tool_selection",
                &["which tool", "use which tool", "tool should"],
            ),
            ("confidence_scoring", &["confidence", "certainty"]),
            ("summarization", &["summarize", "summary"]),
            ("graph_analysis", &["graph", "connection", "relationships"]),
        ];

        for (task, keywords) in candidates {
            if keywords.iter().any(|kw| text.contains(kw))
                && self.profile.fast_model_tasks.iter().any(|t| t == task)
            {
                return Some(task.to_string());
            }
        }

        None
    }

    pub(super) fn estimate_task_complexity(&self, input: &str) -> f32 {
        let words = input.split_whitespace().count() as f32;
        let clauses =
            input.matches(" and ").count() as f32 + input.matches(" then ").count() as f32;
        let newlines = input.matches('\n').count() as f32;

        let length_factor = (words / 120.0).min(1.0);
        let clause_factor = (clauses / 4.0).min(1.0);
        let structure_factor = (newlines / 5.0).min(1.0);

        (0.6 * length_factor + 0.3 * clause_factor + 0.1 * structure_factor).clamp(0.0, 1.0)
    }

    #[spec_ai_otel::dataflow_span(
        name = "agent.graph.evaluate_next_action",
        kind = "internal",
        flow = "recurrent",
        parent = "agent.turn",
        reads = ["graph_nodes", "graph_edges", "conversation_history"],
        writes = ["graph_nodes", "graph_edges"],
        state = "graph_steering",
        trigger = "post_turn_commit"
    )]
    pub(super) fn evaluate_graph_for_next_action(
        &self,
        user_message_id: i64,
        assistant_message_id: i64,
        response_content: &str,
        tool_invocations: &[ToolInvocation],
    ) -> Result<Option<String>> {
        // A38: graph steering latency + recommendation presence.
        let started = std::time::Instant::now();
        let result = self.evaluate_graph_for_next_action_inner(
            user_message_id,
            assistant_message_id,
            response_content,
            tool_invocations,
        );
        crate::agent::telemetry::record_graph_recommend(result.as_ref().is_ok_and(|r| r.is_some()));
        spec_ai_otel::instrument::record_histogram(
            "agent.graph.recommend.duration",
            started.elapsed().as_secs_f64() * 1000.0,
            &[spec_ai_otel::KeyValue::new(
                "outcome",
                if result.is_ok() { "success" } else { "error" },
            )],
        );
        result
    }

    fn evaluate_graph_for_next_action_inner(
        &self,
        user_message_id: i64,
        assistant_message_id: i64,
        response_content: &str,
        tool_invocations: &[ToolInvocation],
    ) -> Result<Option<String>> {
        // Find the assistant message node in the graph
        let nodes = self.persistence.list_graph_nodes(
            &self.session_id,
            Some(NodeType::Message),
            Some(50),
        )?;

        let mut assistant_node_id = None;
        let mut _user_node_id = None;

        for node in &nodes {
            if let Some(msg_id) = node.properties["message_id"].as_i64() {
                if msg_id == assistant_message_id {
                    assistant_node_id = Some(node.id);
                } else if msg_id == user_message_id {
                    _user_node_id = Some(node.id);
                }
            }
        }

        if assistant_node_id.is_none() {
            debug!("Assistant message node not found in graph");
            return Ok(None);
        }

        let assistant_node_id = assistant_node_id.unwrap();

        // Analyze the graph context around the current conversation
        let neighbors = self.persistence.traverse_neighbors(
            &self.session_id,
            assistant_node_id,
            TraversalDirection::Both,
            2, // Look 2 hops away todo: dynamically adjust based on a complexity score
        )?;

        // Analyze goals in the graph
        let goal_nodes =
            self.persistence
                .list_graph_nodes(&self.session_id, Some(NodeType::Goal), Some(10))?;

        let mut pending_goals = Vec::new();
        let mut completed_goals = Vec::new();

        for goal in &goal_nodes {
            let Some(status) = goal.properties["status"].as_str() else {
                continue;
            };
            match status {
                "pending" | "in_progress" => {
                    if let Some(goal_text) = goal.properties["goal_text"].as_str() {
                        pending_goals.push(goal_text.to_string());
                    }
                },
                "completed" => {
                    if let Some(goal_text) = goal.properties["goal_text"].as_str() {
                        completed_goals.push(goal_text.to_string());
                    }
                },
                _ => {},
            }
        }

        // Analyze tool results in the graph
        let tool_nodes = self.persistence.list_graph_nodes(
            &self.session_id,
            Some(NodeType::ToolResult),
            Some(10),
        )?;

        let mut recent_tool_failures = Vec::new();
        let mut recent_tool_successes = Vec::new();

        for tool_node in &tool_nodes {
            if let Some(success) = tool_node.properties["success"].as_bool() {
                let tool_name = tool_node.properties["tool"].as_str().unwrap_or("unknown");
                if success {
                    recent_tool_successes.push(tool_name.to_string());
                } else {
                    recent_tool_failures.push(tool_name.to_string());
                }
            }
        }

        // Analyze entities and concepts in the graph
        let mut key_entities = HashSet::new();
        let mut key_concepts = HashSet::new();

        for neighbor in &neighbors {
            match neighbor.node_type {
                NodeType::Entity => {
                    if let Some(name) = neighbor.properties["name"].as_str() {
                        key_entities.insert(name.to_string());
                    }
                },
                NodeType::Concept => {
                    if let Some(name) = neighbor.properties["name"].as_str() {
                        key_concepts.insert(name.to_string());
                    }
                },
                _ => {},
            }
        }

        // Generate recommendation based on graph analysis
        let recommendation = self.generate_action_recommendation(
            &pending_goals,
            &completed_goals,
            &recent_tool_failures,
            &recent_tool_successes,
            &key_entities,
            &key_concepts,
            response_content,
            tool_invocations,
        );

        // If we have a recommendation, create a node for it
        if let Some(ref rec) = recommendation {
            let properties = json!({
                "recommendation": rec,
                "user_message_id": user_message_id,
                "assistant_message_id": assistant_message_id,
                "pending_goals": pending_goals,
                "completed_goals": completed_goals,
                "tool_failures": recent_tool_failures,
                "tool_successes": recent_tool_successes,
                "key_entities": key_entities.into_iter().collect::<Vec<_>>(),
                "key_concepts": key_concepts.into_iter().collect::<Vec<_>>(),
                "timestamp": Utc::now().to_rfc3339(),
            });

            let rec_node_id = self.persistence.insert_graph_node(
                &self.session_id,
                NodeType::Event,
                "NextActionRecommendation",
                &properties,
                None,
            )?;

            // Link recommendation to assistant message
            self.persistence.insert_graph_edge(
                &self.session_id,
                assistant_node_id,
                rec_node_id,
                EdgeType::Produces,
                Some("recommends"),
                None,
                0.8,
            )?;
        }

        Ok(recommendation)
    }

    /// Generate an action recommendation based on graph analysis
    #[allow(clippy::too_many_arguments)]
    pub(super) fn generate_action_recommendation(
        &self,
        pending_goals: &[String],
        completed_goals: &[String],
        recent_tool_failures: &[String],
        _recent_tool_successes: &[String],
        _key_entities: &HashSet<String>,
        key_concepts: &HashSet<String>,
        response_content: &str,
        tool_invocations: &[ToolInvocation],
    ) -> Option<String> {
        let mut recommendations = Vec::new();

        // Check for pending goals that need attention
        if !pending_goals.is_empty() {
            let goals_str = pending_goals.join(", ");
            recommendations.push(format!("Continue working on pending goals: {}", goals_str));
        }

        // Check for tool failures that might need retry or alternative approach
        if !recent_tool_failures.is_empty() {
            let unique_failures: HashSet<_> = recent_tool_failures.iter().collect();
            for tool in unique_failures {
                recommendations.push(format!(
                    "Consider alternative approach for failed tool: {}",
                    tool
                ));
            }
        }

        // Analyze response content for questions or uncertainties
        let response_lower = response_content.to_lowercase();
        if response_lower.contains("error") || response_lower.contains("failed") {
            recommendations.push("Investigate and resolve the reported error".to_string());
        }

        if response_lower.contains("?") || response_lower.contains("unclear") {
            recommendations.push("Clarify the uncertain aspects mentioned".to_string());
        }

        // Check if recent tools suggest a workflow pattern
        if tool_invocations.len() > 1 {
            let tool_sequence: Vec<_> = tool_invocations.iter().map(|t| t.name.as_str()).collect();

            // Common patterns
            if tool_sequence.contains(&"file_read") && !tool_sequence.contains(&"file_write") {
                recommendations
                    .push("Consider modifying the read files if changes are needed".to_string());
            }

            if tool_sequence.contains(&"search")
                && tool_invocations.last().is_some_and(|t| t.success)
            {
                recommendations
                    .push("Examine the search results for relevant information".to_string());
            }
        }

        // Analyze key concepts for domain-specific recommendations
        if key_concepts.contains("Knowledge Graph") || key_concepts.contains("Graph Node") {
            recommendations
                .push("Consider visualizing or querying the graph structure".to_string());
        }

        if key_concepts.contains("Database") || key_concepts.contains("Query Processing") {
            recommendations.push("Verify data integrity and query performance".to_string());
        }

        // If we have both completed and pending goals, suggest prioritization
        if !completed_goals.is_empty() && !pending_goals.is_empty() {
            recommendations.push(format!(
                "Build on completed work ({} done) to address remaining goals ({} pending)",
                completed_goals.len(),
                pending_goals.len()
            ));
        }

        // Select the most relevant recommendation
        if recommendations.is_empty() {
            // No specific recommendation - check if conversation seems complete
            if completed_goals.len() > pending_goals.len() && recent_tool_failures.is_empty() {
                Some(
                    "Current objectives appear satisfied. Ready for new tasks or refinements."
                        .to_string(),
                )
            } else {
                None
            }
        } else {
            // Return the first (highest priority) recommendation
            Some(recommendations[0].clone())
        }
    }

    pub(super) fn escalation_threshold(&self) -> f32 {
        if self.profile.escalation_threshold.is_finite() {
            self.profile.escalation_threshold.clamp(0.0, 1.0)
        } else {
            warn!(
                "Invalid escalation_threshold for agent {:?}, defaulting to {}",
                self.agent_name, DEFAULT_ESCALATION_THRESHOLD
            );
            DEFAULT_ESCALATION_THRESHOLD
        }
    }

    /// Maximum prompt length (in characters) eligible for heuristic auto-tool short-circuiting.
    const MAX_AUTO_TOOL_CHARS: usize = 80;
    /// Maximum word count eligible for heuristic auto-tool short-circuiting.
    const MAX_AUTO_TOOL_WORDS: usize = 12;

    /// Tokenize a simple single-line prompt eligible for heuristic auto-tool short-circuiting.
    /// Returns `None` for any multi-line, multi-sentence, long, list-formatted, path-bearing,
    /// or multi-step/compound prompt so complex tasks always reach the LLM.
    fn simple_auto_tool_words(goal_text: &str) -> Option<Vec<String>> {
        let trimmed = goal_text.trim();
        if trimmed.is_empty() || trimmed.chars().count() > Self::MAX_AUTO_TOOL_CHARS {
            return None;
        }
        if trimmed.contains(['\n', '\r']) {
            return None;
        }
        if trimmed.starts_with("- ")
            || trimmed.starts_with("* ")
            || trimmed.starts_with('•')
            || trimmed.chars().next().is_some_and(|c| c.is_ascii_digit())
        {
            return None;
        }
        // Reject code, shell operators, paths, structured notation, or step labels.
        if trimmed.contains([
            ';', '`', '|', '>', '<', '/', '\\', ':', '{', '}', '[', ']', '(', ')',
        ]) {
            return None;
        }
        // Allow at most one sentence-ending punctuation mark at the very end.
        let without_terminal = trimmed.strip_suffix(['.', '?', '!']).unwrap_or(trimmed);
        if without_terminal.contains(['.', '?', '!']) {
            return None;
        }

        let words: Vec<String> = without_terminal
            .split_whitespace()
            .map(|w| {
                w.trim_matches(|c: char| matches!(c, ',' | '\'' | '"'))
                    .to_lowercase()
            })
            .filter(|w| !w.is_empty())
            .collect();

        if words.is_empty() || words.len() > Self::MAX_AUTO_TOOL_WORDS {
            return None;
        }

        const DISALLOWED_WORDS: [&str; 28] = [
            "and",
            "then",
            "also",
            "after",
            "before",
            "next",
            "finally",
            "first",
            "second",
            "configure",
            "install",
            "create",
            "edit",
            "modify",
            "update",
            "write",
            "fix",
            "debug",
            "test",
            "verify",
            "restart",
            "reload",
            "run",
            "execute",
            "delete",
            "remove",
            "build",
            "compile",
        ];
        if words.iter().any(|w| DISALLOWED_WORDS.contains(&w.as_str())) {
            return None;
        }

        Some(words)
    }

    pub(super) fn infer_goal_tool_action(goal_text: &str) -> Option<(String, Value)> {
        let words = Self::simple_auto_tool_words(goal_text)?;
        let word_refs: Vec<&str> = words.iter().map(String::as_str).collect();
        let has_word = |needle: &str| word_refs.contains(&needle);
        let has_pair = |a: &str, b: &str| word_refs.windows(2).any(|w| w == [a, b]);

        // Handle simple project/repo description requests by reading the README when available.
        let mentions_local_context = has_pair("this", "directory")
            || has_pair("current", "directory")
            || has_pair("this", "folder")
            || has_word("here");

        let mentions_project = has_pair("this", "project")
            || has_pair("this", "repo")
            || has_pair("this", "repository")
            || has_pair("this", "codebase")
            || ((has_word("project")
                || has_word("repo")
                || has_word("repository")
                || has_word("codebase"))
                && mentions_local_context);

        let asks_about_project = has_pair("what", "can")
            || has_pair("what", "is")
            || has_pair("what", "does")
            || has_pair("tell", "me")
            || has_word("describe")
            || has_word("about");

        if mentions_project && asks_about_project {
            // Prefer a README file if present in the current directory
            for candidate in &["README.md", "Readme.md", "readme.md"] {
                if Path::new(candidate).exists() {
                    return Some((
                        "file_read".to_string(),
                        json!({
                            "path": candidate,
                            "max_bytes": 65536
                        }),
                    ));
                }
            }

            // Fallback: scan common manifest files to infer project type
            return Some((
                "search".to_string(),
                json!({
                    "query": "Cargo.toml|package.json|pyproject.toml|setup.py",
                    "regex": true,
                    "case_sensitive": false,
                    "max_results": 20
                }),
            ));
        }

        // Handle simple current-directory listing requests with a strict vocabulary guard
        // so prompts mentioning specific files, subdirectories, or other tasks never short-circuit.
        const LIST_DIR_ALLOWED_WORDS: [&str; 22] = [
            "please",
            "can",
            "could",
            "you",
            "list",
            "show",
            "me",
            "all",
            "the",
            "a",
            "files",
            "file",
            "contents",
            "of",
            "in",
            "this",
            "current",
            "working",
            "directory",
            "dir",
            "folder",
            "here",
        ];

        if word_refs.iter().all(|w| LIST_DIR_ALLOWED_WORDS.contains(w)) {
            let is_list_request = has_word("list")
                && (has_word("directory")
                    || has_word("dir")
                    || has_word("files")
                    || has_word("folder"));
            let is_show_dir_request = has_word("show")
                && (has_pair("current", "directory")
                    || has_pair("this", "directory")
                    || (has_word("files") && mentions_local_context));

            if is_list_request || is_show_dir_request {
                return Some((
                    "shell".to_string(),
                    json!({
                        "command": "ls -a"
                    }),
                ));
            }
        }

        // For all other requests, return None to let the agent's model loop handle it.
        None
    }

    pub(super) fn should_use_fast_model(&self, task_type: &str, complexity_score: f32) -> bool {
        // Check if fast reasoning is enabled
        if !self.profile.fast_reasoning || self.fast_provider.is_none() {
            return false; // Use main model
        }

        // Check if task type is delegated to fast model
        if !self
            .profile
            .fast_model_tasks
            .contains(&task_type.to_string())
        {
            return false; // Use main model
        }

        if let Some(route) = self
            .cortex
            .as_ref()
            .and_then(|c| cortex::advised_route(c.mode, &c.config, &c.last_signals))
        {
            return route;
        }

        // Check complexity threshold
        let threshold = self.escalation_threshold();
        if complexity_score > threshold {
            info!(
                "Task complexity {} exceeds threshold {}, using main model",
                complexity_score, threshold
            );
            return false; // Use main model
        }

        true // Use fast model
    }

    pub(super) fn create_goal_context(
        &self,
        message_id: i64,
        input: &str,
        persist: bool,
        tools_available: bool,
    ) -> Result<GoalContext> {
        // A goal can only require a tool the agent is able to call. With no
        // callable tool the requirement could never be met and the model loop
        // would ask for a tool call until a safety limit stops the run.
        let requires_tool = tools_available && Self::goal_requires_tool(input);
        let node_id = if self.profile.enable_graph {
            if persist {
                let properties = json!({
                    "message_id": message_id,
                    "goal_text": input,
                    "status": "pending",
                    "requires_tool": requires_tool,
                    "satisfied": false,
                    "created_at": Utc::now().to_rfc3339(),
                });
                Some(self.persistence.insert_graph_node(
                    &self.session_id,
                    NodeType::Goal,
                    "Goal",
                    &properties,
                    None,
                )?)
            } else {
                None
            }
        } else {
            None
        };

        Ok(GoalContext::new(message_id, input, requires_tool, node_id))
    }

    pub(super) fn update_goal_status(
        &self,
        goal: &mut GoalContext,
        status: &str,
        satisfied: bool,
        response_message_id: Option<i64>,
    ) -> Result<()> {
        goal.satisfied = satisfied;
        if let Some(node_id) = goal.node_id {
            let properties = json!({
                "message_id": goal.message_id,
                "goal_text": goal.text,
                "status": status,
                "requires_tool": goal.requires_tool,
                "satisfied": satisfied,
                "response_message_id": response_message_id,
                "updated_at": Utc::now().to_rfc3339(),
            });
            self.persistence.update_graph_node(node_id, &properties)?;
        }
        Ok(())
    }

    pub(super) fn record_goal_tool_result(
        &self,
        goal: &GoalContext,
        tool_name: &str,
        args: &Value,
        result: &ToolResult,
    ) -> Result<()> {
        let Some(goal_node_id) = goal.node_id else {
            return Ok(());
        };
        let timestamp = Utc::now().to_rfc3339();
        let mut properties = json!({
            "tool": tool_name,
            "arguments": args,
            "success": result.success,
            "output_preview": preview_text(&result.output),
            "error": result.error,
            "timestamp": timestamp,
        });

        let mut prompt_payload: Option<Value> = None;
        if tool_name == "prompt_user" && result.success {
            match serde_json::from_str::<Value>(&result.output) {
                Ok(payload) => {
                    attach_prompt_user_payload(&mut properties, &payload);
                    prompt_payload = Some(payload);
                },
                Err(err) => {
                    warn!("Failed to parse prompt_user payload for graph: {}", err);
                    if let Some(props) = properties.as_object_mut() {
                        props.insert(
                            "prompt_user_parse_error".to_string(),
                            Value::String(err.to_string()),
                        );
                    }
                },
            }
        }

        let tool_node_id = self.persistence.insert_graph_node(
            &self.session_id,
            NodeType::ToolResult,
            tool_name,
            &properties,
            None,
        )?;
        self.persistence.insert_graph_edge(
            &self.session_id,
            tool_node_id,
            goal_node_id,
            EdgeType::Produces,
            Some("satisfies"),
            None,
            if result.success { 1.0 } else { 0.1 },
        )?;

        // Link ToolResult to canonical File hub across sessions.
        let args_str = args.to_string();
        if let Some(target_file) = super::graph_extract::extract_tool_target_file(
            tool_name,
            &args_str,
            self.working_dir.as_deref(),
        ) {
            let key = super::graph_extract::canonical_entity_key("File", &target_file);
            let mut file_props = json!({
                "name": target_file,
                "type": "File",
                "last_tool": tool_name,
            });
            if result.success
                && matches!(tool_name, "file_read" | "file_edit" | "file_write")
                && let Some(summary) = self
                    .working_dir
                    .as_deref()
                    .map(|wd| wd.join(&target_file))
                    .and_then(|p| super::graph_extract::extract_file_summary(&p))
                && let Some(obj) = file_props.as_object_mut()
            {
                if let Some(line_count) = summary.line_count {
                    obj.insert("line_count".to_string(), json!(line_count));
                }
                obj.insert("symbols".to_string(), json!(summary.symbols));
            }
            if let Ok(file_node_id) = self.persistence.upsert_canonical_graph_node(
                &self.session_id,
                NodeType::Entity,
                "File",
                &key,
                &file_props,
                None,
            ) {
                let is_mutation = matches!(tool_name, "file_edit" | "file_write");
                let relation = if is_mutation {
                    "edits_file"
                } else {
                    "reads_file"
                };
                let _ = self.persistence.insert_graph_edge(
                    &self.session_id,
                    tool_node_id,
                    file_node_id,
                    EdgeType::RelatesTo,
                    Some(relation),
                    None,
                    if is_mutation { 1.0 } else { 0.6 },
                );
                spec_ai_otel::instrument::record_counter(
                    "agent.kg.file_hub_upserted",
                    1,
                    &[spec_ai_otel::KeyValue::new("relation", relation)],
                );
            }
            if self.graph_salience_enabled()
                && let Ok(mut recalled) = self.recalled_graph_hubs.lock()
                && let Some(feats) = recalled.remove(&key)
                && let Ok(mut head) = self.graph_salience.lock()
            {
                head.train(&feats, true);
                spec_ai_otel::instrument::record_counter(
                    "cortex.graph_salience.train",
                    1,
                    &[spec_ai_otel::KeyValue::new("label", "pos")],
                );
            }
        }

        if let Some(payload) = prompt_payload {
            let response_preview = payload
                .get("response")
                .map(preview_json_value)
                .unwrap_or_default();

            let response_properties = json!({
                "prompt": payload_field(&payload, "prompt"),
                "input_type": payload_field(&payload, "input_type"),
                "response": payload_field(&payload, "response"),
                "display_value": payload_field(&payload, "display_value"),
                "selections": payload_field(&payload, "selections"),
                "metadata": payload_field(&payload, "metadata"),
                "used_default": payload_field(&payload, "used_default"),
                "used_prefill": payload_field(&payload, "used_prefill"),
                "response_preview": response_preview,
                "timestamp": timestamp,
            });

            let response_node_id = self.persistence.insert_graph_node(
                &self.session_id,
                NodeType::Event,
                "UserInput",
                &response_properties,
                None,
            )?;

            self.persistence.insert_graph_edge(
                &self.session_id,
                tool_node_id,
                response_node_id,
                EdgeType::Produces,
                Some("captures_input"),
                None,
                1.0,
            )?;

            self.persistence.insert_graph_edge(
                &self.session_id,
                response_node_id,
                goal_node_id,
                EdgeType::RelatesTo,
                Some("addresses_goal"),
                None,
                0.9,
            )?;
        }

        Ok(())
    }

    /// Heuristic: does this user request ask the agent to act through a tool?
    ///
    /// Action verbs count only as whole words in imperative position: at the
    /// start of the input or of a sentence/clause, optionally after a short
    /// request lead-in ("please", "can you", ...). Substring hits such as
    /// "latest" (test), "already" (read) or "truncate" (run) do not count.
    ///
    /// This looks at the text only. Whether the agent can call any tool at all
    /// is applied by [`Self::create_goal_context`].
    pub(super) fn goal_requires_tool(input: &str) -> bool {
        let normalized = input.to_lowercase();
        let words = goal_words(&normalized);

        // A bare verb ("list") is too ambiguous to demand a tool call.
        if words.len() > 1 && goal_clauses(&normalized).any(starts_with_action_verb) {
            return true;
        }

        // Treat common "what is the project here" style questions
        // as requiring a tool so the agent can inspect the local workspace.
        let has_word = |needle: &str| words.contains(&needle);
        // Pairs must sit in one clause: `this: "project management"` is not "this project".
        let clause_words: Vec<Vec<&str>> = goal_clauses(&normalized).map(goal_words).collect();
        let has_pair = |a: &str, b: &str| {
            clause_words
                .iter()
                .any(|clause| clause.windows(2).any(|w| w == [a, b]))
        };

        let mentions_local_context = has_pair("this", "directory")
            || has_pair("current", "directory")
            || has_pair("this", "folder")
            || has_word("here");

        let mentions_project = has_pair("this", "project")
            || has_pair("this", "repo")
            || has_pair("this", "repository")
            || has_pair("this", "codebase")
            // e.g., "project in this directory", "repo in the current directory"
            || (["project", "projects", "repo", "repos", "repository", "repositories", "codebase"]
                .iter()
                .any(|noun| has_word(noun))
                && mentions_local_context);

        let asks_about_project = has_pair("what", "can")
            || has_pair("what", "is")
            || has_pair("what", "does")
            || has_pair("tell", "me")
            || has_word("describe")
            || has_word("about");

        mentions_project && asks_about_project
    }

    pub(super) fn required_safe_tools_for_text(input: &str) -> Vec<&'static str> {
        let normalized = input.to_lowercase();
        ["calculator", "rg", "grep", "echo"]
            .into_iter()
            .filter(|tool_name| normalized.contains(&format!("{tool_name} tool")))
            .collect()
    }

    pub(super) fn parse_confidence(text: &str) -> Option<f32> {
        for line in text.lines() {
            let lower = line.to_lowercase();
            if !lower.contains("confidence") {
                continue;
            }
            let token = lower
                .split(|c: char| !(c.is_ascii_digit() || c == '.'))
                .find(|chunk| !chunk.is_empty())?;
            let Ok(value) = token.parse::<f32>() else {
                continue;
            };
            if (0.0..=1.0).contains(&value) {
                return Some(value);
            }
        }
        None
    }

    pub(super) fn strip_fast_answer(text: &str) -> String {
        let mut answer = String::new();
        for line in text.lines() {
            if line.to_lowercase().starts_with("answer:") {
                answer.push_str(line.split_once(':').map(|x| x.1).unwrap_or("").trim());
                break;
            }
        }
        if answer.is_empty() {
            text.trim().to_string()
        } else {
            answer
        }
    }
}

const ACTION_VERBS: [&str; 18] = [
    "list", "show", "read", "write", "create", "update", "delete", "run", "execute", "open",
    "search", "fetch", "download", "scan", "compile", "test", "build", "inspect",
];

/// Single words that may precede an imperative verb ("please list ...").
const REQUEST_FILLERS: [&str; 12] = [
    "please", "pls", "kindly", "now", "then", "also", "and", "just", "first", "next", "finally",
    "ok",
];

/// Request lead-ins that may precede an imperative verb ("can you list ...").
const REQUEST_LEAD_INS: [&[&str]; 14] = [
    &["can", "you"],
    &["could", "you"],
    &["would", "you"],
    &["will", "you"],
    &["i", "want", "you", "to"],
    &["i", "need", "you", "to"],
    &["i'd", "like", "you", "to"],
    &["i", "would", "like", "you", "to"],
    &["you", "should"],
    &["you", "need", "to"],
    &["go", "ahead", "and"],
    &["help", "me"],
    &["let's"],
    &["lets"],
];

/// Splits lowercased text into words, dropping punctuation around them.
fn goal_words(text: &str) -> Vec<&str> {
    text.split(|c: char| !(c.is_alphanumeric() || c == '\'' || c == '_'))
        .filter(|word| !word.is_empty())
        .collect()
}

/// Splits lowercased text into sentences/clauses. A '.' only ends a clause
/// when followed by whitespace or the end, so "main.rs" stays in one piece.
fn goal_clauses(text: &str) -> impl Iterator<Item = &str> {
    let mut clauses = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((idx, c)) = chars.next() {
        let boundary = match c {
            '!' | '?' | ';' | ':' | ',' | '\n' => true,
            '.' => chars.peek().is_none_or(|(_, next)| next.is_whitespace()),
            _ => false,
        };
        if boundary {
            clauses.push(&text[start..idx]);
            start = idx + c.len_utf8();
        }
    }
    clauses.push(&text[start..]);
    clauses.into_iter()
}

/// Drops leading single-word request fillers ("please", "then", ...).
fn skip_request_fillers<'a, 'b>(mut words: &'a [&'b str]) -> &'a [&'b str] {
    while let Some((first, tail)) = words.split_first() {
        if !REQUEST_FILLERS.contains(first) {
            break;
        }
        words = tail;
    }
    words
}

/// True when the clause's first word, after any request lead-in, is an action verb.
fn starts_with_action_verb(clause: &str) -> bool {
    let words = goal_words(clause);
    let mut rest = skip_request_fillers(&words);
    if let Some(lead_in) = REQUEST_LEAD_INS
        .iter()
        .find(|lead_in| rest.starts_with(lead_in))
    {
        rest = skip_request_fillers(&rest[lead_in.len()..]);
    }
    rest.first().is_some_and(|word| ACTION_VERBS.contains(word))
}

fn attach_prompt_user_payload(properties: &mut Value, payload: &Value) {
    let Some(props) = properties.as_object_mut() else {
        return;
    };
    props.insert("prompt_user_payload".to_string(), payload.clone());
    if let Some(response) = payload.get("response") {
        props.insert(
            "response_preview".to_string(),
            Value::String(preview_json_value(response)),
        );
    }
}
