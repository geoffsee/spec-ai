//! Project-facing A2A operations. Remote delegation never inherits the parent
//! conversation or credentials; only explicitly supplied text is sent.
use crate::{
    config::{AppConfig, ApprovalMode},
    persistence::Persistence,
    policy::{PolicyDecision, PolicyEngine},
};
use anyhow::{Result, bail};
use spec_ai_a2a::{Client, StreamResponse, Task, TaskState};

pub fn delegation_allowed(
    policy: &PolicyEngine,
    agent: &str,
    remote: &str,
    plan_mode: bool,
) -> Result<()> {
    if plan_mode {
        bail!("Denied: plan mode forbids A2A delegation");
    }
    if let PolicyDecision::Deny(reason) = policy.check(agent, "a2a_delegate", remote) {
        bail!("A2A delegation denied by policy: {reason}");
    }
    Ok(())
}
pub fn client(config: &AppConfig, name: &str) -> Result<Client> {
    Client::new(
        config
            .a2a
            .remotes
            .get(name)
            .ok_or_else(|| anyhow::anyhow!("Unknown A2A remote: {name}"))?,
    )
}
pub fn remember(persistence: &Persistence, name: &str, task: &Task) -> Result<()> {
    persistence.a2a_remote_task_put(
        name,
        &task.id,
        Some(&task.context_id),
        &task.status.state.wire(),
        task.status.state.terminal(),
        Some(&task.text()),
    )
}
/// Poll saved remote work, never resend it after an interrupted process.
pub async fn reconcile(
    config: &AppConfig,
    persistence: &Persistence,
    name: Option<&str>,
) -> Result<Vec<Task>> {
    let mut tasks = Vec::new();
    for row in persistence.a2a_remote_tasks(name)? {
        if !row.terminal {
            let task = client(config, &row.remote)?.get(&row.task_id, None).await?;
            remember(persistence, &row.remote, &task)?;
            tasks.push(task);
        }
    }
    Ok(tasks)
}
pub async fn delegate(
    services: &crate::jobs::ParentServices,
    name: &str,
    text: &str,
    allowance: u64,
    plan_mode: bool,
) -> Result<(Task, u64)> {
    let policy = services.policy.read().unwrap().clone();
    let mode = services
        .approval_override
        .read()
        .unwrap()
        .unwrap_or(services.config.approval.mode);
    let sender = services.approval_sender.read().unwrap().clone();
    delegate_with(
        &Delegation {
            config: &services.config,
            persistence: &services.persistence,
            policy: &policy,
            agent: &services.agent_name,
            mode,
            approval: sender,
            plan_mode,
        },
        name,
        text,
        allowance,
    )
    .await
}

/// Everything remote delegation consults; nothing else of the parent is sent.
pub struct Delegation<'a> {
    pub config: &'a AppConfig,
    pub persistence: &'a Persistence,
    pub policy: &'a PolicyEngine,
    pub agent: &'a str,
    pub mode: ApprovalMode,
    pub approval:
        Option<tokio::sync::mpsc::UnboundedSender<crate::agent::output::ToolApprovalRequest>>,
    pub plan_mode: bool,
}

/// Returns the remote task and estimated tokens (remote usage is not reported).
pub async fn delegate_with(
    d: &Delegation<'_>,
    name: &str,
    text: &str,
    allowance: u64,
) -> Result<(Task, u64)> {
    delegation_allowed(d.policy, d.agent, name, d.plan_mode)?;
    let input_tokens = crate::persistence::usage::estimate_tokens(text.len()) as u64;
    if allowance <= input_tokens {
        bail!("A2A task exceeds its reserved token allowance");
    }
    if d.mode != ApprovalMode::AllowAll {
        let Some(sender) = d.approval.clone() else {
            bail!("A2A delegation requires explicit approval");
        };
        let (response, decision) = tokio::sync::oneshot::channel();
        sender.send(crate::agent::output::ToolApprovalRequest {
            tool_name: "a2a_delegate".into(), description: format!("Send task text to remote {name}"),
            arguments: serde_json::json!({"remote":name,"task":text,"reservedTokens":allowance}),
            cacheable: true,
            response,
        }).map_err(|_| anyhow::anyhow!("approval channel closed"))?;
        if !decision.await.unwrap_or(false) {
            bail!("A2A delegation was not approved");
        }
    }
    let client = client(d.config, name)?;
    let request = spec_ai_a2a::SendMessageRequest {
        message: spec_ai_a2a::Message::user(text),
        configuration: Some(spec_ai_a2a::SendConfiguration {
            return_immediately: true,
            ..Default::default()
        }),
        extra: Default::default(),
    };
    let StreamResponse::Task(mut task) = client.send(request).await? else {
        bail!("remote did not return a task");
    };
    remember(d.persistence, name, &task)?;
    let deadline = tokio::time::Instant::now()
        + std::time::Duration::from_secs(d.config.goals.task_timeout_secs.max(1));
    while !task.status.state.terminal() && !task.status.state.interrupted() {
        if tokio::time::Instant::now() >= deadline {
            let _ = client.cancel(&task.id).await;
            bail!("A2A task timed out; inspect saved remote task {}", task.id);
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        task = client.get(&task.id, None).await?;
        remember(d.persistence, name, &task)?;
    }
    let tokens = input_tokens
        .saturating_add(crate::persistence::usage::estimate_tokens(task.text().len()) as u64);
    Ok((task, tokens))
}

impl crate::cli::CliState {
    pub(crate) async fn handle_a2a(&mut self, arguments: &str) -> Result<String> {
        let mut args = arguments.split_whitespace();
        let operation = args.next().unwrap_or("agents");
        let name = args.next();
        if self.plan_mode_active && matches!(operation, "send" | "cancel") {
            return Ok("Denied: plan mode forbids remote A2A actions. Use /plan off.".into());
        }
        if operation == "agents" {
            let mut agents: Vec<_> = self.config.a2a.remotes.iter().collect();
            agents.sort_by_key(|(name, _)| *name);
            return Ok(if agents.is_empty() {
                "No A2A remotes configured.".into()
            } else {
                agents
                    .into_iter()
                    .map(|(name, remote)| format!("{name}: {}", remote.url))
                    .collect::<Vec<_>>()
                    .join("\n")
            });
        }
        if operation == "tasks" && name.is_none() {
            reconcile(&self.config, &self.persistence, None).await?;
            return Ok(self
                .persistence
                .a2a_remote_tasks(None)?
                .into_iter()
                .map(|t| format!("{} {} {}", t.remote, t.task_id, t.state))
                .collect::<Vec<_>>()
                .join("\n"));
        }
        let Some(name) = name else {
            return Ok("Usage: /a2a agents|card <name>|send <name> <text>|tasks [name]|cancel <name> <task-id>".into());
        };
        let client = client(&self.config, name)?;
        match operation {
            "card" => Ok(serde_json::to_string_pretty(&client.card().await?)?),
            "send" => {
                let text = args.collect::<Vec<_>>().join(" ");
                if text.is_empty() {
                    return Ok("Usage: /a2a send <name> <text>".into());
                }
                let policy = self
                    .agent
                    .job_services()
                    .map(|s| s.policy.read().unwrap().clone())
                    .unwrap_or(std::sync::Arc::new(PolicyEngine::load_from_persistence(
                        &self.persistence,
                    )?));
                delegation_allowed(
                    &policy,
                    &self.registry.active_name().unwrap_or_default(),
                    name,
                    self.plan_mode_active,
                )?;
                // This explicit user command approves sending precisely this text.
                let result = client
                    .send(spec_ai_a2a::SendMessageRequest {
                        message: spec_ai_a2a::Message::user(text),
                        configuration: Some(spec_ai_a2a::SendConfiguration {
                            return_immediately: true,
                            ..Default::default()
                        }),
                        extra: Default::default(),
                    })
                    .await?;
                if let StreamResponse::Task(task) = &result {
                    remember(&self.persistence, name, task)?;
                }
                Ok(serde_json::to_string_pretty(&result)?)
            },
            "tasks" => {
                reconcile(&self.config, &self.persistence, Some(name)).await?;
                Ok(serde_json::to_string_pretty(
                    &client
                        .list(spec_ai_a2a::ListTasksRequest {
                            include_artifacts: true,
                            ..Default::default()
                        })
                        .await?,
                )?)
            },
            "cancel" => {
                let Some(id) = args.next() else {
                    return Ok("Usage: /a2a cancel <name> <task-id>".into());
                };
                let task = client.cancel(id).await?;
                remember(&self.persistence, name, &task)?;
                Ok(serde_json::to_string_pretty(&task)?)
            },
            _ => Ok("Unknown A2A operation. Use /a2a agents|card|send|tasks|cancel.".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn plan_mode_and_policy_are_enforced_before_network() {
        let mut policy = PolicyEngine::new();
        assert!(delegation_allowed(&policy, "test", "remote", false).is_err());
        policy.add_rule(crate::policy::PolicyRule {
            agent: "*".into(),
            action: "a2a_delegate".into(),
            resource: "remote".into(),
            effect: crate::policy::PolicyEffect::Allow,
        });
        assert!(delegation_allowed(&policy, "test", "remote", false).is_ok());
        assert!(delegation_allowed(&policy, "test", "remote", true).is_err());
    }

    fn allow_remote() -> PolicyEngine {
        let mut policy = PolicyEngine::new();
        policy.add_rule(crate::policy::PolicyRule {
            agent: "*".into(),
            action: "a2a_delegate".into(),
            resource: "peer".into(),
            effect: crate::policy::PolicyEffect::Allow,
        });
        policy
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn coordinated_delegation_respects_budget_approval_and_plan_mode() -> Result<()> {
        let remote_store = Persistence::new(":memory:")?;
        let server = spec_ai_a2a::testing::spawn(
            remote_store,
            std::sync::Arc::new(spec_ai_a2a::testing::EchoExecutor),
        )
        .await?;
        // SAFETY: the variable name is unique to this test.
        unsafe { std::env::set_var("SPEC_AI_A2A_CORE_TEST_TOKEN", spec_ai_a2a::testing::ALICE) };
        let mut config = AppConfig::default();
        config.a2a.remotes.insert(
            "peer".into(),
            crate::config::A2aRemoteConfig {
                url: server.base.clone(),
                auth: Some("env:SPEC_AI_A2A_CORE_TEST_TOKEN".into()),
                api_key_header: None,
                description: None,
                timeout_secs: 20,
            },
        );
        let persistence = Persistence::new(":memory:")?;
        let policy = allow_remote();
        let mut d = Delegation {
            config: &config,
            persistence: &persistence,
            policy: &policy,
            agent: "test",
            mode: ApprovalMode::AllowAll,
            approval: None,
            plan_mode: false,
        };

        let (task, tokens) = delegate_with(&d, "peer", "summarize the file list", 1_000).await?;
        assert_eq!(task.status.state, TaskState::Completed);
        assert_eq!(task.text(), "echo: summarize the file list");
        assert!(
            tokens > 0 && tokens <= 1_000,
            "estimated usage stays within the reservation"
        );
        let saved = persistence.a2a_remote_tasks(Some("peer"))?;
        assert!(saved[0].terminal && saved[0].task_id == task.id);

        assert!(
            delegate_with(&d, "peer", "a long instruction text", 2)
                .await
                .unwrap_err()
                .to_string()
                .contains("allowance")
        );
        d.plan_mode = true;
        assert!(
            delegate_with(&d, "peer", "x", 1_000)
                .await
                .unwrap_err()
                .to_string()
                .contains("plan mode")
        );
        d.plan_mode = false;
        d.mode = ApprovalMode::Ask;
        assert!(
            delegate_with(&d, "peer", "x", 1_000)
                .await
                .unwrap_err()
                .to_string()
                .contains("approval")
        );
        let (sender, mut requests) =
            tokio::sync::mpsc::unbounded_channel::<crate::agent::output::ToolApprovalRequest>();
        tokio::spawn(async move {
            while let Some(request) = requests.recv().await {
                let _ = request
                    .response
                    .send(request.arguments["task"] == "approved text");
            }
        });
        d.approval = Some(sender);
        assert!(
            delegate_with(&d, "peer", "denied text", 1_000)
                .await
                .unwrap_err()
                .to_string()
                .contains("not approved")
        );
        assert_eq!(
            delegate_with(&d, "peer", "approved text", 1_000)
                .await?
                .0
                .status
                .state,
            TaskState::Completed
        );
        let other = PolicyEngine::new();
        d.policy = &other;
        assert!(
            delegate_with(&d, "peer", "approved text", 1_000)
                .await
                .unwrap_err()
                .to_string()
                .contains("policy")
        );
        assert_eq!(
            persistence.a2a_remote_tasks(Some("peer"))?.len(),
            2,
            "denied delegations never reach the remote"
        );
        Ok(())
    }
}
