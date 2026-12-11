use crate::agent::core::AgentCore;
use crate::agent::model::{
    GenerationConfig, ModelProvider, ModelResponse, ModelStreamItem, ProviderKind, ProviderMetadata,
};
use crate::config::{AgentProfile, ApprovalConfig, ApprovalMode, SafetyConfig};
use crate::persistence::Persistence;
use crate::policy::{PolicyEffect, PolicyEngine, PolicyRule};
use crate::tools::{Tool, ToolExecutionContext, ToolRegistry, ToolResult};
use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use futures::Stream;
use serde::Deserialize;
use serde_json::{Value, json};
use spec_ai_supervisor::worker::WorkerClient;
use std::pin::Pin;
use std::sync::Arc;

/// Dispatches internal roles before config, telemetry, DB or terminal startup.
/// Returns true only when the internal role has run to completion.
pub fn dispatch_internal_entry() -> Result<bool> {
    match std::env::args().nth(1).as_deref() {
        Some(spec_ai_supervisor::ENTRY_GUARDIAN) => {
            #[cfg(unix)]
            std::process::exit(spec_ai_supervisor::guardian::run());
            #[cfg(not(unix))]
            anyhow::bail!("managed jobs require macOS or Linux");
        },
        Some(spec_ai_supervisor::ENTRY_WORKER) => {
            #[cfg(unix)]
            {
                let (client, init) = WorkerClient::connect()?;
                let client = Arc::new(client);
                let runtime = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()?;
                match runtime.block_on(run_worker(
                    client.clone(),
                    init.body,
                    init.job_id.to_string(),
                )) {
                    Ok(summary) => client.finish(json!({"summary":summary}))?,
                    Err(e) => {
                        client.fail(e.to_string())?;
                        return Err(e);
                    },
                }
                Ok(true)
            }
            #[cfg(not(unix))]
            anyhow::bail!("managed jobs require macOS or Linux");
        },
        _ => Ok(false),
    }
}

async fn reply(client: &WorkerClient, body: Value) -> Result<Value> {
    let response = client.request(body).await?;
    if let Some(error) = response["error"].as_str() {
        return Err(anyhow!(error.to_string()));
    }
    response
        .get("ok")
        .cloned()
        .context("malformed parent reply")
}

struct ProxyProvider(Arc<WorkerClient>);
#[async_trait]
impl ModelProvider for ProxyProvider {
    fn records_usage(&self) -> bool {
        true
    }
    async fn generate(&self, prompt: &str, config: &GenerationConfig) -> Result<ModelResponse> {
        Ok(serde_json::from_value(
            reply(
                &self.0,
                json!({"op":"model","prompt":prompt,"config":config}),
            )
            .await?,
        )?)
    }
    async fn stream(
        &self,
        prompt: &str,
        config: &GenerationConfig,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ModelStreamItem>> + Send>>> {
        let response = self.generate(prompt, config).await?;
        Ok(Box::pin(futures::stream::iter(vec![Ok(
            ModelStreamItem::Content(response.content),
        )])))
    }
    fn metadata(&self) -> ProviderMetadata {
        ProviderMetadata {
            name: "parent-proxy".into(),
            supported_models: vec![],
            supports_streaming: false,
        }
    }
    fn kind(&self) -> ProviderKind {
        ProviderKind::Mock
    }
}

#[derive(Deserialize)]
struct ToolDefinition {
    name: String,
    description: String,
    parameters: Value,
}
struct ProxyTool {
    definition: ToolDefinition,
    client: Arc<WorkerClient>,
}
#[async_trait]
impl Tool for ProxyTool {
    fn name(&self) -> &str {
        &self.definition.name
    }
    fn description(&self) -> &str {
        &self.definition.description
    }
    fn parameters(&self) -> Value {
        self.definition.parameters.clone()
    }
    async fn execute(&self, args: Value) -> Result<ToolResult> {
        self.execute_with_context(args, Default::default()).await
    }
    async fn execute_with_context(
        &self,
        args: Value,
        context: ToolExecutionContext,
    ) -> Result<ToolResult> {
        Ok(serde_json::from_value(reply(&self.client, json!({"op":"tool","name":self.name(),"args":args,"invocation_key":context.invocation_key})).await?)?)
    }
}

#[derive(Deserialize)]
struct Init {
    profile: AgentProfile,
    safety: SafetyConfig,
    task: String,
    context: Vec<String>,
    tools: Vec<ToolDefinition>,
}
async fn run_worker(client: Arc<WorkerClient>, body: Value, job_id: String) -> Result<String> {
    let init: Init = serde_json::from_value(body)?;
    let registry = Arc::new(ToolRegistry::new());
    for definition in init.tools {
        registry.register(Arc::new(ProxyTool {
            definition,
            client: client.clone(),
        }));
    }
    let mut policy = PolicyEngine::new();
    policy.add_rule(PolicyRule {
        agent: "*".into(),
        action: "tool_call".into(),
        resource: "*".into(),
        effect: PolicyEffect::Allow,
    });
    let mut core = AgentCore::new(
        init.profile,
        Arc::new(ProxyProvider(client.clone())),
        None,
        Persistence::new(":memory:")?,
        format!("worker:{job_id}"),
        Some("worker".into()),
        registry,
        Arc::new(policy),
        false,
        vec![],
    );
    core.set_safety_config(init.safety);
    core.set_approval_override(Some(ApprovalMode::Allow)); // Actual approvals are always enforced by the parent.
    let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
    core.set_event_sender(Some(sender));
    let event_client = client.clone();
    let pump = tokio::spawn(async move {
        while let Some(event) = events.recv().await {
            event_client.event(serde_json::to_value(event)?)?;
        }
        Ok::<_, anyhow::Error>(())
    });
    let output = core
        .run_step(&format!(
            "Explicit context:\n{}\n\nTask:\n{}",
            init.context.join("\n"),
            init.task
        ))
        .await;
    core.set_event_sender(None);
    pump.await??;
    let output = output?;
    if output
        .finish_reason
        .as_deref()
        .is_some_and(|s| s.starts_with("safety_limit:"))
    {
        anyhow::bail!("worker stopped at {}", output.finish_reason.unwrap());
    }
    Ok(output.response)
}
