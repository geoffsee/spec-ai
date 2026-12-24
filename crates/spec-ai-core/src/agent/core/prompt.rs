use super::AgentCore;
use crate::agent::model::GenerationConfig;
use crate::types::Message;
use anyhow::Result;
use tracing::{info, warn};

impl AgentCore {
    /// Build generation configuration from profile
    pub(super) fn build_generation_config(&self) -> GenerationConfig {
        let temperature = match self.profile.temperature {
            Some(temp) if temp.is_finite() => Some(temp.clamp(0.0, 2.0)),
            Some(_) => {
                warn!(
                    "Ignoring invalid temperature for agent {:?}, falling back to {}",
                    self.agent_name,
                    super::DEFAULT_MAIN_TEMPERATURE
                );
                Some(super::DEFAULT_MAIN_TEMPERATURE)
            },
            None => None,
        };

        let top_p = if self.profile.top_p.is_finite() {
            Some(self.profile.top_p.clamp(0.0, 1.0))
        } else {
            warn!(
                "Invalid top_p detected for agent {:?}, falling back to {}",
                self.agent_name,
                super::DEFAULT_TOP_P
            );
            Some(super::DEFAULT_TOP_P)
        };

        GenerationConfig {
            temperature,
            max_tokens: self.profile.max_context_tokens.map(|t| t as u32),
            stop_sequences: None,
            top_p,
            frequency_penalty: None,
            presence_penalty: None,
            effort: self.effort,
        }
    }

    /// Build the prompt from system prompt, context, and user input
    #[spec_ai_otel::dataflow_span(
        name = "agent.prompt.build",
        kind = "internal",
        flow = "feedforward",
        parent = "agent.turn",
        edges = ["feedforward:agent.prompt.bound_context", "feedforward:agent.model_loop"],
        reads = ["agent_profile", "project_instructions", "available_skills", "tool_registry"]
    )]
    pub(super) async fn build_prompt(
        &self,
        input: &str,
        context_messages: &[Message],
    ) -> Result<String> {
        let mut prompt = String::new();

        // Add system prompt if configured
        if let Some(system_prompt) = &self.profile.prompt {
            prompt.push_str("System: ");
            prompt.push_str(system_prompt);
            prompt.push_str("\n\n");
        }

        if let Some(section) = self
            .instructions
            .as_ref()
            .and_then(|i| i.system_prompt_section())
        {
            prompt.push_str("System: ");
            prompt.push_str(&section);
            prompt.push_str("\n\n");
        }

        let plan_mode = self.tool_registry.plan_mode();
        if plan_mode {
            prompt.push_str("System: ");
            prompt.push_str(crate::agent::plan::PLAN_MODE_PROMPT);
            prompt.push_str("\n\n");
        }

        // Tailor for speech playback when enabled
        if self.speak_responses {
            prompt.push_str("System: Speech mode is enabled; respond with concise, natural sentences suitable for text-to-speech. Avoid markdown/code fences and keep the reply brief.\n\n");
        }

        // Concise, cache-stable guidance to reduce blind shell environment probing
        if !plan_mode
            && self.tool_registry.get("shell").is_some()
            && self.is_tool_allowed("shell").await
        {
            let has_rg = self.tool_registry.get("rg").is_some() && self.is_tool_allowed("rg").await;
            let has_file_read = self.tool_registry.get("file_read").is_some()
                && self.is_tool_allowed("file_read").await;
            if has_rg && has_file_read {
                prompt.push_str(
                    "System: Prefer `rg` (or `rg` with `files: true`) and `file_read` over `shell` for discovery. Avoid blind `shell` guesses—check project config or verify the runner once (e.g., `if command -v pytest >/dev/null; then pytest; else python3 -m unittest discover; fi`) instead of retrying failing commands.\n\n",
                );
            } else {
                prompt.push_str(
                    "System: Avoid blind `shell` guesses—check project config or verify the runtime/test runner once (e.g., `if command -v pytest >/dev/null; then pytest; else python3 -m unittest discover; fi`) instead of retrying failing commands.\n\n",
                );
            }
        }

        // Add tool instructions only when the provider does not pass tool schemas natively.
        let system_bytes = prompt.len();
        let available_tools = if self.provider.has_native_tools() {
            Vec::new()
        } else {
            self.tool_registry.list()
        };
        tracing::debug!("Tool registry has {} tools", available_tools.len());
        if !available_tools.is_empty() {
            prompt.push_str("Available tools:\n");
            for tool_name in &available_tools {
                if !self.is_tool_allowed(tool_name).await
                    || (plan_mode
                        && !crate::agent::plan::PLAN_MODE_TOOLS.contains(&tool_name.as_str()))
                {
                    continue;
                }
                if let Some(tool) = self.tool_registry.get(tool_name) {
                    prompt.push_str(&format!("- {}: {}\n", tool_name, tool.description()));
                }
            }
            prompt.push('\n');
        }
        let tools_bytes = prompt.len() - system_bytes;

        // Add available skills (https://agentskills.io)
        let before_skills = prompt.len();
        if !self.available_skills.is_empty() {
            prompt.push_str("<available_skills>\n");
            for skill in &self.available_skills {
                prompt.push_str("  <skill>\n");
                prompt.push_str(&format!("    <name>{}</name>\n", skill.name));
                prompt.push_str(&format!(
                    "    <description>{}</description>\n",
                    skill.description
                ));
                prompt.push_str("  </skill>\n");
            }
            prompt.push_str("</available_skills>\n\n");
        }
        let skills_bytes = prompt.len() - before_skills;

        // Add conversation context (bounded to resume context budget)
        let bounded_context = super::pruning::bound_context_messages(
            context_messages,
            self.safety_config.max_context_chars_on_resume,
        );
        let mut repo_graph_bytes = 0usize;
        let mut history_bytes = 0usize;
        if !bounded_context.is_empty() {
            prompt.push_str("Previous conversation:\n");
            for msg in &bounded_context {
                let line = format!("{}: {}\n", msg.role.as_str(), msg.content);
                if msg.content.starts_with("[Repo Graph") {
                    repo_graph_bytes += line.len();
                } else {
                    history_bytes += line.len();
                }
                prompt.push_str(&line);
            }
            prompt.push('\n');
        }

        // Add current user input
        let before_user = prompt.len();
        prompt.push_str(&format!("user: {}\n", input));

        prompt.push_str("assistant:");
        let user_bytes = prompt.len() - before_user;
        let total_bytes = prompt.len();

        tracing::debug!(
            target: "agent_prompt",
            system_bytes,
            tools_bytes,
            skills_bytes,
            repo_graph_bytes,
            history_bytes,
            user_bytes,
            total_bytes,
            "Built base_prompt section sizes"
        );
        spec_ai_otel::instrument::record_histogram("agent.prompt.bytes", total_bytes as f64, &[]);
        for (section, bytes) in [
            ("system", system_bytes),
            ("tools", tools_bytes),
            ("skills", skills_bytes),
            ("repo_graph", repo_graph_bytes),
            ("history", history_bytes),
            ("user", user_bytes),
        ] {
            if bytes > 0 {
                spec_ai_otel::instrument::record_histogram(
                    "agent.prompt.section_bytes",
                    bytes as f64,
                    &[spec_ai_otel::KeyValue::new("section", section)],
                );
            }
        }

        Ok(prompt)
    }
}

#[cfg(test)]
mod tests {
    use crate::agent::core::AgentCore;
    use crate::agent::providers::MockProvider;
    use crate::config::AgentProfile;
    use crate::persistence::Persistence;
    use crate::policy::PolicyEngine;
    use crate::tools::{BuiltinToolsOptions, ToolRegistry};
    use std::sync::Arc;
    use tempfile::tempdir;

    fn make_prompt_test_agent(with_builtin_tools: bool) -> (AgentCore, tempfile::TempDir) {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("prompt_test.duckdb");
        let persistence = Persistence::new(&db_path).unwrap();
        let registry = if with_builtin_tools {
            ToolRegistry::with_builtin_tools_options(
                None,
                None,
                None,
                Vec::new(),
                BuiltinToolsOptions { interactive: false },
            )
        } else {
            ToolRegistry::new()
        };
        let mut policy_engine = PolicyEngine::new();
        policy_engine.add_rule(crate::policy::PolicyRule {
            agent: "*".to_string(),
            action: "tool_call".to_string(),
            resource: "*".to_string(),
            effect: crate::policy::PolicyEffect::Allow,
        });
        let agent = AgentCore::new(
            AgentProfile {
                prompt: Some("You are a coding assistant.".to_string()),
                ..AgentProfile::default()
            },
            Arc::new(MockProvider::new("ok")),
            None,
            persistence,
            "prompt-test-session".to_string(),
            None,
            Arc::new(registry),
            Arc::new(policy_engine),
            false,
            Vec::new(),
        );
        (agent, dir)
    }

    #[tokio::test]
    async fn build_prompt_includes_cache_stable_shell_probing_guidance_when_shell_allowed() {
        let (agent, _dir) = make_prompt_test_agent(true);

        let first = agent.build_prompt("Fix tests", &[]).await.unwrap();
        let second = agent.build_prompt("Fix tests", &[]).await.unwrap();

        assert_eq!(first, second, "prompt must be byte-stable across calls");
        assert!(
            first.contains("Prefer `rg` (or `rg` with `files: true`) and `file_read` over `shell`"),
            "expected discovery guidance when rg and file_read are available: {first}"
        );
        assert!(
            first.contains("Avoid blind `shell` guesses"),
            "expected shell probing guidance: {first}"
        );
        assert!(
            first.contains(
                "if command -v pytest >/dev/null; then pytest; else python3 -m unittest discover; fi"
            ),
            "expected failure-preserving runner check: {first}"
        );
    }

    #[tokio::test]
    async fn build_prompt_omits_shell_guidance_without_shell_or_in_plan_mode() {
        let (agent_no_tools, _dir1) = make_prompt_test_agent(false);
        let prompt_no_tools = agent_no_tools.build_prompt("Hello", &[]).await.unwrap();
        assert!(
            !prompt_no_tools.contains("Avoid blind `shell` guesses"),
            "should omit shell guidance when shell is not registered: {prompt_no_tools}"
        );

        let (agent_plan, _dir2) = make_prompt_test_agent(true);
        agent_plan.tool_registry.set_plan_mode(true);
        let prompt_plan = agent_plan.build_prompt("Plan work", &[]).await.unwrap();
        assert!(
            !prompt_plan.contains("Avoid blind `shell` guesses"),
            "should omit shell guidance in plan mode: {prompt_plan}"
        );
    }
}
