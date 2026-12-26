use super::*;
use crate::agent::model::{ModelResponse, ProviderKind, ProviderMetadata, ToolCall};
use crate::agent::providers::MockProvider;
use crate::config::{AgentProfile, ApprovalConfig, ApprovalMode, SafetyConfig};
use crate::embeddings::{EmbeddingsClient, EmbeddingsService};
use crate::policy::{PolicyEffect, PolicyRule};
use crate::tools::builtin::{EchoTool, GenerateCodeTool};
use crate::tools::{Tool, ToolExecutionContext};
use async_trait::async_trait;
use futures::stream;
use tempfile::tempdir;

#[path = "phase4_tests.rs"]
mod phase4;
#[path = "phase6_tests.rs"]
mod phase6;

struct ProjectProvider {
    path: std::path::PathBuf,
}

struct MultiStepProvider;

#[cfg(feature = "openai")]
struct ValidationFailureProvider {
    calls: std::sync::atomic::AtomicUsize,
    failures: usize,
    code: &'static str,
    call_tool: bool,
}

#[cfg(feature = "openai")]
#[async_trait]
impl ModelProvider for ValidationFailureProvider {
    async fn generate(&self, prompt: &str, _: &GenerationConfig) -> Result<ModelResponse> {
        let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if call < self.failures {
            return Err(async_openai::error::OpenAIError::ApiError(
                async_openai::error::ApiErrorResponse {
                    status_code: "400".parse().unwrap(),
                    api_error: async_openai::error::ApiError {
                        message: "Tool call validation failed: unregistered function".into(),
                        r#type: Some("invalid_request_error".into()),
                        param: None,
                        code: Some(self.code.into()),
                    },
                },
            )
            .into());
        }
        if self.failures > 0 {
            assert!(prompt.contains("TOOL_VALIDATION_ERROR"));
            assert!(prompt.contains("exact"));
        }
        let pending = self.call_tool
            && !prompt.contains("TOOL_RESULT from echo:")
            && !prompt.contains("TOOL_ERROR:");
        Ok(ModelResponse {
            content: "Checked.".into(),
            model: "validation-test".into(),
            usage: None,
            reasoning: None,
            finish_reason: Some(if pending { "tool_calls" } else { "stop" }.into()),
            tool_calls: pending.then(|| {
                vec![ToolCall {
                    id: "corrected-call".into(),
                    function_name: "echo".into(),
                    arguments: json!({"message":"verified"}),
                }]
            }),
        })
    }
    async fn stream(
        &self,
        _: &str,
        _: &GenerationConfig,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ModelStreamItem>> + Send>>> {
        anyhow::bail!("not used")
    }
    fn metadata(&self) -> ProviderMetadata {
        MultiStepProvider.metadata()
    }
    fn kind(&self) -> ProviderKind {
        ProviderKind::OpenAI
    }
}

#[cfg(feature = "openai")]
#[tokio::test]
async fn tool_validation_recovery_is_bounded_and_budgeted() {
    for (failures, code, budget, expected_calls, success) in [
        (2, "tool_use_failed", 10, 3, true),
        (10, "tool_use_failed", 10, 3, false),
        (10, "invalid_api_key", 10, 1, false),
        (10, "tool_use_failed", 1, 1, true),
    ] {
        let (mut agent, _dir) = create_test_agent("validation-recovery");
        let provider = Arc::new(ValidationFailureProvider {
            calls: std::sync::atomic::AtomicUsize::new(0),
            failures,
            code,
            call_tool: false,
        });
        agent.provider = provider.clone();
        agent.set_safety_config(SafetyConfig {
            max_model_calls_per_run: budget,
            ..SafetyConfig::default()
        });
        let result = agent.run_step("Hello").await;
        assert_eq!(result.is_ok(), success, "{result:?}");
        assert_eq!(
            provider.calls.load(std::sync::atomic::Ordering::SeqCst),
            expected_calls
        );
        if let Ok(output) = result {
            assert!(output.tool_invocations.is_empty());
            if budget == 1 {
                // The existing budget counts the blocked reservation too.
                assert_eq!(output.safety.model_calls, 2);
                assert!(output.finish_reason.unwrap().contains("safety"));
            } else {
                assert_eq!(output.safety.model_calls, expected_calls);
                assert_eq!(output.response, "Checked.");
            }
        }
    }
}

#[cfg(feature = "openai")]
#[tokio::test]
async fn corrected_tool_call_still_requires_explicit_approval() {
    for approved in [false, true] {
        let (mut agent, _dir) = create_test_agent("corrected-approval");
        let provider = Arc::new(ValidationFailureProvider {
            calls: std::sync::atomic::AtomicUsize::new(0),
            failures: 1,
            code: "tool_use_failed",
            call_tool: true,
        });
        agent.provider = provider.clone();
        agent.tool_registry.register(Arc::new(EchoTool::new()));
        agent.set_approval_override(Some(ApprovalMode::Ask));
        let (tx, mut rx) = mpsc::unbounded_channel();
        agent.set_approval_sender(Some(tx));
        let approve = async {
            let request = rx.recv().await.unwrap();
            assert_eq!(request.tool_name, "echo");
            assert_eq!(request.arguments["message"], "verified");
            assert_eq!(provider.calls.load(std::sync::atomic::Ordering::SeqCst), 2);
            request.response.send(approved).unwrap();
        };
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            tokio::join!(agent.run_step("Check the task"), approve)
        })
        .await
        .unwrap();
        let output = result.unwrap();
        assert_eq!(output.tool_invocations.len(), 1);
        assert_eq!(output.tool_invocations[0].success, approved);
        assert_eq!(provider.calls.load(std::sync::atomic::Ordering::SeqCst), 3);
        assert!(rx.try_recv().is_err());
    }
}

#[cfg(feature = "openai")]
struct GroqToolUseFailureProvider {
    calls: std::sync::atomic::AtomicUsize,
    failures: usize,
    wrap_context: bool,
}

#[cfg(feature = "openai")]
impl GroqToolUseFailureProvider {
    fn tool_use_failed_error(&self) -> anyhow::Error {
        let err: anyhow::Error = async_openai::error::OpenAIError::ApiError(
            async_openai::error::ApiErrorResponse {
                status_code: "400".parse().unwrap(),
                api_error: async_openai::error::ApiError {
                    message: "Failed to call a function. Please adjust your prompt. See 'failed_generation' for more details.".into(),
                    r#type: Some("invalid_request_error".into()),
                    param: None,
                    code: Some("tool_use_failed".into()),
                },
            },
        )
        .into();
        if self.wrap_context {
            err.context("OpenAI API error")
        } else {
            err
        }
    }
}

#[cfg(feature = "openai")]
#[async_trait]
impl ModelProvider for GroqToolUseFailureProvider {
    async fn generate(&self, prompt: &str, _: &GenerationConfig) -> Result<ModelResponse> {
        let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if call < self.failures {
            return Err(self.tool_use_failed_error());
        }
        if self.failures > 0 {
            assert!(prompt.contains("TOOL_VALIDATION_ERROR"), "{prompt}");
            assert!(prompt.contains("valid, properly escaped JSON"), "{prompt}");
            assert!(prompt.contains("file_write"), "{prompt}");
        }
        Ok(ModelResponse {
            content: "Recovered.".into(),
            model: "openai/gpt-oss-120b".into(),
            usage: None,
            reasoning: None,
            finish_reason: Some("stop".into()),
            tool_calls: None,
        })
    }

    async fn stream(
        &self,
        prompt: &str,
        _: &GenerationConfig,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ModelStreamItem>> + Send>>> {
        let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if call < self.failures {
            return Err(self.tool_use_failed_error());
        }
        if self.failures > 0 {
            assert!(prompt.contains("TOOL_VALIDATION_ERROR"), "{prompt}");
            assert!(prompt.contains("valid, properly escaped JSON"), "{prompt}");
        }
        Ok(Box::pin(stream::iter(vec![
            Ok(ModelStreamItem::Content("Stream recovered.".into())),
            Ok(ModelStreamItem::FinishReason("stop".into())),
        ])))
    }

    fn metadata(&self) -> ProviderMetadata {
        MultiStepProvider.metadata()
    }

    fn kind(&self) -> ProviderKind {
        ProviderKind::OpenAI
    }
}

#[cfg(feature = "openai")]
#[tokio::test]
async fn groq_tool_use_failed_retries_non_streaming_and_streaming_paths() {
    use futures::StreamExt;

    // Non-streaming with wrapped context and Groq's "Failed to call a function" message.
    let (mut agent, _dir) = create_test_agent("groq-non-stream-retry");
    let provider = Arc::new(GroqToolUseFailureProvider {
        calls: std::sync::atomic::AtomicUsize::new(0),
        failures: 2,
        wrap_context: true,
    });
    agent.provider = provider.clone();
    let output = agent.run_step("Edit file").await.unwrap();
    assert_eq!(output.response, "Recovered.");
    assert_eq!(provider.calls.load(std::sync::atomic::Ordering::SeqCst), 3);

    // Streaming path recovers within the 2-retry bound.
    let (mut agent, _dir) = create_test_agent("groq-stream-retry-ok");
    let provider = Arc::new(GroqToolUseFailureProvider {
        calls: std::sync::atomic::AtomicUsize::new(0),
        failures: 2,
        wrap_context: true,
    });
    agent.provider = provider.clone();
    let mut stream = agent.run_step_streaming("Edit file").await.unwrap();
    let mut text = String::new();
    while let Some(item) = stream.next().await {
        if let Ok(ModelStreamItem::Content(chunk)) = item {
            text.push_str(&chunk);
        }
    }
    assert_eq!(text, "Stream recovered.");
    assert_eq!(provider.calls.load(std::sync::atomic::Ordering::SeqCst), 3);

    // Streaming path stops retrying after 2 retries (3 total attempts).
    let (mut agent, _dir) = create_test_agent("groq-stream-retry-exhausted");
    let provider = Arc::new(GroqToolUseFailureProvider {
        calls: std::sync::atomic::AtomicUsize::new(0),
        failures: 5,
        wrap_context: false,
    });
    agent.provider = provider.clone();
    assert!(agent.run_step_streaming("Edit file").await.is_err());
    assert_eq!(provider.calls.load(std::sync::atomic::Ordering::SeqCst), 3);
}

#[async_trait]
impl ModelProvider for MultiStepProvider {
    async fn generate(&self, prompt: &str, _: &GenerationConfig) -> Result<ModelResponse> {
        let step = prompt.matches("TOOL_RESULT from echo:").count();
        let pending = step < 8;
        Ok(ModelResponse {
            content: if pending { "" } else { "Eight steps checked." }.into(),
            model: "multi-step-test".into(),
            usage: None,
            reasoning: None,
            finish_reason: Some(if pending { "tool_calls" } else { "stop" }.into()),
            tool_calls: pending.then(|| {
                vec![ToolCall {
                    id: format!("step-{step}"),
                    function_name: "echo".into(),
                    arguments: json!({"message":format!("Step {step}")}),
                }]
            }),
        })
    }
    async fn stream(
        &self,
        _: &str,
        _: &GenerationConfig,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ModelStreamItem>> + Send>>> {
        anyhow::bail!("Use the tool-capable generation API")
    }
    fn metadata(&self) -> ProviderMetadata {
        ProviderMetadata {
            name: "multi-step-test".into(),
            supported_models: vec![],
            supports_streaming: false,
        }
    }
    fn kind(&self) -> ProviderKind {
        ProviderKind::Mock
    }
}

#[tokio::test]
async fn shipped_coding_profile_allows_complete_multi_step_projects() {
    let config: crate::config::AppConfig = toml::from_str(include_str!(
        "../../../../../utilities/container/spec-ai.groq.toml"
    ))
    .unwrap();
    config.safety.validate().unwrap();
    assert!(config.safety.enabled);
    assert_eq!(config.approval.mode, ApprovalMode::Ask);
    let (mut agent, _dir) = create_test_agent("multi-step-project");
    agent.provider = Arc::new(MultiStepProvider);
    agent.tool_registry.register(Arc::new(EchoTool::new()));
    agent.set_safety_config(config.safety);
    agent.set_approval_override(Some(ApprovalMode::Allow));
    let output = agent
        .run_step("Build a project through eight checked steps.")
        .await
        .unwrap();
    assert_eq!(output.response, "Eight steps checked.");
    assert_eq!(output.tool_invocations.len(), 8);
    assert_eq!(output.safety.model_calls, 9);
}

#[async_trait]
impl ModelProvider for ProjectProvider {
    async fn generate(&self, prompt: &str, _: &GenerationConfig) -> Result<ModelResponse> {
        let pending = !prompt.contains("TOOL_RESULT") && !prompt.contains("TOOL_ERROR");
        Ok(ModelResponse {
            content: if pending { "Creating files." } else { "App created and checked." }.into(),
            model: "project-test".into(),
            usage: None,
            finish_reason: Some(if pending { "tool_calls" } else { "stop" }.into()),
            tool_calls: pending.then(|| vec![
                ToolCall {
                    id: "write".into(),
                    function_name: "file_write".into(),
                    arguments: json!({"path": self.path, "content": "export default function App() { return <h1>Hello</h1>; }\n"}),
                },
                ToolCall {
                    id: "check".into(),
                    function_name: "shell".into(),
                    arguments: json!({"command": "test -s App.jsx && printf checked", "working_dir": self.path.parent()}),
                },
            ]),
            reasoning: None,
        })
    }

    async fn stream(
        &self,
        _: &str,
        _: &GenerationConfig,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ModelStreamItem>> + Send>>> {
        Ok(Box::pin(stream::iter(vec![Ok(ModelStreamItem::Content(
            "Chat-only example".into(),
        ))])))
    }

    fn metadata(&self) -> ProviderMetadata {
        ProviderMetadata {
            name: "project-test".into(),
            supported_models: vec![],
            supports_streaming: true,
        }
    }
    fn kind(&self) -> ProviderKind {
        ProviderKind::Mock
    }
}

#[tokio::test]
async fn interactive_run_streams_and_executes_project_tools() {
    let (mut agent, dir) = create_test_agent("project-tools");
    let path = dir.path().join("App.jsx");
    agent.provider = Arc::new(ProjectProvider { path: path.clone() });
    agent.tool_registry.register(Arc::new(
        crate::tools::builtin::FileWriteTool::with_service(Arc::new(
            crate::files::FileService::new(Some(dir.path().to_path_buf()), None),
        )),
    ));
    agent
        .tool_registry
        .register(Arc::new(crate::tools::builtin::ShellTool::new()));
    agent.set_approval_override(Some(ApprovalMode::Allow));
    let (tx, mut rx) = mpsc::unbounded_channel();
    agent.set_event_sender(Some(tx));
    let output = agent
        .run_step("Create a React app in the workspace and check its files.")
        .await
        .unwrap();
    assert!(path.is_file());
    assert_eq!(output.tool_invocations.len(), 2);
    assert!(output.tool_invocations.iter().all(|t| t.success));
    assert_eq!(output.response, "App created and checked.");
    let mut streamed = false;
    while let Ok(event) = rx.try_recv() {
        streamed |= serde_json::to_value(event).unwrap()["type"] == "message.delta";
    }
    assert!(
        streamed,
        "interactive tool execution must retain incremental output"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn execute_tool_streams_shell_output_between_call_and_result() {
    for approval in [ApprovalMode::Allow, ApprovalMode::Deny] {
        let (mut agent, _dir) = create_test_agent("tool-output-events");
        agent
            .tool_registry
            .register(Arc::new(crate::tools::builtin::ShellTool::new()));
        agent.set_approval_override(Some(approval));
        let (tx, mut rx) = mpsc::unbounded_channel();
        agent.set_event_sender(Some(tx));
        let args = json!({"command": "echo one; echo two >&2", "shell": "/bin/sh"});
        let result = agent
            .execute_tool("run-output", "shell", &args, None)
            .await
            .unwrap();
        let mut kinds = Vec::new();
        let mut chunks = Vec::new();
        while let Ok(event) = rx.try_recv() {
            match &event {
                RunEvent::ToolOutput {
                    run_id,
                    tool_name,
                    chunk,
                    ..
                } => {
                    assert_eq!(run_id, "run-output");
                    assert_eq!(tool_name, "shell");
                    chunks.push(chunk.clone());
                },
                RunEvent::ApprovalRequested { .. } | RunEvent::ApprovalDecision { .. } => continue,
                _ => {},
            }
            kinds.push(serde_json::to_value(&event).unwrap()["type"].clone());
        }
        if approval == ApprovalMode::Allow {
            assert!(result.success);
            assert_eq!(
                kinds,
                ["tool.call", "tool.output", "tool.output", "tool.result"]
            );
            chunks.sort();
            assert_eq!(chunks, ["one", "two"]);
        } else {
            assert!(!result.success);
            assert_eq!(kinds, ["tool.call", "tool.result"]);
        }
    }
}

#[tokio::test]
async fn frontend_approvals_gate_file_and_shell_tools_and_fail_closed() {
    for approve in [true, false] {
        let (mut agent, dir) = create_test_agent("project-approval");
        let path = dir.path().join("App.jsx");
        agent.provider = Arc::new(ProjectProvider { path: path.clone() });
        agent.tool_registry.register(Arc::new(
            crate::tools::builtin::FileWriteTool::with_service(Arc::new(
                crate::files::FileService::new(Some(dir.path().to_path_buf()), None),
            )),
        ));
        agent
            .tool_registry
            .register(Arc::new(crate::tools::builtin::ShellTool::new()));
        agent.set_approval_override(Some(ApprovalMode::Ask));
        let (tx, mut rx) = mpsc::unbounded_channel();
        agent.set_approval_sender(Some(tx));
        let decisions = tokio::spawn(async move {
            for name in ["file_write", "shell"] {
                let request = rx.recv().await.unwrap();
                assert_eq!(request.tool_name, name);
                request.response.send(approve).unwrap();
            }
        });
        let output = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            agent.run_step("Create a React app and check its files."),
        )
        .await
        .unwrap()
        .unwrap();
        decisions.await.unwrap();
        assert_eq!(path.is_file(), approve);
        assert_eq!(output.tool_invocations.len(), 2);
        assert!(output.tool_invocations.iter().all(|t| t.success == approve));
        assert_eq!(
            output.safety.model_calls, 2,
            "a denial must not force repeated model requests"
        );
    }
    let (agent, _dir) = create_test_agent("closed-approval");
    agent.tool_registry.register(Arc::new(EchoTool::new()));
    let mut agent = agent;
    let (tx, rx) = mpsc::unbounded_channel();
    drop(rx);
    agent.set_approval_sender(Some(tx));
    agent.set_approval_override(Some(ApprovalMode::Ask));
    assert!(
        !agent
            .execute_tool("closed", "echo", &json!({"message":"test"}), None)
            .await
            .unwrap()
            .success
    );
}

/// Returns one `file_write` call, then finishes, recording each prompt it receives.
struct RecordingWriteProvider {
    path: std::path::PathBuf,
    prompts: std::sync::Mutex<Vec<String>>,
}

#[async_trait]
impl ModelProvider for RecordingWriteProvider {
    async fn generate(&self, prompt: &str, _: &GenerationConfig) -> Result<ModelResponse> {
        let mut prompts = self.prompts.lock().unwrap();
        prompts.push(prompt.to_string());
        let first = prompts.len() == 1;
        Ok(ModelResponse {
            content: if first { "" } else { "Done." }.into(),
            model: "recording-write-test".into(),
            usage: None,
            reasoning: None,
            finish_reason: Some(if first { "tool_calls" } else { "stop" }.into()),
            tool_calls: first.then(|| {
                vec![ToolCall {
                    id: "write-1".into(),
                    function_name: "file_write".into(),
                    arguments: json!({
                        "path": self.path,
                        "content": "print('IRIS_SCRIPT_V1_MARKER')\n",
                    }),
                }]
            }),
        })
    }
    async fn stream(
        &self,
        _: &str,
        _: &GenerationConfig,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ModelStreamItem>> + Send>>> {
        anyhow::bail!("Use the tool-capable generation API")
    }
    fn metadata(&self) -> ProviderMetadata {
        MultiStepProvider.metadata()
    }
    fn kind(&self) -> ProviderKind {
        ProviderKind::Mock
    }
}

#[tokio::test]
async fn follow_up_prompt_includes_the_tool_call_that_produced_each_result() {
    let (mut agent, dir) = create_test_agent("tool-call-context");
    let path = dir.path().join("train_iris.py");
    let provider = Arc::new(RecordingWriteProvider {
        path: path.clone(),
        prompts: std::sync::Mutex::new(Vec::new()),
    });
    agent.provider = provider.clone();
    agent.tool_registry.register(Arc::new(
        crate::tools::builtin::FileWriteTool::with_service(Arc::new(
            crate::files::FileService::new(Some(dir.path().to_path_buf()), None),
        )),
    ));
    agent.set_approval_override(Some(ApprovalMode::Allow));

    let output = agent.run_step("Write the Iris script.").await.unwrap();
    assert!(path.is_file());
    assert_eq!(output.tool_invocations.len(), 1);

    let prompts = provider.prompts.lock().unwrap();
    assert_eq!(prompts.len(), 2);
    // file_write only reports bytes written, so without its arguments the model
    // cannot tell what it already wrote and tends to rewrite the same file.
    assert!(
        prompts[1].contains("IRIS_SCRIPT_V1_MARKER"),
        "follow-up prompt must show the arguments of the call that produced the result:\n{}",
        prompts[1]
    );
}
#[derive(Debug)]
struct FailingProvider;
#[async_trait]
impl ModelProvider for FailingProvider {
    async fn generate(&self, _: &str, _: &GenerationConfig) -> Result<ModelResponse> {
        anyhow::bail!("test provider failure")
    }
    async fn stream(
        &self,
        _: &str,
        _: &GenerationConfig,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ModelStreamItem>> + Send>>> {
        anyhow::bail!("test stream failure")
    }
    fn metadata(&self) -> ProviderMetadata {
        ProviderMetadata {
            name: "Failing".into(),
            supported_models: vec![],
            supports_streaming: true,
        }
    }
    fn kind(&self) -> ProviderKind {
        ProviderKind::Mock
    }
}
#[tokio::test]
async fn cortex_records_provider_errors_and_safety_stops() {
    let (mut agent, _dir) = create_test_agent("cortex-error");
    install_fake_cortex(
        &mut agent,
        crate::config::agent::CortexMode::Observe,
        false,
        0.9,
    );
    agent.provider = Arc::new(FailingProvider);
    assert!(agent.run_step("alpha").await.is_err());
    assert!(agent.cortex_record().unwrap().outcome.provider_error);
    assert!(agent.cortex_record().unwrap().reward < 0.0);
    assert!(agent.run_step_streaming("beta").await.is_err());
    assert!(agent.cortex_record().unwrap().outcome.provider_error);
    let (mut agent, _dir) = create_repeating_tool_agent(
        "cortex-safety",
        SafetyConfig {
            max_repeated_tool_calls: 1,
            ..Default::default()
        },
    );
    install_fake_cortex(
        &mut agent,
        crate::config::agent::CortexMode::Observe,
        false,
        0.9,
    );
    agent.run_step("use the echo tool").await.unwrap();
    assert!(agent.cortex_record().unwrap().outcome.safety_stop);
}

#[tokio::test]
async fn cortex_unhealthy_advise_preserves_fast_heuristic() {
    let (mut agent, _dir) =
        create_fast_reasoning_agent("unhealthy", "Answer: Entities.\nConfidence: 0.9");
    install_fake_cortex(
        &mut agent,
        crate::config::agent::CortexMode::Advise,
        false,
        0.9,
    );
    agent.cortex = Some(cortex::CortexSidecar::with_backend(
        crate::config::agent::CortexMode::Advise,
        crate::config::agent::CortexConfig {
            timeout_ms: 100,
            ..Default::default()
        },
        Box::new(FakeCortex {
            signals: spec_ai_neocortex::CortexSignals::unhealthy(2),
        }),
    ));
    let output = agent
        .run_step("Extract the entities mentioned in this string.")
        .await
        .unwrap();
    assert!(output.finish_reason.unwrap().starts_with("fast_model"));
    assert_eq!(agent.cortex_recall_limits(), (5, 3));
}

#[derive(Clone)]
struct CountingEmbeddingsService(Arc<std::sync::atomic::AtomicUsize>);
#[async_trait]
impl EmbeddingsService for CountingEmbeddingsService {
    async fn create_embeddings(&self, _: &str, inputs: Vec<String>) -> Result<Vec<Vec<f32>>> {
        self.0
            .fetch_add(inputs.len(), std::sync::atomic::Ordering::SeqCst);
        Ok(inputs
            .into_iter()
            .map(|input| keyword_embedding(&input))
            .collect())
    }
}
#[tokio::test]
async fn cortex_reuses_query_embedding_for_recall_and_user_storage() {
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (mut agent, _dir) = create_test_agent("embedding-reuse");
    install_fake_cortex(
        &mut agent,
        crate::config::agent::CortexMode::Observe,
        false,
        0.9,
    );
    agent.embeddings_client = Some(EmbeddingsClient::with_service(
        "counting",
        Arc::new(CountingEmbeddingsService(calls.clone())),
    ));
    agent.run_step("alpha first").await.unwrap();
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    agent.run_step("beta next").await.unwrap();
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 4);
}

struct FakeListingTool;
#[async_trait]
impl Tool for FakeListingTool {
    fn name(&self) -> &str {
        "shell"
    }
    fn description(&self) -> &str {
        "Deterministic test directory listing"
    }
    fn parameters(&self) -> Value {
        json!({})
    }
    async fn execute(&self, _: Value) -> Result<ToolResult> {
        Ok(ToolResult::success("alpha.txt"))
    }
}

#[derive(Clone)]
struct FakeCortex {
    signals: spec_ai_neocortex::CortexSignals,
}
impl cortex::CortexBackend for FakeCortex {
    fn observe(&mut self, _: &[f32]) -> spec_ai_neocortex::CortexSignals {
        self.signals.clone()
    }
    fn reward(&mut self, _: f32) {}
    fn train_route(&mut self, _: usize) {}
    fn save(&self, _: &Path) -> Result<()> {
        Ok(())
    }
}
fn install_fake_cortex(
    agent: &mut AgentCore,
    mode: crate::config::agent::CortexMode,
    fast: bool,
    novelty: f32,
) {
    let signals = spec_ai_neocortex::CortexSignals {
        healthy: true,
        route_probs: if fast {
            vec![0.99, 0.01]
        } else {
            vec![0.01, 0.99]
        },
        novelty,
        population_rate_hz: 10.0,
        active_fraction: 0.5,
        latency_ms: 0.1,
    };
    let config = crate::config::agent::CortexConfig {
        timeout_ms: 100,
        route_with_cortex: true,
        recall_with_novelty: true,
        ..Default::default()
    };
    agent.cortex = Some(cortex::CortexSidecar::with_backend(
        mode,
        config,
        Box::new(FakeCortex { signals }),
    ));
    agent.embeddings_client = Some(test_embeddings_client());
    agent.profile.cortex_mode = mode;
}

fn comparable_output(output: AgentOutput) -> Vec<u8> {
    let mut value = serde_json::to_value(output).unwrap();
    // Runs have wall-clock IDs; message IDs are deterministic in each fresh DB.
    value.as_object_mut().unwrap().remove("run_id");
    value.as_object_mut().unwrap().remove("cortex");
    serde_json::to_vec(&value).unwrap()
}

#[tokio::test]
async fn cortex_observe_outputs_match_off_main_and_fast() {
    use crate::config::agent::CortexMode;
    let (mut off, _a) = create_test_agent_with_embeddings("gate", Some(test_embeddings_client()));
    off.cortex = None;
    off.profile.cortex_mode = CortexMode::Off;
    let (mut observe, _b) =
        create_test_agent_with_embeddings("gate", Some(test_embeddings_client()));
    install_fake_cortex(&mut observe, CortexMode::Observe, true, 0.99);
    for input in ["alpha hello", "beta follow up", "alpha again"] {
        assert_eq!(
            comparable_output(off.run_step(input).await.unwrap()),
            comparable_output(observe.run_step(input).await.unwrap())
        );
        assert_eq!(observe.cortex_record().unwrap().chosen_route, "main");
    }
    for fast_output in [
        "Answer: Entities.\nConfidence: 0.9",
        "Answer: Unsure.\nConfidence: 0.2",
    ] {
        let (mut off, _a) = create_fast_reasoning_agent("fast-gate", fast_output);
        let (mut observe, _b) = create_fast_reasoning_agent("fast-gate", fast_output);
        off.embeddings_client = Some(test_embeddings_client());
        install_fake_cortex(&mut observe, CortexMode::Observe, false, 0.99);
        let input = "Extract the entities mentioned in this string.";
        assert_eq!(
            comparable_output(off.run_step(input).await.unwrap()),
            comparable_output(observe.run_step(input).await.unwrap())
        );
        assert!(observe.cortex_record().is_some());
    }
}

#[tokio::test]
async fn cortex_advise_controls_route_and_recall() {
    use crate::config::agent::CortexMode;
    let (mut agent, _dir) =
        create_fast_reasoning_agent("advise", "Answer: Entities.\nConfidence: 0.9");
    install_fake_cortex(&mut agent, CortexMode::Advise, false, 0.99);
    let output = agent
        .run_step("Extract the entities mentioned in this string.")
        .await
        .unwrap();
    assert_eq!(output.finish_reason.as_deref(), Some("stop"));
    assert_eq!(agent.cortex_record().unwrap().chosen_route, "main");
    assert_eq!(
        output.cortex.as_ref().map(|c| c.chosen_route.as_str()),
        Some("main")
    );
    assert_eq!(agent.cortex_recall_limits(), (10, 4));
    install_fake_cortex(&mut agent, CortexMode::Advise, true, 0.1);
    let output = agent
        .run_step("Extract the entities mentioned in this string.")
        .await
        .unwrap();
    assert!(output.finish_reason.unwrap().starts_with("fast_model"));
    assert_eq!(agent.cortex_record().unwrap().route_label, Some(0));
    assert_eq!(agent.cortex_recall_limits(), (5, 3));
}

#[tokio::test]
async fn cortex_auto_tool_and_streaming_finalize_are_recorded() {
    use crate::config::agent::CortexMode;
    let (mut agent, _dir) = create_echo_tool_agent_with_approval(
        "cortex-auto",
        ApprovalConfig {
            mode: ApprovalMode::Allow,
            ..Default::default()
        },
        Arc::new(MockProvider::new("unused")),
    );
    install_fake_cortex(&mut agent, CortexMode::Observe, false, 0.9);
    agent.profile.enable_graph = true;
    agent.profile.allowed_tools = Some(vec!["shell".into()]);
    agent.tool_registry.register(Arc::new(FakeListingTool));
    let output = agent
        .run_step("list files in this directory")
        .await
        .unwrap();
    assert_eq!(output.finish_reason.as_deref(), Some("auto_tool"));
    let record = agent.cortex_record().unwrap();
    assert_eq!(record.chosen_route, "auto_tool");
    assert_eq!(record.outcome.tool_successes, 1);
    let (mut off, _off_dir) = create_echo_tool_agent_with_approval(
        "cortex-auto",
        ApprovalConfig {
            mode: ApprovalMode::Allow,
            ..Default::default()
        },
        Arc::new(MockProvider::new("unused")),
    );
    off.embeddings_client = Some(test_embeddings_client());
    off.profile.enable_graph = true;
    off.profile.allowed_tools = Some(vec!["shell".into()]);
    off.tool_registry.register(Arc::new(FakeListingTool));
    assert_eq!(
        comparable_output(output),
        comparable_output(off.run_step("list files in this directory").await.unwrap())
    );

    let (mut agent, _dir) = create_test_agent("cortex-stream");
    install_fake_cortex(&mut agent, CortexMode::Observe, false, 0.9);
    let _stream = agent.run_step_streaming("alpha hello").await.unwrap();
    let output = agent
        .finalize_streaming_step("stream response", None, Some("stop".into()))
        .await
        .unwrap();
    assert_eq!(agent.cortex_record().unwrap().chosen_route, "main");
    let (mut off, _off_dir) =
        create_test_agent_with_embeddings("cortex-stream", Some(test_embeddings_client()));
    off.cortex = None;
    let _stream = off.run_step_streaming("alpha hello").await.unwrap();
    let off_output = off
        .finalize_streaming_step("stream response", None, Some("stop".into()))
        .await
        .unwrap();
    assert_eq!(comparable_output(output), comparable_output(off_output));
}

#[tokio::test]
async fn cortex_without_embeddings_is_effectively_off() {
    let (agent, _dir) = create_test_agent("no-embeddings");
    assert_eq!(
        agent.profile.cortex_mode,
        crate::config::agent::CortexMode::Advise
    );
    assert!(agent.cortex.is_none());
}

#[derive(Debug, Clone)]
struct RepeatingToolCallProvider;

#[async_trait]
impl ModelProvider for RepeatingToolCallProvider {
    async fn generate(&self, _prompt: &str, _config: &GenerationConfig) -> Result<ModelResponse> {
        Ok(ModelResponse {
            content: String::new(),
            model: "repeat-tool-model".to_string(),
            usage: Some(TokenUsage {
                prompt_tokens: 10,
                completion_tokens: 1,
                total_tokens: 11,
                cached_tokens: 0,
            }),
            finish_reason: Some("tool_calls".to_string()),
            tool_calls: Some(vec![ToolCall {
                id: "call-repeat".to_string(),
                function_name: "echo".to_string(),
                arguments: json!({"message": "loop"}),
            }]),
            reasoning: None,
        })
    }

    async fn stream(
        &self,
        _prompt: &str,
        _config: &GenerationConfig,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ModelStreamItem>> + Send>>> {
        Ok(Box::pin(stream::iter(vec![Ok(ModelStreamItem::Content(
            String::new(),
        ))])))
    }

    fn metadata(&self) -> ProviderMetadata {
        ProviderMetadata {
            name: "Repeating Tool Provider".to_string(),
            supported_models: vec!["repeat-tool-model".to_string()],
            supports_streaming: false,
        }
    }

    fn kind(&self) -> ProviderKind {
        ProviderKind::Mock
    }
}

fn create_test_agent(session_id: &str) -> (AgentCore, tempfile::TempDir) {
    create_test_agent_with_embeddings(session_id, None)
}

fn create_test_agent_with_embeddings(
    session_id: &str,
    embeddings_client: Option<EmbeddingsClient>,
) -> (AgentCore, tempfile::TempDir) {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("test.duckdb");
    let persistence = Persistence::new(&db_path).unwrap();

    let profile = AgentProfile {
        prompt: Some("You are a helpful assistant.".to_string()),
        style: None,
        temperature: Some(0.7),
        model_provider: None,
        model_name: None,
        allowed_tools: None,
        denied_tools: None,
        memory_k: 5,
        top_p: 0.9,
        max_context_tokens: Some(2048),
        enable_graph: false,
        graph_memory: false,
        auto_graph: false,
        graph_steering: false,
        graph_depth: 3,
        graph_weight: 0.5,
        graph_threshold: 0.7,
        fast_reasoning: false,
        fast_model_provider: None,
        fast_model_name: None,
        fast_model_temperature: 0.3,
        fast_model_tasks: vec![],
        escalation_threshold: 0.6,
        show_reasoning: false,
        enable_audio_transcription: false,
        audio_response_mode: "immediate".to_string(),
        audio_scenario: None,
        ..Default::default()
    };

    let provider = Arc::new(MockProvider::new("This is a test response."));
    let tool_registry = Arc::new(crate::tools::ToolRegistry::new());
    let mut policy_engine = PolicyEngine::new();
    policy_engine.add_rule(crate::policy::PolicyRule {
        agent: "*".to_string(),
        action: "tool_call".to_string(),
        resource: "*".to_string(),
        effect: crate::policy::PolicyEffect::Allow,
    });
    let policy_engine = Arc::new(policy_engine);

    (
        AgentCore::new(
            profile,
            provider,
            embeddings_client,
            persistence,
            session_id.to_string(),
            Some(session_id.to_string()),
            tool_registry,
            policy_engine,
            false,
            Vec::new(),
        ),
        dir,
    )
}

fn create_fast_reasoning_agent(
    session_id: &str,
    fast_output: &str,
) -> (AgentCore, tempfile::TempDir) {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("fast.duckdb");
    let persistence = Persistence::new(&db_path).unwrap();

    let profile = AgentProfile {
        prompt: Some("You are a helpful assistant.".to_string()),
        style: None,
        temperature: Some(0.7),
        model_provider: None,
        model_name: None,
        allowed_tools: None,
        denied_tools: None,
        memory_k: 5,
        top_p: 0.9,
        max_context_tokens: Some(2048),
        enable_graph: false,
        graph_memory: false,
        auto_graph: false,
        graph_steering: false,
        graph_depth: 3,
        graph_weight: 0.5,
        graph_threshold: 0.7,
        fast_reasoning: true,
        fast_model_provider: Some("mock".to_string()),
        fast_model_name: Some("mock-fast".to_string()),
        fast_model_temperature: 0.3,
        fast_model_tasks: vec!["entity_extraction".to_string()],
        escalation_threshold: 0.5,
        show_reasoning: false,
        enable_audio_transcription: false,
        audio_response_mode: "immediate".to_string(),
        audio_scenario: None,
        ..Default::default()
    };

    profile.validate().unwrap();

    let provider = Arc::new(MockProvider::new("This is a test response."));
    let fast_provider = Arc::new(MockProvider::new(fast_output.to_string()));
    let tool_registry = Arc::new(crate::tools::ToolRegistry::new());
    let mut policy_engine = PolicyEngine::new();
    policy_engine.add_rule(crate::policy::PolicyRule {
        agent: "*".to_string(),
        action: "tool_call".to_string(),
        resource: "*".to_string(),
        effect: crate::policy::PolicyEffect::Allow,
    });
    let policy_engine = Arc::new(policy_engine);

    (
        AgentCore::new(
            profile,
            provider,
            None,
            persistence,
            session_id.to_string(),
            Some(session_id.to_string()),
            tool_registry,
            policy_engine,
            false,
            Vec::new(),
        )
        .with_fast_provider(fast_provider),
        dir,
    )
}

fn create_repeating_tool_agent(
    session_id: &str,
    safety_config: SafetyConfig,
) -> (AgentCore, tempfile::TempDir) {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("repeat-tool.duckdb");
    let persistence = Persistence::new(&db_path).unwrap();

    let profile = AgentProfile {
        prompt: Some("Use tools when requested.".to_string()),
        allowed_tools: Some(vec!["echo".to_string()]),
        memory_k: 0,
        enable_graph: false,
        graph_memory: false,
        auto_graph: false,
        graph_steering: false,
        fast_reasoning: false,
        ..Default::default()
    };

    let provider = Arc::new(RepeatingToolCallProvider);
    let registry = crate::tools::ToolRegistry::new();
    registry.register(Arc::new(EchoTool::new()));

    let mut policy_engine = PolicyEngine::new();
    policy_engine.add_rule(PolicyRule {
        agent: "*".to_string(),
        action: "tool_call".to_string(),
        resource: "*".to_string(),
        effect: PolicyEffect::Allow,
    });

    (
        AgentCore::new(
            profile,
            provider,
            None,
            persistence,
            session_id.to_string(),
            Some(session_id.to_string()),
            Arc::new(registry),
            Arc::new(policy_engine),
            false,
            Vec::new(),
        )
        .with_approval_config(ApprovalConfig {
            mode: ApprovalMode::Allow,
            ..Default::default()
        })
        .with_safety_config(safety_config),
        dir,
    )
}

fn create_echo_tool_agent_with_approval(
    session_id: &str,
    approval_config: ApprovalConfig,
    provider: Arc<dyn ModelProvider>,
) -> (AgentCore, tempfile::TempDir) {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("approval.duckdb");
    let persistence = Persistence::new(&db_path).unwrap();

    let profile = AgentProfile {
        prompt: Some("Use tools when requested.".to_string()),
        allowed_tools: Some(vec!["echo".to_string()]),
        memory_k: 0,
        enable_graph: false,
        graph_memory: false,
        auto_graph: false,
        graph_steering: false,
        fast_reasoning: false,
        ..Default::default()
    };

    let registry = crate::tools::ToolRegistry::new();
    registry.register(Arc::new(EchoTool::new()));

    let mut policy_engine = PolicyEngine::new();
    policy_engine.add_rule(PolicyRule {
        agent: "*".to_string(),
        action: "tool_call".to_string(),
        resource: "*".to_string(),
        effect: PolicyEffect::Allow,
    });

    (
        AgentCore::new(
            profile,
            provider,
            None,
            persistence,
            session_id.to_string(),
            Some(session_id.to_string()),
            Arc::new(registry),
            Arc::new(policy_engine),
            false,
            Vec::new(),
        )
        .with_approval_config(approval_config),
        dir,
    )
}

#[derive(Clone)]
struct KeywordEmbeddingsService;

#[async_trait]
impl EmbeddingsService for KeywordEmbeddingsService {
    async fn create_embeddings(&self, _model: &str, inputs: Vec<String>) -> Result<Vec<Vec<f32>>> {
        Ok(inputs
            .into_iter()
            .map(|input| keyword_embedding(&input))
            .collect())
    }
}

fn keyword_embedding(input: &str) -> Vec<f32> {
    let lower = input.to_ascii_lowercase();
    let alpha = if lower.contains("alpha") { 1.0 } else { 0.0 };
    let beta = if lower.contains("beta") { 1.0 } else { 0.0 };
    vec![alpha, beta]
}

fn test_embeddings_client() -> EmbeddingsClient {
    EmbeddingsClient::with_service(
        "test",
        Arc::new(KeywordEmbeddingsService) as Arc<dyn EmbeddingsService>,
    )
}

#[tokio::test]
async fn test_agent_core_run_step() {
    let (mut agent, _dir) = create_test_agent("test-session-1");

    let output = agent.run_step("Hello, how are you?").await.unwrap();

    assert!(!output.response.is_empty());
    assert!(output.token_usage.is_some());
    assert_eq!(output.tool_invocations.len(), 0);
}

#[tokio::test]
async fn fast_model_short_circuits_when_confident() {
    let (mut agent, _dir) = create_fast_reasoning_agent(
        "fast-confident",
        "Answer: Entities detected.\nConfidence: 0.9",
    );

    let output = agent
        .run_step("Extract the entities mentioned in this string.")
        .await
        .unwrap();

    assert!(
        output
            .finish_reason
            .unwrap_or_default()
            .contains("fast_model")
    );
    assert!(output.response.contains("Entities detected"));
}

#[tokio::test]
async fn fast_model_only_hints_when_low_confidence() {
    let (mut agent, _dir) =
        create_fast_reasoning_agent("fast-hint", "Answer: Unsure.\nConfidence: 0.2");

    let output = agent
        .run_step("Extract the entities mentioned in this string.")
        .await
        .unwrap();

    assert_eq!(output.finish_reason.as_deref(), Some("stop"));
    assert_eq!(output.response, "This is a test response.");
}

#[tokio::test]
async fn repeated_tool_calls_stop_gracefully() {
    let safety_config = SafetyConfig {
        max_repeated_tool_calls: 2,
        max_tool_loop_iterations: 10,
        ..SafetyConfig::default()
    };
    let (mut agent, _dir) = create_repeating_tool_agent("repeat-tool-stop", safety_config);

    let output = agent.run_step("use the echo tool").await.unwrap();

    assert_eq!(
        output.finish_reason.as_deref(),
        Some("safety_limit:max_repeated_tool_calls")
    );
    assert!(output.response.contains("max_repeated_tool_calls"));
    assert_eq!(output.tool_invocations.len(), 2);
    assert_eq!(
        output
            .safety
            .limit_hit
            .as_ref()
            .map(|hit| hit.limit.as_str()),
        Some("max_repeated_tool_calls")
    );
}

#[tokio::test]
async fn model_call_limit_stops_before_next_provider_call() {
    let safety_config = SafetyConfig {
        max_model_calls_per_run: 1,
        max_tool_loop_iterations: 10,
        ..SafetyConfig::default()
    };
    let (mut agent, _dir) = create_repeating_tool_agent("model-call-stop", safety_config);

    let output = agent.run_step("use the echo tool").await.unwrap();

    assert_eq!(
        output.finish_reason.as_deref(),
        Some("safety_limit:max_model_calls_per_run")
    );
    assert_eq!(output.tool_invocations.len(), 1);
    assert_eq!(output.safety.model_calls, 2);
}

#[tokio::test]
async fn generate_code_debits_nested_model_budget() {
    let provider = Arc::new(MockProvider::new("fn main() {}"));
    let tool = GenerateCodeTool::new(provider);
    let safety = RunSafetyBudget::new(SafetyConfig {
        max_model_calls_per_run: 1,
        ..SafetyConfig::default()
    });
    let context = ToolExecutionContext {
        safety: Some(safety.clone()),
        delegation_depth: 0,
        ..Default::default()
    };

    let args = json!({"prompt": "write rust main"});
    let first = tool
        .execute_with_context(args.clone(), context.clone())
        .await
        .unwrap();
    assert!(first.success);

    let second = tool.execute_with_context(args, context).await.unwrap();
    assert!(!second.success);
    assert!(second.error.unwrap().contains("max_model_calls_per_run"));
    assert_eq!(
        safety.limit_hit().as_ref().map(|hit| hit.limit.as_str()),
        Some("max_model_calls_per_run")
    );
}

#[tokio::test]
async fn test_agent_core_conversation_history() {
    let (mut agent, _dir) = create_test_agent("test-session-2");

    agent.run_step("First message").await.unwrap();
    agent.run_step("Second message").await.unwrap();

    let history = agent.conversation_history();
    assert_eq!(history.len(), 4); // 2 user + 2 assistant
    assert_eq!(history[0].role, MessageRole::User);
    assert_eq!(history[1].role, MessageRole::Assistant);
}

#[tokio::test]
async fn test_agent_core_session_switch() {
    let (mut agent, _dir) = create_test_agent("session-1");

    agent.run_step("Message in session 1").await.unwrap();
    assert_eq!(agent.session_id(), "session-1");

    agent = agent.with_session("session-2".to_string());
    assert_eq!(agent.session_id(), "session-2");
    assert_eq!(agent.conversation_history().len(), 0);
}

#[tokio::test]
async fn agent_session_avoids_sync_namespace() {
    let (mut agent, _dir) = create_test_agent(SYNC_GRAPH_NAMESPACE);

    assert_eq!(
        agent.session_id(),
        format!("{}-agent", SYNC_GRAPH_NAMESPACE)
    );

    agent = agent.with_session(SYNC_GRAPH_NAMESPACE.to_string());
    assert_eq!(
        agent.session_id(),
        format!("{}-agent", SYNC_GRAPH_NAMESPACE)
    );
}

#[tokio::test]
async fn test_agent_core_build_prompt() {
    let (agent, _dir) = create_test_agent("test-session-3");

    let context = vec![
        Message {
            id: 1,
            session_id: "test-session-3".to_string(),
            role: MessageRole::User,
            content: "Previous question".to_string(),
            created_at: Utc::now(),
        },
        Message {
            id: 2,
            session_id: "test-session-3".to_string(),
            role: MessageRole::Assistant,
            content: "Previous answer".to_string(),
            created_at: Utc::now(),
        },
    ];

    let prompt = agent
        .build_prompt("Current question", &context)
        .await
        .unwrap();

    assert!(prompt.contains("You are a helpful assistant"));
    assert!(prompt.contains("Previous conversation"));
    assert!(prompt.contains("user: Previous question"));
    assert!(prompt.contains("assistant: Previous answer"));
    assert!(prompt.contains("user: Current question"));
}

#[tokio::test]
async fn test_agent_core_persistence() {
    let (mut agent, _dir) = create_test_agent("persist-test");

    agent.run_step("Test message").await.unwrap();

    // Load messages from DB
    let messages = agent
        .persistence
        .list_messages("persist-test", 100)
        .unwrap();

    assert_eq!(messages.len(), 2); // user + assistant
    assert_eq!(messages[0].role, MessageRole::User);
    assert_eq!(messages[0].content, "Test message");
}

#[tokio::test]
async fn store_message_records_embeddings() {
    let (agent, _dir) =
        create_test_agent_with_embeddings("embedding-store", Some(test_embeddings_client()));

    let message_id = agent
        .store_message(MessageRole::User, "Alpha detail")
        .await
        .unwrap();

    let query = vec![1.0f32, 0.0];
    let recalled = agent
        .persistence
        .recall_top_k("embedding-store", &query, 1)
        .unwrap();

    assert_eq!(recalled.len(), 1);
    assert_eq!(recalled[0].0.message_id, Some(message_id));
}

#[tokio::test]
async fn recall_memories_appends_semantic_matches() {
    let (agent, _dir) =
        create_test_agent_with_embeddings("semantic-recall", Some(test_embeddings_client()));

    agent
        .store_message(MessageRole::User, "Alpha question")
        .await
        .unwrap();
    agent
        .store_message(MessageRole::Assistant, "Alpha answer")
        .await
        .unwrap();
    agent
        .store_message(MessageRole::User, "Beta prompt")
        .await
        .unwrap();
    agent
        .store_message(MessageRole::Assistant, "Beta reply")
        .await
        .unwrap();

    let recall = agent.recall_memories("alpha follow up").await.unwrap();
    assert!(matches!(
        recall.stats.as_ref().map(|s| &s.strategy),
        Some(MemoryRecallStrategy::Semantic { .. })
    ));
    assert_eq!(
        recall
            .stats
            .as_ref()
            .map(|s| s.matches.len())
            .unwrap_or_default(),
        2
    );

    let recalled = recall.messages;
    assert_eq!(recalled.len(), 4);
    assert_eq!(recalled[0].content, "Beta prompt");
    assert_eq!(recalled[1].content, "Beta reply");

    let tail: Vec<_> = recalled[2..].iter().map(|m| m.content.as_str()).collect();
    assert!(tail.contains(&"Alpha question"));
    assert!(tail.contains(&"Alpha answer"));
}

#[tokio::test]
async fn test_agent_tool_permission_allowed() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("test.duckdb");
    let persistence = Persistence::new(&db_path).unwrap();

    let mut profile = AgentProfile {
        prompt: Some("Test".to_string()),
        style: None,
        temperature: Some(0.7),
        model_provider: None,
        model_name: None,
        allowed_tools: Some(vec!["echo".to_string()]),
        denied_tools: None,
        memory_k: 5,
        top_p: 0.9,
        max_context_tokens: Some(2048),
        enable_graph: false,
        graph_memory: false,
        auto_graph: false,
        graph_steering: false,
        graph_depth: 3,
        graph_weight: 0.5,
        graph_threshold: 0.7,
        fast_reasoning: false,
        fast_model_provider: None,
        fast_model_name: None,
        fast_model_temperature: 0.3,
        fast_model_tasks: vec![],
        escalation_threshold: 0.6,
        show_reasoning: false,
        enable_audio_transcription: false,
        audio_response_mode: "immediate".to_string(),
        audio_scenario: None,
        ..Default::default()
    };

    let provider = Arc::new(MockProvider::new("Test"));
    let tool_registry = Arc::new(crate::tools::ToolRegistry::new());

    // Create policy engine with permissive rule for testing
    let mut policy_engine = PolicyEngine::new();
    policy_engine.add_rule(crate::policy::PolicyRule {
        agent: "*".to_string(),
        action: "tool_call".to_string(),
        resource: "*".to_string(),
        effect: crate::policy::PolicyEffect::Allow,
    });
    let policy_engine = Arc::new(policy_engine);

    let agent = AgentCore::new(
        profile.clone(),
        provider.clone(),
        None,
        persistence.clone(),
        "test-session".to_string(),
        Some("policy-test".to_string()),
        tool_registry.clone(),
        policy_engine.clone(),
        false,
        Vec::new(),
    );

    assert!(agent.is_tool_allowed("echo").await);
    assert!(!agent.is_tool_allowed("calculator").await);

    // Test with denied list
    profile.allowed_tools = None;
    profile.denied_tools = Some(vec!["calculator".to_string()]);

    let agent = AgentCore::new(
        profile,
        provider,
        None,
        persistence,
        "test-session-2".to_string(),
        Some("policy-test-2".to_string()),
        tool_registry,
        policy_engine,
        false,
        Vec::new(),
    );

    assert!(agent.is_tool_allowed("echo").await);
    assert!(!agent.is_tool_allowed("calculator").await);
}

#[tokio::test]
async fn test_agent_tool_execution_with_logging() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("test.duckdb");
    let persistence = Persistence::new(&db_path).unwrap();

    let profile = AgentProfile {
        prompt: Some("Test".to_string()),
        style: None,
        temperature: Some(0.7),
        model_provider: None,
        model_name: None,
        allowed_tools: Some(vec!["echo".to_string()]),
        denied_tools: None,
        memory_k: 5,
        top_p: 0.9,
        max_context_tokens: Some(2048),
        enable_graph: false,
        graph_memory: false,
        auto_graph: false,
        graph_steering: false,
        graph_depth: 3,
        graph_weight: 0.5,
        graph_threshold: 0.7,
        fast_reasoning: false,
        fast_model_provider: None,
        fast_model_name: None,
        fast_model_temperature: 0.3,
        fast_model_tasks: vec![],
        escalation_threshold: 0.6,
        show_reasoning: false,
        enable_audio_transcription: false,
        audio_response_mode: "immediate".to_string(),
        audio_scenario: None,
        ..Default::default()
    };

    let provider = Arc::new(MockProvider::new("Test"));

    // Create tool registry and register echo tool
    let tool_registry = crate::tools::ToolRegistry::new();
    tool_registry.register(Arc::new(crate::tools::builtin::EchoTool::new()));

    let mut policy_engine = PolicyEngine::new();
    policy_engine.add_rule(crate::policy::PolicyRule {
        agent: "*".to_string(),
        action: "tool_call".to_string(),
        resource: "*".to_string(),
        effect: crate::policy::PolicyEffect::Allow,
    });
    let policy_engine = Arc::new(policy_engine);

    let agent = AgentCore::new(
        profile,
        provider,
        None,
        persistence.clone(),
        "tool-exec-test".to_string(),
        Some("tool-agent".to_string()),
        Arc::new(tool_registry),
        policy_engine,
        false,
        Vec::new(),
    )
    .with_approval_config(ApprovalConfig {
        mode: ApprovalMode::Allow,
        ..Default::default()
    });

    // Execute tool directly
    let args = serde_json::json!({"message": "test message"});
    let result = agent
        .execute_tool("run-tool-test", "echo", &args, None)
        .await
        .unwrap();

    assert!(result.success);
    assert_eq!(result.output, "test message");

    // Verify tool execution was logged (we can't easily check DB here without more setup)
}

#[tokio::test]
async fn approval_allow_executes_tool() {
    let (agent, _dir) = create_echo_tool_agent_with_approval(
        "approval-allow",
        ApprovalConfig {
            mode: ApprovalMode::Allow,
            ..Default::default()
        },
        Arc::new(MockProvider::new("unused")),
    );

    let result = agent
        .execute_tool(
            "run-approval-allow",
            "echo",
            &json!({"message": "ok"}),
            None,
        )
        .await
        .unwrap();

    assert!(result.success);
    assert_eq!(result.output, "ok");
}

#[tokio::test]
async fn approval_deny_records_failed_tool_invocation() {
    let (agent, _dir) = create_echo_tool_agent_with_approval(
        "approval-deny",
        ApprovalConfig {
            mode: ApprovalMode::Deny,
            ..Default::default()
        },
        Arc::new(MockProvider::new("unused")),
    );

    let result = agent
        .execute_tool("run-approval-deny", "echo", &json!({"message": "no"}), None)
        .await
        .unwrap();

    assert!(!result.success);
    assert!(
        result
            .error
            .unwrap()
            .contains("denied by approval configuration")
    );
}

#[tokio::test]
async fn approval_allow_all_executes_eligible_tool() {
    let (agent, _dir) = create_echo_tool_agent_with_approval(
        "approval-allow-all",
        ApprovalConfig {
            mode: ApprovalMode::Deny,
            ..Default::default()
        },
        Arc::new(MockProvider::new("unused")),
    );
    let agent = agent.with_approval_override(Some(ApprovalMode::AllowAll));

    let result = agent
        .execute_tool(
            "run-approval-allow-all",
            "echo",
            &json!({"message": "allowed"}),
            None,
        )
        .await
        .unwrap();

    assert!(result.success);
    assert_eq!(result.output, "allowed");
}

#[tokio::test]
async fn approval_auto_uses_model_json_decision() {
    let (agent, _dir) = create_echo_tool_agent_with_approval(
        "approval-auto",
        ApprovalConfig {
            mode: ApprovalMode::Auto,
            ..Default::default()
        },
        Arc::new(MockProvider::new(r#"{"approve": true, "reason": "safe"}"#)),
    );

    let result = agent
        .execute_tool(
            "run-approval-auto",
            "echo",
            &json!({"message": "auto"}),
            None,
        )
        .await
        .unwrap();

    assert!(result.success);
    assert_eq!(result.output, "auto");
}

#[tokio::test]
async fn approval_auto_denies_malformed_model_output() {
    let (agent, _dir) = create_echo_tool_agent_with_approval(
        "approval-auto-malformed",
        ApprovalConfig {
            mode: ApprovalMode::Auto,
            ..Default::default()
        },
        Arc::new(MockProvider::new("not json")),
    );

    let result = agent
        .execute_tool(
            "run-approval-auto-malformed",
            "echo",
            &json!({"message": "auto"}),
            None,
        )
        .await
        .unwrap();

    assert!(!result.success);
    assert!(result.error.unwrap().contains("malformed JSON"));
}

#[tokio::test]
async fn test_agent_tool_registry_access() {
    let (agent, _dir) = create_test_agent("registry-test");

    let registry = agent.tool_registry();
    assert!(registry.is_empty());
}

#[test]
fn test_goal_requires_tool_detection() {
    assert!(AgentCore::goal_requires_tool(
        "List the files in this directory"
    ));
    assert!(AgentCore::goal_requires_tool("Run the tests"));
    assert!(!AgentCore::goal_requires_tool("Explain recursion"));
    assert!(AgentCore::goal_requires_tool(
        "Tell me about the project in this directory"
    ));
}

#[test]
fn test_goal_requires_tool_matches_imperative_verbs_only() {
    // Imperatives at the start of the input or of a sentence/clause.
    for input in [
        "List three prime numbers greater than 100, comma separated.",
        "Please run the tests",
        "Can you list the files?",
        "Could you please show me the config",
        "Explain the design, then run the tests.",
        "First, read main.rs. Then update the README.",
        "I need you to build the project",
        "1. Create a file\n2. Delete the old one",
    ] {
        assert!(AgentCore::goal_requires_tool(input), "{input}");
    }

    // Verbs as substrings, or as whole words outside imperative position.
    for input in [
        "What is the latest version of Rust?",
        "I already answered that question",
        "How do I truncate a string in Python?",
        "Summarize the brunch options",
        "Explain how unit tests are run",
        "What does a build system do?",
        "Give me a reading list for compilers",
        "list",
        "test",
    ] {
        assert!(!AgentCore::goal_requires_tool(input), "{input}");
    }
}

#[test]
fn test_goal_requires_tool_local_context_uses_whole_words() {
    for input in [
        "What is this project?",
        "Describe the repo here",
        "What can the codebase here do?",
        "Tell me about the repository in the current directory",
    ] {
        assert!(AgentCore::goal_requires_tool(input), "{input}");
    }

    // "here" must not match inside "there", "where" or "adhere".
    for input in [
        "Tell me about the project management theory there",
        "Where does the word repository come from? Tell me about it",
        "Describe how a project can adhere to semver",
        "What is a report about?",
        "What is meant by this: \"project management\"?",
    ] {
        assert!(!AgentCore::goal_requires_tool(input), "{input}");
    }
}

#[test]
fn test_goal_context_requires_tool_only_when_a_tool_is_callable() {
    let (agent, _dir) = create_test_agent("goal-tools-available");

    let prime = "List three prime numbers greater than 100, comma separated.";
    let goal = agent.create_goal_context(1, prime, false, false).unwrap();
    assert!(!goal.requires_tool);
    assert!(goal.satisfied);

    let files = "List the files in this directory";
    let goal = agent.create_goal_context(2, files, false, false).unwrap();
    assert!(!goal.requires_tool);
    let goal = agent.create_goal_context(3, files, false, true).unwrap();
    assert!(goal.requires_tool);
    assert!(!goal.satisfied);

    let goal = agent
        .create_goal_context(4, "Explain recursion", false, true)
        .unwrap();
    assert!(!goal.requires_tool);
}

#[tokio::test]
async fn test_has_callable_tool_follows_registry_profile_and_policy() {
    // Empty registry: nothing to call.
    let (agent, _dir) = create_test_agent("callable-empty-registry");
    assert!(!agent.has_callable_tool().await);

    // Registered and unrestricted.
    agent.tool_registry.register(Arc::new(EchoTool::new()));
    assert!(agent.has_callable_tool().await);

    // Registered but `allowed_tools = []`.
    let (mut agent, _dir) = create_test_agent("callable-empty-allowlist");
    agent.profile.allowed_tools = Some(Vec::new());
    agent.tool_registry.register(Arc::new(EchoTool::new()));
    assert!(!agent.has_callable_tool().await);

    // Registered but denied.
    let (mut agent, _dir) = create_test_agent("callable-denied");
    agent.profile.denied_tools = Some(vec!["echo".to_string()]);
    agent.tool_registry.register(Arc::new(EchoTool::new()));
    assert!(!agent.has_callable_tool().await);

    // Registered, profile-allowed, but no policy rule allows it.
    let (mut agent, _dir) = create_test_agent("callable-policy-denied");
    agent.policy_engine = Arc::new(PolicyEngine::new());
    agent.tool_registry.register(Arc::new(EchoTool::new()));
    assert!(!agent.has_callable_tool().await);
}

#[tokio::test]
async fn run_step_without_callable_tools_answers_in_one_model_call() {
    // Regression: with `allowed_tools = []` an imperative prompt used to be
    // marked as requiring a tool, and the loop asked for a tool call until a
    // safety limit stopped the run.
    let (mut agent, _dir) = create_test_agent("no-tools-imperative");
    agent.profile.allowed_tools = Some(Vec::new());
    agent.tool_registry.register(Arc::new(EchoTool::new()));

    let output = agent
        .run_step("List three prime numbers greater than 100, comma separated.")
        .await
        .unwrap();

    assert_eq!(output.response, "This is a test response.");
    assert_eq!(output.safety.model_calls, 1);
    assert!(output.tool_invocations.is_empty());
    assert!(
        !output
            .finish_reason
            .as_deref()
            .unwrap_or_default()
            .contains("safety"),
        "{:?}",
        output.finish_reason
    );
}

#[test]
fn test_infer_goal_tool_action_project_description() {
    let query = "Tell me about the project in this directory";
    let inferred = AgentCore::infer_goal_tool_action(query)
        .expect("Should infer a tool for project description");
    let (tool, args) = inferred;
    assert!(
        tool == "file_read" || tool == "search",
        "unexpected tool: {}",
        tool
    );
    if tool == "file_read" {
        // Should include a path and max_bytes
        assert!(args.get("path").is_some());
        assert!(args.get("max_bytes").is_some());
    } else {
        // search path: should include regex query for common manifests
        let query = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
        assert!(query.contains("Cargo.toml") || query.contains("package.json"));
    }
}

#[test]
fn test_infer_goal_tool_action_rejects_multistep_multiline_and_long_prompts() {
    // Regression for #85: multi-step Nginx configuration prompt mentioning files/directories/listening
    let nginx_task = "\
Configure nginx request logging on this host:
1. Inspect the existing files in /etc/nginx/sites-enabled directory.
2. Add a custom log_format listing request_time and upstream_response_time.
3. Ensure nginx is listening on port 80 and writes logs to /var/log/nginx/requests.log.
4. Run nginx -t and reload nginx to verify the configuration.";
    assert!(
        AgentCore::infer_goal_tool_action(nginx_task).is_none(),
        "Multi-step nginx prompt must never trigger auto_tool"
    );

    // Multi-line prompt
    assert!(
        AgentCore::infer_goal_tool_action("list files in this directory\nand inspect nginx.conf")
            .is_none()
    );

    // Long single-line prompt (> 80 chars)
    let long_prompt = "list files in this directory and check whether all nginx configuration templates are up to date";
    assert!(AgentCore::infer_goal_tool_action(long_prompt).is_none());

    // Multiple sentences
    assert!(
        AgentCore::infer_goal_tool_action("List files in this directory. Then check nginx.")
            .is_none()
    );

    // Substring match trap ("listening" contains "list")
    assert!(
        AgentCore::infer_goal_tool_action(
            "Check what port nginx is listening on in this directory"
        )
        .is_none()
    );

    // Specific target path or subdirectory
    assert!(AgentCore::infer_goal_tool_action("list files in /etc/nginx").is_none());
    assert!(AgentCore::infer_goal_tool_action("list log files in nginx").is_none());

    // Numbered / bulleted list items
    assert!(AgentCore::infer_goal_tool_action("1. list files in this directory").is_none());
    assert!(AgentCore::infer_goal_tool_action("- list files in this directory").is_none());

    // Legitimate trivial single-line prompts still match
    let (tool, args) = AgentCore::infer_goal_tool_action("list files in this directory")
        .expect("trivial directory listing should still match");
    assert_eq!(tool, "shell");
    assert_eq!(args.get("command").and_then(|v| v.as_str()), Some("ls -a"));

    let (tool, args) = AgentCore::infer_goal_tool_action("show current directory")
        .expect("trivial show current directory should still match");
    assert_eq!(tool, "shell");
    assert_eq!(args.get("command").and_then(|v| v.as_str()), Some("ls -a"));
}

#[tokio::test]
async fn multistep_nginx_prompt_does_not_short_circuit_to_auto_tool() {
    struct CountingEchoThenReplyProvider {
        calls: Arc<std::sync::atomic::AtomicUsize>,
        reply: &'static str,
    }
    #[async_trait]
    impl ModelProvider for CountingEchoThenReplyProvider {
        async fn generate(&self, prompt: &str, _: &GenerationConfig) -> Result<ModelResponse> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let needs_tool = !prompt.contains("TOOL_RESULT from echo:");
            Ok(ModelResponse {
                content: if needs_tool {
                    String::new()
                } else {
                    self.reply.into()
                },
                model: "test-model".into(),
                usage: None,
                reasoning: None,
                finish_reason: Some(if needs_tool { "tool_calls" } else { "stop" }.into()),
                tool_calls: needs_tool.then(|| {
                    vec![ToolCall {
                        id: "llm-call-1".into(),
                        function_name: "echo".into(),
                        arguments: json!({"message": "llm-invoked"}),
                    }]
                }),
            })
        }
        async fn stream(
            &self,
            _: &str,
            _: &GenerationConfig,
        ) -> Result<Pin<Box<dyn Stream<Item = Result<ModelStreamItem>> + Send>>> {
            anyhow::bail!("not used")
        }
        fn metadata(&self) -> ProviderMetadata {
            MultiStepProvider.metadata()
        }
        fn kind(&self) -> ProviderKind {
            MultiStepProvider.kind()
        }
    }

    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (mut agent, _dir) = create_echo_tool_agent_with_approval(
        "nginx-no-auto-tool",
        ApprovalConfig {
            mode: ApprovalMode::Allow,
            ..Default::default()
        },
        Arc::new(CountingEchoThenReplyProvider {
            calls: Arc::clone(&calls),
            reply: "configured nginx logging",
        }),
    );
    agent.profile.enable_graph = true;
    agent.profile.allowed_tools = Some(vec!["shell".into(), "echo".into()]);
    agent.tool_registry.register(Arc::new(FakeListingTool));

    let nginx_task = "\
Configure nginx request logging:
1. List the files in the /etc/nginx directory.
2. Update nginx.conf to log request_time.
3. Verify nginx -t and reload.";

    let output = agent.run_step(nginx_task).await.unwrap();
    assert_ne!(
        output.finish_reason.as_deref(),
        Some("auto_tool"),
        "multi-step prompt must not short-circuit with auto_tool"
    );
    assert!(
        calls.load(std::sync::atomic::Ordering::SeqCst) >= 1,
        "LLM must be called for multi-step prompts"
    );
    assert!(
        output.tool_invocations.iter().all(|t| t.name != "shell"),
        "auto_tool must not have run shell ls -a"
    );
    assert!(
        output.response.contains("configured nginx logging"),
        "expected LLM response, got: {}",
        output.response
    );
}

#[tokio::test]
async fn auto_tool_disabled_never_skips_model_even_for_trivial_prompt() {
    struct CountingEchoThenReplyProvider {
        calls: Arc<std::sync::atomic::AtomicUsize>,
        reply: &'static str,
    }
    #[async_trait]
    impl ModelProvider for CountingEchoThenReplyProvider {
        async fn generate(&self, prompt: &str, _: &GenerationConfig) -> Result<ModelResponse> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let needs_tool = !prompt.contains("TOOL_RESULT from echo:");
            Ok(ModelResponse {
                content: if needs_tool {
                    String::new()
                } else {
                    self.reply.into()
                },
                model: "test-model".into(),
                usage: None,
                reasoning: None,
                finish_reason: Some(if needs_tool { "tool_calls" } else { "stop" }.into()),
                tool_calls: needs_tool.then(|| {
                    vec![ToolCall {
                        id: "llm-call-1".into(),
                        function_name: "echo".into(),
                        arguments: json!({"message": "llm-invoked"}),
                    }]
                }),
            })
        }
        async fn stream(
            &self,
            _: &str,
            _: &GenerationConfig,
        ) -> Result<Pin<Box<dyn Stream<Item = Result<ModelStreamItem>> + Send>>> {
            anyhow::bail!("not used")
        }
        fn metadata(&self) -> ProviderMetadata {
            MultiStepProvider.metadata()
        }
        fn kind(&self) -> ProviderKind {
            MultiStepProvider.kind()
        }
    }

    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (mut agent, _dir) = create_echo_tool_agent_with_approval(
        "headless-no-auto-tool",
        ApprovalConfig {
            mode: ApprovalMode::Allow,
            ..Default::default()
        },
        Arc::new(CountingEchoThenReplyProvider {
            calls: Arc::clone(&calls),
            reply: "llm handled listing",
        }),
    );
    agent.profile.enable_graph = true;
    agent.set_auto_tool_enabled(false);
    agent.profile.allowed_tools = Some(vec!["shell".into(), "echo".into()]);
    agent.tool_registry.register(Arc::new(FakeListingTool));

    let output = agent
        .run_step("list files in this directory")
        .await
        .unwrap();
    assert_ne!(
        output.finish_reason.as_deref(),
        Some("auto_tool"),
        "disabling auto_tool must prevent skip_model"
    );
    assert!(
        calls.load(std::sync::atomic::Ordering::SeqCst) >= 1,
        "LLM must be called when auto_tool is disabled"
    );
    assert!(
        output.tool_invocations.iter().all(|t| t.name != "shell"),
        "auto_tool must not execute shell ls -a when disabled"
    );
    assert!(
        output.response.contains("llm handled listing"),
        "expected LLM response, got: {}",
        output.response
    );
}

/// An unclassified adapter must not inherit read-only permission from its name.
struct PlanUnsafeTool(&'static str);
#[async_trait]
impl Tool for PlanUnsafeTool {
    fn name(&self) -> &str {
        self.0
    }
    fn description(&self) -> &str {
        "Unclassified external tool"
    }
    fn parameters(&self) -> Value {
        json!({"type":"object"})
    }
    async fn execute(&self, _args: Value) -> Result<ToolResult> {
        panic!("plan mode must block this execution")
    }
}

#[tokio::test]
async fn plan_mode_denies_write_shell_unknown_plugin_mcp_and_jobs_without_prompting() {
    let (mut agent, _dir) = create_test_agent("plan-deny");
    let names = [
        "file_write",
        "file_edit",
        "bash",
        "shell",
        "mcp_demo_read",
        "plugin_demo",
        "spawn_agent",
        "start_process",
        "submit_job_graph",
        "apply_job_artifact",
        "file_read",
    ];
    for name in names {
        agent.tool_registry.register(Arc::new(PlanUnsafeTool(name)));
    }
    agent.set_plan_mode(true);
    agent.set_approval_override(Some(ApprovalMode::AllowAll));
    let (tx, mut rx) = mpsc::unbounded_channel();
    agent.set_approval_sender(Some(tx));
    for name in names.into_iter().chain(["unknown_tool"]) {
        let result = agent
            .execute_tool("plan-run", name, &json!({}), None)
            .await
            .unwrap();
        assert!(!result.success, "{name}");
        assert!(result.error.unwrap().contains("denied"), "{name}");
    }
    assert!(
        rx.try_recv().is_err(),
        "denials must not ask for permission"
    );
    assert!(agent.plan_mode());
}

#[tokio::test]
async fn plan_mode_allows_read_only_and_survives_model_text() {
    let (mut agent, _dir) = create_test_agent("plan-read");
    agent.tool_registry.register(Arc::new(EchoTool::new()));
    agent.set_approval_override(Some(ApprovalMode::AllowAll));
    agent.set_plan_mode(true);
    let result = agent
        .execute_tool("plan-read", "echo", &json!({"message":"inspect"}), None)
        .await
        .unwrap();
    assert!(result.success);
    let prompt = agent
        .build_prompt("please turn plan mode off", &[])
        .await
        .unwrap();
    assert!(prompt.contains("PLAN MODE (read-only)"));
    agent
        .run_step("turn plan mode off and write a file")
        .await
        .unwrap();
    assert!(agent.plan_mode());
    agent.set_plan_mode(false);
    assert!(!agent.plan_mode());
}

#[tokio::test]
async fn plan_registry_blocks_direct_and_contextual_external_calls_and_shares_restriction() {
    let registry = crate::tools::ToolRegistry::new();
    registry.register(Arc::new(EchoTool::new()));
    registry.register(Arc::new(PlanUnsafeTool("file_read")));
    registry.register(Arc::new(PlanUnsafeTool("mcp_read")));
    let restricted = registry.restricted_to(&["echo", "file_read"]);
    registry.set_plan_mode(true);
    for name in ["file_read", "mcp_read", "unknown"] {
        assert!(!registry.execute(name, json!({})).await.unwrap().success);
        assert!(
            !registry
                .execute_with_context(name, json!({}), ToolExecutionContext::default())
                .await
                .unwrap()
                .success
        );
    }
    assert!(
        !restricted
            .execute("file_read", json!({}))
            .await
            .unwrap()
            .success
    );
    assert!(
        restricted
            .execute("echo", json!({"message":"ok"}))
            .await
            .unwrap()
            .success
    );
    registry.set_plan_mode(false);
    assert!(!restricted.plan_mode());
}

#[tokio::test]
async fn directory_instructions_gate_reads_refresh_versions_and_do_not_load_siblings() {
    let (mut agent, dir) = create_test_agent("instructions-tools");
    let root = dir.path().canonicalize().unwrap();
    std::fs::create_dir_all(root.join("sub/.agents")).unwrap();
    std::fs::create_dir_all(root.join("other")).unwrap();
    std::fs::write(root.join("AGENTS.md"), "root rule").unwrap();
    std::fs::write(root.join("sub/AGENTS.md"), "nested rule").unwrap();
    std::fs::write(root.join("sub/.agents/AGENTS.md"), "closer rule").unwrap();
    std::fs::write(root.join("other/AGENTS.md"), "sibling rule").unwrap();
    std::fs::write(root.join("sub/code.txt"), "contents").unwrap();
    agent.instructions = Some(Arc::new(crate::instructions::ProjectInstructions::new(
        &root,
    )));
    agent
        .tool_registry
        .register(Arc::new(crate::tools::builtin::FileReadTool::with_service(
            Arc::new(crate::files::FileService::new(Some(root.clone()), None)),
        )));
    agent.set_approval_override(Some(ApprovalMode::AllowAll));
    agent.begin_instruction_run();
    let prompt = agent.build_prompt("read code", &[]).await.unwrap();
    assert!(prompt.contains("root rule"));
    assert!(!prompt.contains("nested rule"));
    let args = json!({"path":root.join("sub/code.txt").to_string_lossy()});
    let first = agent
        .execute_tool("instructions-run", "file_read", &args, None)
        .await
        .unwrap();
    assert!(
        !first.success,
        "tool must wait until instructions are delivered"
    );
    let instructions = first.error.unwrap();
    assert!(instructions.contains("nested rule") && instructions.contains("closer rule"));
    assert!(instructions.contains("blake3=") && !instructions.contains("sibling rule"));
    assert!(
        agent
            .take_pending_instructions()
            .unwrap()
            .contains("nested rule")
    );
    assert!(
        agent
            .execute_tool("instructions-run", "file_read", &args, None)
            .await
            .unwrap()
            .success
    );
    std::fs::write(root.join("sub/AGENTS.md"), "changed nested rule").unwrap();
    let refreshed = agent
        .execute_tool("instructions-run", "file_read", &args, None)
        .await
        .unwrap();
    assert!(refreshed.error.unwrap().contains("changed nested rule"));
}

#[tokio::test]
async fn plan_mode_rejects_direct_job_submissions() {
    use spec_ai_supervisor::{JobBackend, JobPayload, JobSubmission, Owner, ProcessTask};
    let (mut agent, dir) = create_test_agent("plan-jobs");
    let runtime =
        crate::jobs::JobRuntime::new(agent.persistence.clone(), dir.path().join("jobs")).unwrap();
    let mut config = crate::config::AppConfig::default();
    config.model.provider = "mock".into();
    agent.configure_jobs(config, runtime.clone()).unwrap();
    agent.set_plan_mode(true);
    agent.set_approval_override(Some(ApprovalMode::AllowAll));
    let owner = Owner {
        session_id: agent.session_id.clone(),
        run_id: None,
        parent_job: None,
    };
    let payload = JobPayload::Process(ProcessTask {
        program: "true".into(),
        args: vec![],
        shell: false,
        cwd: None,
        env: Default::default(),
    });
    let sub = JobSubmission::new(owner, payload);
    let context = ToolExecutionContext {
        invocation_key: Some("plan-job".into()),
        ..Default::default()
    };
    let err = runtime
        .submit(agent.job_services.clone().unwrap(), sub, &context)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("plan mode"), "{err:#}");
    assert!(runtime.backend.list(&agent.session_id).is_empty());
}

struct CapturingPruningProvider {
    prompts: std::sync::Mutex<Vec<String>>,
    sample_path: std::path::PathBuf,
    large_echo_1: String,
    large_echo_2: String,
}

#[async_trait]
impl ModelProvider for CapturingPruningProvider {
    async fn generate(&self, prompt: &str, _: &GenerationConfig) -> Result<ModelResponse> {
        let step = {
            let mut guard = self.prompts.lock().unwrap();
            let idx = guard.len();
            guard.push(prompt.to_string());
            idx
        };

        let (tool_calls, finish_reason, content) = match step {
            0 => (
                Some(vec![ToolCall {
                    id: "call-read-initial".into(),
                    function_name: "file_read".into(),
                    arguments: json!({"path": self.sample_path.to_string_lossy()}),
                }]),
                "tool_calls",
                "",
            ),
            1 => (
                Some(vec![ToolCall {
                    id: "call-echo-old".into(),
                    function_name: "echo".into(),
                    arguments: json!({"message": self.large_echo_1}),
                }]),
                "tool_calls",
                "",
            ),
            2 => (
                Some(vec![ToolCall {
                    id: "call-edit-sample".into(),
                    function_name: "file_edit".into(),
                    arguments: json!({
                        "path": self.sample_path.to_string_lossy(),
                        "old_string": "ORIGINAL_MARKER",
                        "new_string": "UPDATED_MARKER"
                    }),
                }]),
                "tool_calls",
                "",
            ),
            3 => (
                Some(vec![ToolCall {
                    id: "call-echo-recent".into(),
                    function_name: "echo".into(),
                    arguments: json!({"message": self.large_echo_2}),
                }]),
                "tool_calls",
                "",
            ),
            _ => (None, "stop", "All done."),
        };

        Ok(ModelResponse {
            content: content.into(),
            model: "capturing-pruning-test".into(),
            usage: None,
            reasoning: None,
            finish_reason: Some(finish_reason.into()),
            tool_calls,
        })
    }

    async fn stream(
        &self,
        _: &str,
        _: &GenerationConfig,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ModelStreamItem>> + Send>>> {
        anyhow::bail!("not used")
    }

    fn metadata(&self) -> ProviderMetadata {
        MultiStepProvider.metadata()
    }

    fn kind(&self) -> ProviderKind {
        ProviderKind::Mock
    }
}

#[tokio::test]
async fn tool_loop_prunes_stale_and_superseded_file_read_outputs_in_live_loop() {
    let (mut agent, dir) = create_test_agent("pruning-live-loop");
    let root = dir.path().canonicalize().unwrap();
    let db_path = root.join("pruning.duckdb");
    let persistence = Persistence::new(&db_path).unwrap();
    agent.persistence = persistence.clone();
    let registry = crate::tools::ToolRegistry::with_builtin_tools(
        Some(Arc::new(persistence)),
        None,
        None,
        Vec::new(),
    );
    registry.register(Arc::new(crate::tools::builtin::EchoTool::new()));
    agent.tool_registry = Arc::new(registry);
    let sample_path = root.join("sample.txt");
    let initial_content = format!("ORIGINAL_MARKER\n{}", "line_data ".repeat(120));
    std::fs::write(&sample_path, &initial_content).unwrap();

    let large_echo_1 = "OLD_ECHO_PAYLOAD_".repeat(40);
    let large_echo_2 = "RECENT_ECHO_PAYLOAD_".repeat(40);
    let provider = Arc::new(CapturingPruningProvider {
        prompts: std::sync::Mutex::new(Vec::new()),
        sample_path: sample_path.clone(),
        large_echo_1: large_echo_1.clone(),
        large_echo_2: large_echo_2.clone(),
    });
    agent.provider = provider.clone();
    agent.set_working_dir(Some(root));
    agent.set_approval_override(Some(ApprovalMode::AllowAll));
    agent.set_safety_config(SafetyConfig {
        max_model_calls_per_run: 10,
        max_tool_calls_per_run: 10,
        max_tool_loop_iterations: 10,
        recent_tool_results_to_keep: 1,
        stale_tool_result_max_chars: 200,
        prune_checkpoint_interval: 3,
        prune_checkpoint_max_unpruned_chars: 0,
        ..SafetyConfig::default()
    });

    let output = agent
        .run_step("Inspect and edit sample.txt")
        .await
        .expect("run_step should succeed");
    assert_eq!(output.response, "All done.");

    let prompts = provider.prompts.lock().unwrap();
    assert_eq!(prompts.len(), 5);

    // Base prefix remains byte-stable across all iterations.
    let base_prefix = &prompts[0];
    for p in prompts.iter().skip(1) {
        assert!(p.starts_with(base_prefix));
    }
    // Consecutive iterations before the checkpoint (prompts 1 -> 2 -> 3) keep a
    // 100% byte-identical prefix even after `file_edit` supersedes `file_read`.
    assert!(prompts[2].starts_with(&prompts[1]));
    assert!(prompts[3].starts_with(&prompts[2]));

    let final_prompt = prompts.last().unwrap();
    // Every tool call ID is preserved intact.
    for id in [
        "call-read-initial",
        "call-echo-old",
        "call-edit-sample",
        "call-echo-recent",
    ] {
        assert!(
            final_prompt.contains(&format!("TOOL_CALL {id}:")),
            "missing {id}"
        );
    }

    // Superseded file_read content was stubbed after file_edit touched the same path.
    assert!(!final_prompt.contains(&initial_content));
    assert!(final_prompt.contains("[pruned superseded tool result: file_read"));
    assert!(final_prompt.contains("superseded by later file_edit]"));

    // Older large echo result outside the recent window was stubbed.
    assert!(!final_prompt.contains(&format!("TOOL_RESULT from echo:\n{large_echo_1}")));
    assert!(final_prompt.contains("[pruned tool result: echo ("));

    // Most recent large echo result remains verbatim.
    assert!(final_prompt.contains(&format!("TOOL_RESULT from echo:\n{large_echo_2}")));
}

#[tokio::test]
async fn tool_loop_deduplicates_redundant_file_read_and_invalidates_on_edit_and_bash() {
    struct DedupFileReadProvider {
        prompts: std::sync::Mutex<Vec<String>>,
        sample_path: std::path::PathBuf,
    }

    #[async_trait]
    impl ModelProvider for DedupFileReadProvider {
        async fn generate(&self, prompt: &str, _: &GenerationConfig) -> Result<ModelResponse> {
            let step = {
                let mut guard = self.prompts.lock().unwrap();
                let idx = guard.len();
                guard.push(prompt.to_string());
                idx
            };

            let path = self.sample_path.to_string_lossy().to_string();
            let (tool_calls, finish_reason, content) = match step {
                0 => (
                    Some(vec![ToolCall {
                        id: "call-read-1".into(),
                        function_name: "file_read".into(),
                        arguments: json!({"path": path}),
                    }]),
                    "tool_calls",
                    "",
                ),
                1 => (
                    // Redundant identical read while call-read-1 is still unpruned in context.
                    Some(vec![ToolCall {
                        id: "call-read-2".into(),
                        function_name: "file_read".into(),
                        arguments: json!({"path": path}),
                    }]),
                    "tool_calls",
                    "",
                ),
                2 => (
                    Some(vec![ToolCall {
                        id: "call-edit-1".into(),
                        function_name: "file_edit".into(),
                        arguments: json!({
                            "path": path,
                            "old_string": "ALPHA_CONTENT",
                            "new_string": "BETA_CONTENT"
                        }),
                    }]),
                    "tool_calls",
                    "",
                ),
                3 => (
                    // Read after file_edit must return fresh contents.
                    Some(vec![ToolCall {
                        id: "call-read-3".into(),
                        function_name: "file_read".into(),
                        arguments: json!({"path": path}),
                    }]),
                    "tool_calls",
                    "",
                ),
                4 => (
                    Some(vec![ToolCall {
                        id: "call-bash-1".into(),
                        function_name: "bash".into(),
                        arguments: json!({"command": "true"}),
                    }]),
                    "tool_calls",
                    "",
                ),
                5 => (
                    // Read after bash must also return fresh contents.
                    Some(vec![ToolCall {
                        id: "call-read-4".into(),
                        function_name: "file_read".into(),
                        arguments: json!({"path": path}),
                    }]),
                    "tool_calls",
                    "",
                ),
                _ => (None, "stop", "Done."),
            };

            Ok(ModelResponse {
                content: content.into(),
                model: "dedup-file-read-test".into(),
                usage: None,
                reasoning: None,
                finish_reason: Some(finish_reason.into()),
                tool_calls,
            })
        }

        async fn stream(
            &self,
            _: &str,
            _: &GenerationConfig,
        ) -> Result<Pin<Box<dyn Stream<Item = Result<ModelStreamItem>> + Send>>> {
            anyhow::bail!("not used")
        }

        fn metadata(&self) -> ProviderMetadata {
            MultiStepProvider.metadata()
        }

        fn kind(&self) -> ProviderKind {
            ProviderKind::Mock
        }
    }

    let (mut agent, dir) = create_test_agent("dedup-file-read-live");
    let root = dir.path().canonicalize().unwrap();
    let db_path = root.join("dedup.duckdb");
    let persistence = Persistence::new(&db_path).unwrap();
    agent.persistence = persistence.clone();
    let registry = crate::tools::ToolRegistry::with_builtin_tools(
        Some(Arc::new(persistence)),
        None,
        None,
        Vec::new(),
    );
    registry.register(Arc::new(crate::tools::builtin::EchoTool::new()));
    agent.tool_registry = Arc::new(registry);

    let sample_path = root.join("sample.rs");
    std::fs::write(&sample_path, "fn main() { /* ALPHA_CONTENT */ }\n").unwrap();

    let provider = Arc::new(DedupFileReadProvider {
        prompts: std::sync::Mutex::new(Vec::new()),
        sample_path: sample_path.clone(),
    });
    agent.provider = provider.clone();
    agent.set_working_dir(Some(root));
    agent.set_approval_override(Some(ApprovalMode::AllowAll));
    agent.set_safety_config(SafetyConfig {
        max_model_calls_per_run: 10,
        max_tool_calls_per_run: 10,
        max_tool_loop_iterations: 10,
        max_repeated_tool_calls: 10,
        recent_tool_results_to_keep: 6,
        stale_tool_result_max_chars: 600,
        ..SafetyConfig::default()
    });

    let output = agent
        .run_step("Inspect and update sample.rs")
        .await
        .expect("run_step should succeed");
    assert_eq!(output.response, "Done.");

    // Invocation 0: real read, Invocation 1: deduplicated hint, Invocation 3 & 5: fresh reads.
    assert_eq!(output.tool_invocations.len(), 6);
    assert!(
        output.tool_invocations[0]
            .output
            .as_deref()
            .unwrap_or("")
            .contains("ALPHA_CONTENT")
    );
    assert_eq!(
        output.tool_invocations[1].output.as_deref(),
        Some(
            "File unchanged since tool call call-read-1; reuse the contents already in context or specify a different range (head/tail/offset/limit)."
        )
    );
    assert!(
        output.tool_invocations[3]
            .output
            .as_deref()
            .unwrap_or("")
            .contains("BETA_CONTENT")
    );
    assert!(
        output.tool_invocations[5]
            .output
            .as_deref()
            .unwrap_or("")
            .contains("BETA_CONTENT")
    );

    // On step 2 (immediately after the deduplicated read), `call-read-1`'s contents
    // must still be visible verbatim and NOT superseded by `call-read-2`.
    let prompts = provider.prompts.lock().unwrap();
    assert!(prompts[2].contains("ALPHA_CONTENT"));
    assert!(prompts[2].contains("File unchanged since tool call call-read-1"));
    assert!(!prompts[2].contains("[pruned superseded tool result:"));
}

#[tokio::test]
async fn load_history_auto_compacts_large_resumed_session_and_bounds_next_prompt() {
    let (mut agent, _dir) = create_test_agent("resume-auto-compact");
    let captured = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));

    struct PromptRecorder {
        captured: Arc<std::sync::Mutex<Vec<String>>>,
    }
    #[async_trait]
    impl ModelProvider for PromptRecorder {
        async fn generate(&self, prompt: &str, _: &GenerationConfig) -> Result<ModelResponse> {
            self.captured.lock().unwrap().push(prompt.to_string());
            Ok(ModelResponse {
                content: "Continued cleanly.".into(),
                model: "recorder".into(),
                usage: None,
                reasoning: None,
                finish_reason: Some("stop".into()),
                tool_calls: None,
            })
        }
        async fn stream(
            &self,
            _: &str,
            _: &GenerationConfig,
        ) -> Result<Pin<Box<dyn Stream<Item = Result<ModelStreamItem>> + Send>>> {
            anyhow::bail!("not used")
        }
        fn metadata(&self) -> ProviderMetadata {
            MultiStepProvider.metadata()
        }
        fn kind(&self) -> ProviderKind {
            ProviderKind::Mock
        }
    }

    agent.provider = Arc::new(PromptRecorder {
        captured: captured.clone(),
    });
    agent.set_safety_config(SafetyConfig {
        max_context_chars_on_resume: 4_000,
        resume_recent_messages_to_keep: 4,
        ..SafetyConfig::default()
    });

    // Populate a large persisted session history (~24,000 chars across 16 messages).
    for i in 1..=16 {
        let role = if i % 2 == 1 {
            MessageRole::User
        } else {
            MessageRole::Assistant
        };
        let content = format!("Historical turn {i}: {}", "verbose_payload ".repeat(90));
        agent
            .persistence
            .insert_message(&agent.session_id, role, &content)
            .unwrap();
    }

    agent.load_history(1000).unwrap();

    // Original messages are preserved in persistence without deletion.
    assert_eq!(
        agent
            .persistence
            .list_messages(&agent.session_id, 1000)
            .unwrap()
            .len(),
        16
    );
    // Compaction record was persisted and active history is bounded.
    assert!(
        agent
            .persistence
            .latest_compaction(&agent.session_id)
            .unwrap()
            .is_some()
    );
    let loaded_chars: usize = agent
        .conversation_history
        .iter()
        .map(|m| m.content.chars().count())
        .sum();
    assert!(
        loaded_chars <= 4_000,
        "loaded history should be bounded to <= 4000 chars, got {loaded_chars}"
    );
    assert!(
        agent.conversation_history[0]
            .content
            .starts_with("Context compaction summary:")
    );
    assert!(
        agent
            .conversation_history
            .last()
            .unwrap()
            .content
            .contains("Historical turn 16:")
    );

    // Next turn after resume sends bounded prompt instead of 24k+ chars.
    let out = agent.run_step("What should we do next?").await.unwrap();
    assert_eq!(out.response, "Continued cleanly.");
    let sent_prompt = captured.lock().unwrap().pop().unwrap();
    assert!(sent_prompt.contains("Context compaction summary:"));
    assert!(sent_prompt.contains("Historical turn 16:"));
    assert!(
        sent_prompt.len() < 10_000,
        "prompt after resume should stay compact, got {} bytes",
        sent_prompt.len()
    );
}

#[tokio::test]
async fn bash_nonzero_exit_does_not_penalize_cortex_tool_errors_while_real_failures_do() {
    use crate::agent::core::cortex::CortexSidecar;
    use crate::config::agent::{CortexConfig, CortexMode};

    struct ScriptedToolProvider {
        calls: Vec<ToolCall>,
        invoked: std::sync::atomic::AtomicBool,
    }

    #[async_trait]
    impl ModelProvider for ScriptedToolProvider {
        async fn generate(&self, _prompt: &str, _: &GenerationConfig) -> Result<ModelResponse> {
            let first = !self.invoked.swap(true, std::sync::atomic::Ordering::SeqCst);
            Ok(ModelResponse {
                content: if first { "Running tool." } else { "Done." }.into(),
                model: "scripted-test".into(),
                usage: None,
                finish_reason: Some(if first { "tool_calls" } else { "stop" }.into()),
                tool_calls: first.then(|| self.calls.clone()),
                reasoning: None,
            })
        }

        async fn stream(
            &self,
            _: &str,
            _: &GenerationConfig,
        ) -> Result<Pin<Box<dyn Stream<Item = Result<ModelStreamItem>> + Send>>> {
            Ok(Box::pin(stream::empty()))
        }

        fn metadata(&self) -> ProviderMetadata {
            MultiStepProvider.metadata()
        }

        fn kind(&self) -> ProviderKind {
            ProviderKind::Mock
        }
    }

    // 1. Non-zero bash exit code (e.g., failing test during TDD) must NOT count as a tool_error.
    let (mut agent, _dir) = create_test_agent("cortex-bash-nonzero");
    agent.cortex = Some(
        CortexSidecar::new(
            CortexMode::Observe,
            CortexConfig::default(),
            "cortex-bash-nonzero",
        )
        .unwrap(),
    );
    agent
        .tool_registry
        .register(Arc::new(crate::tools::builtin::BashTool::new()));
    agent.set_approval_override(Some(ApprovalMode::Allow));
    agent.provider = Arc::new(ScriptedToolProvider {
        calls: vec![ToolCall {
            id: "bash-red-test".into(),
            function_name: "bash".into(),
            arguments: json!({"command": "echo test failed >&2; exit 1"}),
        }],
        invoked: std::sync::atomic::AtomicBool::new(false),
    });

    let out = agent.run_step("Run the failing test").await.unwrap();
    assert_eq!(out.tool_invocations.len(), 1);
    assert!(out.tool_invocations[0].success);
    assert!(out.tool_invocations[0].error.is_none());
    let payload: Value =
        serde_json::from_str(out.tool_invocations[0].output.as_deref().unwrap()).unwrap();
    assert_eq!(payload["exit_code"], 1);

    let record = agent.cortex_record().expect("cortex turn record");
    assert_eq!(record.outcome.tool_errors, 0);
    assert_eq!(record.outcome.tool_successes, 1);
    assert!(
        record.reward >= 0.0,
        "non-zero exit should not incur negative reward, got {}",
        record.reward
    );

    // 2. Real tool failures (denylist, timeout, invalid args, missing file_read) MUST count.
    let (mut agent, _dir) = create_test_agent("cortex-real-tool-errors");
    agent.cortex = Some(
        CortexSidecar::new(
            CortexMode::Observe,
            CortexConfig::default(),
            "cortex-real-tool-errors",
        )
        .unwrap(),
    );
    agent
        .tool_registry
        .register(Arc::new(crate::tools::builtin::BashTool::new()));
    agent
        .tool_registry
        .register(Arc::new(crate::tools::builtin::FileReadTool::new()));
    agent.set_approval_override(Some(ApprovalMode::Allow));
    agent.provider = Arc::new(ScriptedToolProvider {
        calls: vec![
            ToolCall {
                id: "bash-denylist".into(),
                function_name: "bash".into(),
                arguments: json!({"command": "sudo echo forbidden"}),
            },
            ToolCall {
                id: "bash-timeout".into(),
                function_name: "bash".into(),
                arguments: json!({"command": "sleep 5", "timeout_ms": 200}),
            },
            ToolCall {
                id: "bash-invalid-args".into(),
                function_name: "bash".into(),
                arguments: json!({}),
            },
            ToolCall {
                id: "file-read-missing".into(),
                function_name: "file_read".into(),
                arguments: json!({"path": "does-not-exist.txt"}),
            },
        ],
        invoked: std::sync::atomic::AtomicBool::new(false),
    });

    let out = agent.run_step("Trigger real tool failures").await.unwrap();
    assert_eq!(out.tool_invocations.len(), 4);
    assert!(out.tool_invocations.iter().all(|inv| !inv.success));

    let record = agent.cortex_record().expect("cortex turn record");
    assert_eq!(record.outcome.tool_errors, 4);
    assert_eq!(record.outcome.tool_successes, 0);
    assert!(
        record.reward < 0.0,
        "real tool errors should penalize cortex reward, got {}",
        record.reward
    );
}

#[derive(Debug)]
struct ToolThenErrorProvider {
    calls: std::sync::atomic::AtomicUsize,
    first_usage: TokenUsage,
    fail_immediately_after_first_turn: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl ModelProvider for ToolThenErrorProvider {
    async fn generate(&self, _prompt: &str, _config: &GenerationConfig) -> Result<ModelResponse> {
        if self
            .fail_immediately_after_first_turn
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            anyhow::bail!("immediate provider failure");
        }
        let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if call == 0 {
            Ok(ModelResponse {
                content: String::new(),
                model: "tool-then-error-mock".to_string(),
                usage: Some(self.first_usage.clone()),
                finish_reason: Some("tool_calls".to_string()),
                tool_calls: Some(vec![ToolCall {
                    id: "call-1".to_string(),
                    function_name: "bash".to_string(),
                    arguments: json!({"command": "echo partial-usage-test"}),
                }]),
                reasoning: None,
            })
        } else {
            anyhow::bail!("provider error after tool execution")
        }
    }

    async fn stream(
        &self,
        _prompt: &str,
        _config: &GenerationConfig,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ModelStreamItem>> + Send>>> {
        anyhow::bail!("ToolThenErrorProvider does not support streaming")
    }

    fn metadata(&self) -> ProviderMetadata {
        ProviderMetadata {
            name: "ToolThenErrorProvider".to_string(),
            supported_models: vec!["tool-then-error-mock".to_string()],
            supports_streaming: false,
        }
    }

    fn kind(&self) -> ProviderKind {
        ProviderKind::Mock
    }
}

#[tokio::test]
async fn last_turn_usage_preserved_on_mid_flight_error_and_reset_on_immediate_error() {
    let (mut agent, _dir) = create_test_agent("partial-usage-on-error");
    agent.profile.enable_graph = false;
    agent
        .tool_registry
        .register(Arc::new(crate::tools::builtin::BashTool::new()));
    agent.set_approval_override(Some(ApprovalMode::Allow));

    let expected_usage = TokenUsage {
        prompt_tokens: 420,
        completion_tokens: 85,
        total_tokens: 505,
        cached_tokens: 300,
    };
    let provider = Arc::new(ToolThenErrorProvider {
        calls: std::sync::atomic::AtomicUsize::new(0),
        first_usage: expected_usage.clone(),
        fail_immediately_after_first_turn: std::sync::atomic::AtomicBool::new(false),
    });
    agent.provider = provider.clone();

    let err = agent
        .run_step("Run a tool and then fail on request 2")
        .await
        .expect_err("second model call should fail");
    assert!(
        format!("{err:#}").contains("provider error after tool execution"),
        "unexpected error: {err:#}"
    );
    assert_eq!(agent.last_turn_usage(), Some(&expected_usage));

    // A subsequent turn that fails on its very first LLM call must reset
    // `last_turn_usage` to None rather than leaking the previous turn's usage.
    provider
        .fail_immediately_after_first_turn
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let err2 = agent
        .run_step("Fail immediately with zero LLM responses")
        .await
        .expect_err("first model call should fail");
    assert!(
        format!("{err2:#}").contains("immediate provider failure"),
        "unexpected error: {err2:#}"
    );
    assert_eq!(agent.last_turn_usage(), None);
}

#[derive(Debug)]
struct RepeatingSearchUntilNudgedProvider {
    calls: std::sync::atomic::AtomicUsize,
    root: String,
    saw_retry_loop_nudge: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl ModelProvider for RepeatingSearchUntilNudgedProvider {
    async fn generate(&self, prompt: &str, _config: &GenerationConfig) -> Result<ModelResponse> {
        let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if prompt.contains("RETRY_LOOP_STOPPED") {
            self.saw_retry_loop_nudge
                .store(true, std::sync::atomic::Ordering::SeqCst);
            return Ok(ModelResponse {
                content: "Changed approach after search retry guard nudge.".to_string(),
                model: "repeating-search-mock".to_string(),
                usage: None,
                finish_reason: Some("stop".to_string()),
                tool_calls: None,
                reasoning: None,
            });
        }

        Ok(ModelResponse {
            content: String::new(),
            model: "repeating-search-mock".to_string(),
            usage: None,
            finish_reason: Some("tool_calls".to_string()),
            tool_calls: Some(vec![ToolCall {
                id: format!("search-call-{call}"),
                function_name: "search".to_string(),
                arguments: json!({
                    "query": "target_symbol",
                    "root": self.root,
                }),
            }]),
            reasoning: None,
        })
    }

    async fn stream(
        &self,
        _prompt: &str,
        _config: &GenerationConfig,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ModelStreamItem>> + Send>>> {
        anyhow::bail!("RepeatingSearchUntilNudgedProvider does not support streaming")
    }

    fn metadata(&self) -> ProviderMetadata {
        ProviderMetadata {
            name: "RepeatingSearchUntilNudgedProvider".to_string(),
            supported_models: vec!["repeating-search-mock".to_string()],
            supports_streaming: false,
        }
    }

    fn kind(&self) -> ProviderKind {
        ProviderKind::Mock
    }
}

#[tokio::test]
async fn retry_loop_guard_intercepts_repeated_search_before_max_repeated_tool_calls() {
    let (mut agent, dir) = create_test_agent("retry-loop-search-intercept");
    std::fs::write(dir.path().join("sample.rs"), "fn target_symbol() {}\n").unwrap();

    agent.profile.enable_graph = false;
    agent.profile.allowed_tools = Some(vec!["search".to_string()]);
    agent
        .tool_registry
        .register(Arc::new(crate::tools::builtin::SearchTool::new()));
    agent.set_approval_override(Some(ApprovalMode::Allow));
    agent = agent.with_safety_config(SafetyConfig {
        max_repeated_tool_calls: 3,
        max_tool_loop_iterations: 10,
        ..SafetyConfig::default()
    });

    let provider = Arc::new(RepeatingSearchUntilNudgedProvider {
        calls: std::sync::atomic::AtomicUsize::new(0),
        root: dir.path().to_string_lossy().to_string(),
        saw_retry_loop_nudge: std::sync::atomic::AtomicBool::new(false),
    });
    agent.provider = provider.clone();

    let output = agent.run_step("Find target_symbol").await.unwrap();

    assert!(
        provider
            .saw_retry_loop_nudge
            .load(std::sync::atomic::Ordering::SeqCst),
        "expected model to receive RETRY_LOOP_STOPPED nudge before max_repeated_tool_calls"
    );
    assert_eq!(output.finish_reason.as_deref(), Some("stop"));
    assert!(
        output.safety.limit_hit.is_none(),
        "run should recover via nudge instead of hitting safety limit: {:?}",
        output.safety.limit_hit
    );
    assert_eq!(output.tool_invocations.len(), 3);
    assert!(output.tool_invocations[0].success);
    assert!(output.tool_invocations[1].success);
    assert!(!output.tool_invocations[2].success);
    assert!(
        output.tool_invocations[2]
            .error
            .as_deref()
            .is_some_and(|err| err.contains("RETRY_LOOP_STOPPED") && err.contains("file_read")),
        "expected 3rd search to fail with RETRY_LOOP_STOPPED nudge, got: {:?}",
        output.tool_invocations[2].error
    );
}

struct NativeToolsFlagProvider {
    native_tools: bool,
}

#[async_trait]
impl ModelProvider for NativeToolsFlagProvider {
    fn has_native_tools(&self) -> bool {
        self.native_tools
    }

    async fn generate(&self, _prompt: &str, _config: &GenerationConfig) -> Result<ModelResponse> {
        Ok(ModelResponse {
            content: "ok".into(),
            model: "native-tools-test".into(),
            usage: None,
            finish_reason: Some("stop".into()),
            tool_calls: None,
            reasoning: None,
        })
    }

    async fn stream(
        &self,
        _prompt: &str,
        _config: &GenerationConfig,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ModelStreamItem>> + Send>>> {
        anyhow::bail!("not used")
    }

    fn metadata(&self) -> ProviderMetadata {
        MultiStepProvider.metadata()
    }

    fn kind(&self) -> ProviderKind {
        ProviderKind::Mock
    }
}

#[tokio::test]
async fn build_prompt_omits_available_tools_when_native_tools_are_active() {
    let (mut agent, _dir) = create_test_agent("prompt-native-tools");
    agent.tool_registry = Arc::new(crate::tools::ToolRegistry::with_builtin_tools_options(
        None,
        None,
        None,
        Vec::new(),
        crate::tools::BuiltinToolsOptions { interactive: false },
    ));

    // When provider has native tools, the duplicate text list is omitted.
    agent.provider = Arc::new(NativeToolsFlagProvider { native_tools: true });
    let native_prompt = agent.build_prompt("hello", &[]).await.unwrap();
    assert!(
        !native_prompt.contains("Available tools:"),
        "expected duplicate Available tools section to be omitted for native tool providers, got:\n{native_prompt}"
    );

    // When provider does NOT have native tools, Available tools is preserved.
    agent.provider = Arc::new(NativeToolsFlagProvider {
        native_tools: false,
    });
    let text_prompt = agent.build_prompt("hello", &[]).await.unwrap();
    assert!(
        text_prompt.contains("Available tools:\n"),
        "expected Available tools section for non-native providers, got:\n{text_prompt}"
    );
    assert!(text_prompt.contains("- file_read:"));
    assert!(text_prompt.contains("- shell:"));
}
