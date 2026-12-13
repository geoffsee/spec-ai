//! End-to-end integration tests for `spec-ai-acp` driving a real ACP v1 client
//! against `AcpServer` over async duplex byte pipes.

use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::{ConnectionTo, Responder, schema as v1};
use agent_client_protocol::{Agent, ByteStreams, Client, Error, ErrorCode};
use async_stream::stream;
use async_trait::async_trait;
use futures::Stream;
use serde_json::json;
use spec_ai_acp::{AcpServer, AcpServerOptions};
use spec_ai_config::config::{AppConfig, ApprovalMode, DatabaseConfig, ModelConfig};
use spec_ai_core::agent::model::{
    GenerationConfig, ModelProvider, ModelResponse, ModelStreamItem, ProviderKind,
    ProviderMetadata, TokenUsage, ToolCall as CoreToolCall,
};
use spec_ai_core::agent::providers::MockProvider;
use tempfile::TempDir;
use tokio::sync::{Notify, oneshot};
use tokio_util::compat::{TokioAsyncReadCompatExt as _, TokioAsyncWriteCompatExt as _};

const TEST_TIMEOUT: Duration = Duration::from_secs(15);

fn test_app_config(catalog_dir: &Path) -> AppConfig {
    AppConfig {
        database: DatabaseConfig {
            path: catalog_dir.join("sessions.duckdb"),
        },
        model: ModelConfig {
            provider: "mock".to_string(),
            model_name: Some("mock-model".to_string()),
            ..Default::default()
        },
        ..Default::default()
    }
}

/// Spawn `AcpServer` connected over real `tokio::io::duplex` byte streams and
/// return the client-side `ByteStreams` transport plus the server join handle.
fn spawn_duplex_server(
    options: AcpServerOptions,
) -> (
    ByteStreams<
        tokio_util::compat::Compat<tokio::io::WriteHalf<tokio::io::DuplexStream>>,
        tokio_util::compat::Compat<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
    >,
    tokio::task::JoinHandle<anyhow::Result<()>>,
) {
    let (client_to_server, server_from_client) = tokio::io::duplex(64 * 1024);
    let (server_to_client, client_from_server) = tokio::io::duplex(64 * 1024);

    let (_unused_r1, client_write) = tokio::io::split(client_to_server);
    let (server_read, _unused_w1) = tokio::io::split(server_from_client);

    let (_unused_r2, server_write) = tokio::io::split(server_to_client);
    let (client_read, _unused_w2) = tokio::io::split(client_from_server);

    let server = AcpServer::new(options).expect("construct AcpServer");
    let server_task =
        tokio::spawn(async move { server.serve_streams(server_read, server_write).await });

    let client_transport = ByteStreams::new(client_write.compat_write(), client_read.compat());
    (client_transport, server_task)
}

fn record_replayed_update(replayed_sink: &Mutex<Vec<(String, String)>>, update: v1::SessionUpdate) {
    match update {
        v1::SessionUpdate::UserMessageChunk(chunk) => {
            if let v1::ContentBlock::Text(text) = chunk.content {
                replayed_sink
                    .lock()
                    .unwrap()
                    .push(("user".to_string(), text.text));
            }
        },
        v1::SessionUpdate::AgentMessageChunk(chunk) => {
            if let v1::ContentBlock::Text(text) = chunk.content {
                replayed_sink
                    .lock()
                    .unwrap()
                    .push(("assistant".to_string(), text.text));
            }
        },
        _ => {},
    }
}

fn desired_once_permission_kind(approve: bool) -> v1::PermissionOptionKind {
    if approve {
        v1::PermissionOptionKind::AllowOnce
    } else {
        v1::PermissionOptionKind::RejectOnce
    }
}

fn respond_with_permission_kind(
    request: &v1::RequestPermissionRequest,
    responder: Responder<v1::RequestPermissionResponse>,
    desired_kind: v1::PermissionOptionKind,
) -> Result<(), Error> {
    let option_id = request
        .options
        .iter()
        .find(|opt| opt.kind == desired_kind)
        .expect("matching permission option kind")
        .option_id
        .clone();
    responder.respond(v1::RequestPermissionResponse::new(
        v1::RequestPermissionOutcome::Selected(v1::SelectedPermissionOutcome::new(option_id)),
    ))
}

fn spawn_cancelled_permission_response(
    responder: Responder<v1::RequestPermissionResponse>,
    cx: &ConnectionTo<Agent>,
) -> Result<(), Error> {
    let cancel = responder.cancellation();
    cx.spawn(async move {
        cancel.cancelled().await;
        responder.respond(v1::RequestPermissionResponse::new(
            v1::RequestPermissionOutcome::Cancelled,
        ))
    })
}

/// Provider whose `generate`/`generate_with_deltas` fail if invoked, proving that a session
/// with `allowed_tools = Some([])` uses `run_step_streaming` rather than the interactive loop.
struct StreamOnlyStrictProvider;

#[async_trait]
impl ModelProvider for StreamOnlyStrictProvider {
    async fn generate(
        &self,
        _prompt: &str,
        _config: &GenerationConfig,
    ) -> anyhow::Result<ModelResponse> {
        anyhow::bail!("StreamOnlyStrictProvider must not take the interactive generate path")
    }

    async fn stream(
        &self,
        _prompt: &str,
        _config: &GenerationConfig,
    ) -> anyhow::Result<Pin<Box<dyn Stream<Item = anyhow::Result<ModelStreamItem>> + Send>>> {
        let stream = stream! {
            yield Ok(ModelStreamItem::Content("Simple ".to_string()));
            yield Ok(ModelStreamItem::Content("stream ".to_string()));
            yield Ok(ModelStreamItem::Content("path".to_string()));
            yield Ok(ModelStreamItem::FinishReason("stop".to_string()));
        };
        Ok(Box::pin(stream))
    }

    fn metadata(&self) -> ProviderMetadata {
        ProviderMetadata {
            name: "StreamOnlyStrictProvider".to_string(),
            supported_models: vec!["stream-only".to_string()],
            supports_streaming: true,
        }
    }

    fn kind(&self) -> ProviderKind {
        ProviderKind::Mock
    }
}

#[tokio::test]
async fn initialize_new_session_and_streaming_prompt_round_trip() {
    let storage_dir = TempDir::new().unwrap();
    let project_dir = TempDir::new().unwrap();
    std::fs::create_dir_all(project_dir.path().join(".git")).unwrap();

    let multiline_fixture = "Items:\n  - one\n  - two\n";
    let options = AcpServerOptions {
        config: test_app_config(storage_dir.path()),
        provider_override: Some(Arc::new(MockProvider::new(multiline_fixture))),
        ..Default::default()
    };

    let (transport, server_task) = spawn_duplex_server(options);
    let updates: Arc<Mutex<Vec<v1::SessionNotification>>> = Arc::new(Mutex::new(Vec::new()));
    let updates_sink = updates.clone();
    let cwd = project_dir.path().canonicalize().unwrap();

    tokio::time::timeout(TEST_TIMEOUT, async move {
        Client
            .v1()
            .on_receive_notification(
                async move |notification: v1::SessionNotification, _cx| {
                    updates_sink.lock().unwrap().push(notification);
                    Ok(())
                },
                agent_client_protocol::on_receive_notification!(),
            )
            .connect_with(transport, |cx: ConnectionTo<Agent>| async move {
                let init = cx
                    .send_request(v1::InitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                assert_eq!(init.protocol_version, ProtocolVersion::V1);
                assert_eq!(
                    init.agent_info.as_ref().map(|i| i.name.as_str()),
                    Some("spec-ai")
                );
                assert!(init.agent_capabilities.load_session);
                assert!(init.agent_capabilities.prompt_capabilities.image);
                assert!(init.agent_capabilities.prompt_capabilities.embedded_context);
                assert!(init.agent_capabilities.session_capabilities.list.is_some());
                assert!(
                    init.agent_capabilities
                        .session_capabilities
                        .resume
                        .is_some()
                );
                assert!(init.agent_capabilities.session_capabilities.close.is_some());
                assert!(init.agent_capabilities.session_capabilities.title.is_some());

                let session = cx
                    .send_request(v1::NewSessionRequest::new(cwd.clone()))
                    .block_task()
                    .await?;

                let prompt_resp = cx
                    .send_request(v1::PromptRequest::new(
                        session.session_id.clone(),
                        vec![v1::ContentBlock::Text(v1::TextContent::new(
                            "Say hello over ACP",
                        ))],
                    ))
                    .block_task()
                    .await?;
                assert_eq!(prompt_resp.stop_reason, v1::StopReason::EndTurn);

                let captured = updates.lock().unwrap().clone();
                let chunks: Vec<String> = captured
                    .into_iter()
                    .filter(|n| n.session_id == session.session_id)
                    .filter_map(|n| match n.update {
                        v1::SessionUpdate::AgentMessageChunk(chunk) => match chunk.content {
                            v1::ContentBlock::Text(t) => Some(t.text),
                            _ => None,
                        },
                        _ => None,
                    })
                    .collect();

                // MockProvider::generate_with_deltas preserves exact multiline whitespace.
                assert!(
                    chunks.len() >= 5,
                    "expected multi-chunk streamed deltas, got {chunks:?}"
                );
                assert_eq!(chunks.concat(), multiline_fixture);
                Ok(())
            })
            .await
            .unwrap();
    })
    .await
    .expect("round-trip test timed out");

    server_task.abort();

    // Also verify the dedicated simple-stream path (`allowed_tools = Some([])`) using a provider
    // that errors if `generate` / `generate_with_deltas` is called.
    let storage_dir2 = TempDir::new().unwrap();
    let mut no_tools_cfg = test_app_config(storage_dir2.path());
    no_tools_cfg.agents.insert(
        "default".to_string(),
        spec_ai_config::config::AgentProfile {
            allowed_tools: Some(Vec::new()),
            ..Default::default()
        },
    );
    let stream_only_opts = AcpServerOptions {
        config: no_tools_cfg,
        provider_override: Some(Arc::new(StreamOnlyStrictProvider)),
        ..Default::default()
    };
    let (transport2, server_task2) = spawn_duplex_server(stream_only_opts);
    let stream_chunks = Arc::new(Mutex::new(String::new()));
    let stream_chunks_sink = stream_chunks.clone();
    let cwd2 = project_dir.path().canonicalize().unwrap();
    tokio::time::timeout(TEST_TIMEOUT, async move {
        Client
            .v1()
            .on_receive_notification(
                async move |n: v1::SessionNotification, _cx| {
                    if let v1::SessionUpdate::AgentMessageChunk(c) = n.update
                        && let v1::ContentBlock::Text(t) = c.content
                    {
                        stream_chunks_sink.lock().unwrap().push_str(&t.text);
                    }
                    Ok(())
                },
                agent_client_protocol::on_receive_notification!(),
            )
            .connect_with(transport2, |cx: ConnectionTo<Agent>| async move {
                cx.send_request(v1::InitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                let s = cx
                    .send_request(v1::NewSessionRequest::new(cwd2))
                    .block_task()
                    .await?;
                let resp = cx
                    .send_request(v1::PromptRequest::new(
                        s.session_id,
                        vec![v1::ContentBlock::Text(v1::TextContent::new("Stream only"))],
                    ))
                    .block_task()
                    .await?;
                assert_eq!(resp.stop_reason, v1::StopReason::EndTurn);
                assert_eq!(*stream_chunks.lock().unwrap(), "Simple stream path");
                Ok(())
            })
            .await
            .unwrap();
    })
    .await
    .unwrap();
    server_task2.abort();
}

#[tokio::test]
async fn session_persistence_list_title_close_load_and_resume_across_restarts() {
    let storage_dir = TempDir::new().unwrap();
    let project_dir = TempDir::new().unwrap();
    std::fs::create_dir_all(project_dir.path().join(".git")).unwrap();
    let cwd = project_dir.path().canonicalize().unwrap();
    let base_config = test_app_config(storage_dir.path());

    // Instance 1: create session, run turn, verify auto-title, rename title, close session.
    let saved_session_id = {
        let options = AcpServerOptions {
            config: base_config.clone(),
            provider_override: Some(Arc::new(MockProvider::new("First persisted answer"))),
            ..Default::default()
        };
        let (transport, server_task) = spawn_duplex_server(options);
        let cwd_clone = cwd.clone();

        let session_id = tokio::time::timeout(TEST_TIMEOUT, async move {
            let (id_tx, id_rx) = oneshot::channel();
            Client
                .v1()
                .on_receive_notification(
                    async move |_notification: v1::SessionNotification, _cx| Ok(()),
                    agent_client_protocol::on_receive_notification!(),
                )
                .connect_with(transport, |cx: ConnectionTo<Agent>| async move {
                    cx.send_request(v1::InitializeRequest::new(ProtocolVersion::V1))
                        .block_task()
                        .await?;
                    let created = cx
                        .send_request(v1::NewSessionRequest::new(cwd_clone.clone()))
                        .block_task()
                        .await?;
                    let sid = created.session_id;

                    cx.send_request(v1::PromptRequest::new(
                        sid.clone(),
                        vec![v1::ContentBlock::Text(v1::TextContent::new(
                            "Remember the secret word cobalt",
                        ))],
                    ))
                    .block_task()
                    .await?;

                    let listed = cx
                        .send_request(v1::ListSessionsRequest::new().cwd(cwd_clone.clone()))
                        .block_task()
                        .await?;
                    let found = listed
                        .sessions
                        .iter()
                        .find(|s| s.session_id == sid)
                        .expect("session should appear in session/list");
                    assert_eq!(
                        found.title.as_deref(),
                        Some("Remember the secret word cobalt")
                    );
                    assert_eq!(found.cwd, cwd_clone);
                    assert!(found.updated_at.is_some());

                    let renamed = cx
                        .send_request(v1::SetSessionTitleRequest::new(
                            sid.clone(),
                            "  Cobalt Architecture Chat  ",
                        ))
                        .block_task()
                        .await?;
                    assert_eq!(renamed.title, "Cobalt Architecture Chat");

                    cx.send_request(v1::CloseSessionRequest::new(sid.clone()))
                        .block_task()
                        .await?;

                    // Prompting a closed session returns ResourceNotFound (-32002).
                    let closed_err = cx
                        .send_request(v1::PromptRequest::new(
                            sid.clone(),
                            vec![v1::ContentBlock::Text(v1::TextContent::new("after close"))],
                        ))
                        .block_task()
                        .await
                        .expect_err("closed session should reject prompts until loaded/resumed");
                    assert_eq!(closed_err.code, ErrorCode::RESOURCE_NOT_FOUND);

                    let _ = id_tx.send(sid);
                    Ok(())
                })
                .await
                .unwrap();
            id_rx.await.unwrap()
        })
        .await
        .expect("server 1 timed out");

        server_task.abort();
        let _ = server_task.await;
        session_id
    };

    // Instance 2: list persisted sessions, `session/load` with history replay, and run a second turn.
    {
        let options = AcpServerOptions {
            config: base_config,
            provider_override: Some(Arc::new(MockProvider::new("Second persisted answer"))),
            ..Default::default()
        };
        let (transport, server_task) = spawn_duplex_server(options);
        let replayed: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let replayed_sink = replayed.clone();

        tokio::time::timeout(TEST_TIMEOUT, async move {
            Client
                .v1()
                .on_receive_notification(
                    async move |notification: v1::SessionNotification, _cx| {
                        record_replayed_update(&replayed_sink, notification.update);
                        Ok(())
                    },
                    agent_client_protocol::on_receive_notification!(),
                )
                .connect_with(transport, |cx: ConnectionTo<Agent>| async move {
                    cx.send_request(v1::InitializeRequest::new(ProtocolVersion::V1))
                        .block_task()
                        .await?;

                    // Unfiltered session/list finds the session from the catalog before opening the project.
                    let listed = cx
                        .send_request(v1::ListSessionsRequest::new())
                        .block_task()
                        .await?;
                    let summary = listed
                        .sessions
                        .iter()
                        .find(|s| s.session_id == saved_session_id)
                        .expect("persisted session listed after restart");
                    assert_eq!(summary.title.as_deref(), Some("Cobalt Architecture Chat"));

                    // Missing session returns ResourceNotFound (-32002).
                    let missing_err = cx
                        .send_request(v1::LoadSessionRequest::new(
                            "nonexistent-session-id",
                            cwd.clone(),
                        ))
                        .block_task()
                        .await
                        .expect_err("unknown session should fail");
                    assert_eq!(missing_err.code, ErrorCode::RESOURCE_NOT_FOUND);

                    // Load existing session and verify pre-response replay order.
                    cx.send_request(v1::LoadSessionRequest::new(
                        saved_session_id.clone(),
                        cwd.clone(),
                    ))
                    .block_task()
                    .await?;

                    let history_snapshot = replayed.lock().unwrap().clone();
                    assert_eq!(history_snapshot.len(), 2, "got {history_snapshot:?}");
                    assert_eq!(history_snapshot[0].0, "user");
                    assert_eq!(history_snapshot[0].1, "Remember the secret word cobalt");
                    assert_eq!(history_snapshot[1].0, "assistant");
                    assert_eq!(history_snapshot[1].1.trim(), "First persisted answer");

                    // Close and resume via session/resume (no duplicate replay).
                    replayed.lock().unwrap().clear();
                    cx.send_request(v1::CloseSessionRequest::new(saved_session_id.clone()))
                        .block_task()
                        .await?;
                    cx.send_request(v1::ResumeSessionRequest::new(
                        saved_session_id.clone(),
                        cwd.clone(),
                    ))
                    .block_task()
                    .await?;
                    assert!(
                        replayed.lock().unwrap().is_empty(),
                        "session/resume must not replay historical chunks"
                    );

                    // Prompt on resumed session succeeds.
                    let resp = cx
                        .send_request(v1::PromptRequest::new(
                            saved_session_id.clone(),
                            vec![v1::ContentBlock::Text(v1::TextContent::new(
                                "Continue our chat",
                            ))],
                        ))
                        .block_task()
                        .await?;
                    assert_eq!(resp.stop_reason, v1::StopReason::EndTurn);
                    Ok(())
                })
                .await
                .unwrap();
        })
        .await
        .expect("server 2 timed out");

        server_task.abort();
    }
}

/// Deterministic tool-calling mock provider that invokes `file_write` on its
/// first call of a turn and then summarizes the outcome on its second call.
struct FileWriteMockProvider {
    target_path: PathBuf,
    content: String,
    calls: AtomicUsize,
}

#[async_trait]
impl ModelProvider for FileWriteMockProvider {
    async fn generate(
        &self,
        prompt: &str,
        _config: &GenerationConfig,
    ) -> anyhow::Result<ModelResponse> {
        let call_num = self.calls.fetch_add(1, Ordering::SeqCst);
        let has_tool_result = prompt.contains("TOOL_RESULT from file_write:")
            || prompt.contains("Tool 'file_write' was denied");

        if !has_tool_result && call_num == 0 {
            Ok(ModelResponse {
                content: String::new(),
                model: "tool-mock".to_string(),
                usage: Some(TokenUsage {
                    prompt_tokens: 12,
                    completion_tokens: 8,
                    total_tokens: 20,
                    cached_tokens: 0,
                }),
                finish_reason: Some("tool_calls".to_string()),
                tool_calls: Some(vec![CoreToolCall {
                    id: "call-write-1".to_string(),
                    function_name: "file_write".to_string(),
                    arguments: json!({
                        "path": self.target_path,
                        "content": self.content,
                    }),
                }]),
                reasoning: None,
            })
        } else {
            let reply = if prompt.contains("was denied") {
                "Write was denied by user."
            } else {
                "File written successfully."
            };
            Ok(ModelResponse {
                content: reply.to_string(),
                model: "tool-mock".to_string(),
                usage: Some(TokenUsage {
                    prompt_tokens: 16,
                    completion_tokens: 6,
                    total_tokens: 22,
                    cached_tokens: 0,
                }),
                finish_reason: Some("stop".to_string()),
                tool_calls: None,
                reasoning: None,
            })
        }
    }

    async fn stream(
        &self,
        _prompt: &str,
        _config: &GenerationConfig,
    ) -> anyhow::Result<Pin<Box<dyn Stream<Item = anyhow::Result<ModelStreamItem>> + Send>>> {
        anyhow::bail!("tool-capable mock uses generate")
    }

    fn metadata(&self) -> ProviderMetadata {
        ProviderMetadata {
            name: "FileWriteMockProvider".to_string(),
            supported_models: vec!["tool-mock".to_string()],
            supports_streaming: false,
        }
    }

    fn kind(&self) -> ProviderKind {
        ProviderKind::Mock
    }
}

#[tokio::test]
async fn tool_permission_bridge_handles_allow_and_deny_decisions() {
    for approve in [true, false] {
        let storage_dir = TempDir::new().unwrap();
        let project_dir = TempDir::new().unwrap();
        std::fs::create_dir_all(project_dir.path().join(".git")).unwrap();
        let cwd = project_dir.path().canonicalize().unwrap();
        let target_file = cwd.join("hello_acp.txt");

        let provider = Arc::new(FileWriteMockProvider {
            target_path: target_file.clone(),
            content: "approved via ACP\n".to_string(),
            calls: AtomicUsize::new(0),
        });

        let options = AcpServerOptions {
            config: test_app_config(storage_dir.path()),
            approval_override: Some(ApprovalMode::Ask),
            provider_override: Some(provider),
            ..Default::default()
        };

        let (transport, server_task) = spawn_duplex_server(options);
        let permission_requests = Arc::new(Mutex::new(Vec::new()));
        let permission_sink = permission_requests.clone();
        let notifications = Arc::new(Mutex::new(Vec::new()));
        let notifications_sink = notifications.clone();
        let target_file_check = target_file.clone();

        tokio::time::timeout(TEST_TIMEOUT, async move {
            Client
                .v1()
                .on_receive_notification(
                    async move |notification: v1::SessionNotification, _cx| {
                        notifications_sink.lock().unwrap().push(notification.update);
                        Ok(())
                    },
                    agent_client_protocol::on_receive_notification!(),
                )
                .on_receive_request(
                    async move |request: v1::RequestPermissionRequest, responder, _cx| {
                        permission_sink.lock().unwrap().push(request.clone());
                        let desired_kind = desired_once_permission_kind(approve);
                        respond_with_permission_kind(&request, responder, desired_kind)
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .connect_with(transport, |cx: ConnectionTo<Agent>| async move {
                    cx.send_request(v1::InitializeRequest::new(ProtocolVersion::V1))
                        .block_task()
                        .await?;
                    let session = cx
                        .send_request(v1::NewSessionRequest::new(cwd))
                        .block_task()
                        .await?;

                    let resp = cx
                        .send_request(v1::PromptRequest::new(
                            session.session_id,
                            vec![v1::ContentBlock::Text(v1::TextContent::new(
                                "Write hello_acp.txt",
                            ))],
                        ))
                        .block_task()
                        .await?;
                    assert_eq!(resp.stop_reason, v1::StopReason::EndTurn);
                    Ok(())
                })
                .await
                .unwrap();
        })
        .await
        .expect("permission test timed out");

        let captured_perms = permission_requests.lock().unwrap();
        assert_eq!(captured_perms.len(), 1, "expected 1 permission prompt");
        assert_eq!(
            captured_perms[0].tool_call.fields.name.as_deref(),
            Some("file_write")
        );
        assert_eq!(
            captured_perms[0].tool_call.fields.kind,
            Some(v1::ToolKind::Edit)
        );

        assert_eq!(target_file_check.is_file(), approve);
        if approve {
            assert_eq!(
                std::fs::read_to_string(&target_file_check).unwrap(),
                "approved via ACP\n"
            );
        }

        let updates = notifications.lock().unwrap();
        assert!(
            updates
                .iter()
                .any(|u| matches!(u, v1::SessionUpdate::ToolCall(_))),
            "expected ToolCall session update, got {updates:?}"
        );
        let expected_terminal_status = if approve {
            v1::ToolCallStatus::Completed
        } else {
            v1::ToolCallStatus::Failed
        };
        assert!(
            updates.iter().any(|u| matches!(
                u,
                v1::SessionUpdate::ToolCallUpdate(tu)
                    if tu.fields.status == Some(expected_terminal_status)
            )),
            "expected terminal ToolCallUpdate with status {expected_terminal_status:?}, got {updates:?}"
        );

        server_task.abort();
    }
}

#[tokio::test]
async fn allow_all_and_deny_modes_do_not_send_permission_requests() {
    for (mode, expect_file) in [(ApprovalMode::AllowAll, true), (ApprovalMode::Deny, false)] {
        let storage_dir = TempDir::new().unwrap();
        let project_dir = TempDir::new().unwrap();
        std::fs::create_dir_all(project_dir.path().join(".git")).unwrap();
        let cwd = project_dir.path().canonicalize().unwrap();
        let target_file = cwd.join("policy_mode.txt");

        let provider = Arc::new(FileWriteMockProvider {
            target_path: target_file.clone(),
            content: "direct policy\n".to_string(),
            calls: AtomicUsize::new(0),
        });

        let options = AcpServerOptions {
            config: test_app_config(storage_dir.path()),
            approval_override: Some(mode),
            provider_override: Some(provider),
            ..Default::default()
        };

        let (transport, server_task) = spawn_duplex_server(options);
        let permission_count = Arc::new(AtomicUsize::new(0));
        let permission_counter = permission_count.clone();

        tokio::time::timeout(TEST_TIMEOUT, async move {
            Client
                .v1()
                .on_receive_notification(
                    async move |_notification: v1::SessionNotification, _cx| Ok(()),
                    agent_client_protocol::on_receive_notification!(),
                )
                .on_receive_request(
                    async move |_request: v1::RequestPermissionRequest, responder, _cx| {
                        permission_counter.fetch_add(1, Ordering::SeqCst);
                        responder.respond(v1::RequestPermissionResponse::new(
                            v1::RequestPermissionOutcome::Cancelled,
                        ))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .connect_with(transport, |cx: ConnectionTo<Agent>| async move {
                    cx.send_request(v1::InitializeRequest::new(ProtocolVersion::V1))
                        .block_task()
                        .await?;
                    let session = cx
                        .send_request(v1::NewSessionRequest::new(cwd))
                        .block_task()
                        .await?;
                    let resp = cx
                        .send_request(v1::PromptRequest::new(
                            session.session_id,
                            vec![v1::ContentBlock::Text(v1::TextContent::new(
                                "Write policy_mode.txt",
                            ))],
                        ))
                        .block_task()
                        .await?;
                    assert_eq!(resp.stop_reason, v1::StopReason::EndTurn);
                    Ok(())
                })
                .await
                .unwrap();
        })
        .await
        .unwrap();

        assert_eq!(
            permission_count.load(Ordering::SeqCst),
            0,
            "mode {mode:?} must not trigger session/request_permission"
        );
        assert_eq!(target_file.is_file(), expect_file);
        server_task.abort();
    }
}

/// Provider whose first turn emits one chunk and then blocks so the test can
/// deterministically exercise `session/cancel`, and whose second turn completes
/// immediately to prove the session recovers cleanly after cancellation.
struct SlowCancellableMockProvider {
    turns: AtomicUsize,
}

#[async_trait]
impl ModelProvider for SlowCancellableMockProvider {
    async fn generate_with_deltas(
        &self,
        prompt: &str,
        _attachments: &[spec_ai_core::agent::ImageAttachment],
        config: &GenerationConfig,
        deltas: tokio::sync::mpsc::Sender<String>,
    ) -> anyhow::Result<ModelResponse> {
        use futures::StreamExt as _;
        let mut stream = self.stream(prompt, config).await?;
        let mut content = String::new();
        while let Some(item) = stream.next().await {
            if let ModelStreamItem::Content(chunk) = item? {
                content.push_str(&chunk);
                let _ = deltas.send(chunk).await;
            }
        }
        Ok(ModelResponse {
            content,
            model: "slow-mock".to_string(),
            usage: None,
            finish_reason: Some("stop".to_string()),
            tool_calls: None,
            reasoning: None,
        })
    }

    async fn generate(
        &self,
        _prompt: &str,
        _config: &GenerationConfig,
    ) -> anyhow::Result<ModelResponse> {
        Ok(ModelResponse {
            content: "Recovered after cancel".to_string(),
            model: "slow-mock".to_string(),
            usage: None,
            finish_reason: Some("stop".to_string()),
            tool_calls: None,
            reasoning: None,
        })
    }

    async fn stream(
        &self,
        _prompt: &str,
        _config: &GenerationConfig,
    ) -> anyhow::Result<Pin<Box<dyn Stream<Item = anyhow::Result<ModelStreamItem>> + Send>>> {
        let turn = self.turns.fetch_add(1, Ordering::SeqCst);
        let stream = stream! {
            if turn == 0 {
                yield Ok(ModelStreamItem::Content("partial-chunk ".to_string()));
                tokio::time::sleep(Duration::from_secs(60)).await;
                yield Ok(ModelStreamItem::Content("never-reached".to_string()));
            } else {
                yield Ok(ModelStreamItem::Content("Recovered ".to_string()));
                yield Ok(ModelStreamItem::Content("cleanly".to_string()));
                yield Ok(ModelStreamItem::FinishReason("stop".to_string()));
            }
        };
        Ok(Box::pin(stream))
    }

    fn metadata(&self) -> ProviderMetadata {
        ProviderMetadata {
            name: "SlowCancellableMockProvider".to_string(),
            supported_models: vec!["slow-mock".to_string()],
            supports_streaming: true,
        }
    }

    fn kind(&self) -> ProviderKind {
        ProviderKind::Mock
    }
}

#[tokio::test]
async fn session_cancel_interrupts_inflight_turn_and_allows_subsequent_turns() {
    let storage_dir = TempDir::new().unwrap();
    let project_dir = TempDir::new().unwrap();
    std::fs::create_dir_all(project_dir.path().join(".git")).unwrap();
    let cwd = project_dir.path().canonicalize().unwrap();

    let options = AcpServerOptions {
        config: test_app_config(storage_dir.path()),
        provider_override: Some(Arc::new(SlowCancellableMockProvider {
            turns: AtomicUsize::new(0),
        })),
        ..Default::default()
    };

    let (transport, server_task) = spawn_duplex_server(options);
    let first_chunk_seen = Arc::new(Notify::new());
    let first_chunk_signal = first_chunk_seen.clone();
    let chunks = Arc::new(Mutex::new(Vec::new()));
    let chunks_sink = chunks.clone();

    tokio::time::timeout(TEST_TIMEOUT, async move {
        Client
            .v1()
            .on_receive_notification(
                async move |notification: v1::SessionNotification, _cx| {
                    if let v1::SessionUpdate::AgentMessageChunk(chunk) = notification.update
                        && let v1::ContentBlock::Text(t) = chunk.content
                    {
                        chunks_sink.lock().unwrap().push(t.text);
                        first_chunk_signal.notify_waiters();
                    }
                    Ok(())
                },
                agent_client_protocol::on_receive_notification!(),
            )
            .connect_with(transport, |cx: ConnectionTo<Agent>| async move {
                cx.send_request(v1::InitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                let session = cx
                    .send_request(v1::NewSessionRequest::new(cwd))
                    .block_task()
                    .await?;

                let first_notified = first_chunk_seen.notified();
                let sent_prompt = cx.send_request(v1::PromptRequest::new(
                    session.session_id.clone(),
                    vec![v1::ContentBlock::Text(v1::TextContent::new(
                        "Start a long streaming response",
                    ))],
                ));

                // Wait until the first streaming chunk arrives, then send `session/cancel`.
                first_notified.await;
                cx.send_notification(v1::CancelNotification::new(session.session_id.clone()))?;

                let cancelled_resp = sent_prompt.block_task().await?;
                assert_eq!(cancelled_resp.stop_reason, v1::StopReason::Cancelled);

                let captured_first_turn = chunks.lock().unwrap().clone();
                assert_eq!(captured_first_turn, vec!["partial-chunk ".to_string()]);

                // Subsequent turn on the same session succeeds cleanly.
                chunks.lock().unwrap().clear();
                let followup_resp = cx
                    .send_request(v1::PromptRequest::new(
                        session.session_id,
                        vec![v1::ContentBlock::Text(v1::TextContent::new(
                            "Are you still responsive?",
                        ))],
                    ))
                    .block_task()
                    .await?;
                assert_eq!(followup_resp.stop_reason, v1::StopReason::EndTurn);
                assert_eq!(chunks.lock().unwrap().concat(), "Recovered cleanly");
                Ok(())
            })
            .await
            .unwrap();
    })
    .await
    .expect("session/cancel test timed out");

    server_task.abort();
}

#[tokio::test]
async fn rejects_relative_cwd_with_invalid_params() {
    let storage_dir = TempDir::new().unwrap();
    let options = AcpServerOptions {
        config: test_app_config(storage_dir.path()),
        provider_override: Some(Arc::new(MockProvider::default())),
        ..Default::default()
    };

    let (transport, server_task) = spawn_duplex_server(options);
    tokio::time::timeout(TEST_TIMEOUT, async move {
        Client
            .v1()
            .connect_with(transport, |cx: ConnectionTo<Agent>| async move {
                cx.send_request(v1::InitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                let err = cx
                    .send_request(v1::NewSessionRequest::new("relative/path"))
                    .block_task()
                    .await
                    .expect_err("relative cwd must be rejected");
                assert_eq!(err.code, ErrorCode::INVALID_PARAMS);
                Ok(())
            })
            .await
            .unwrap();
    })
    .await
    .unwrap();

    server_task.abort();
}

/// Tool-calling provider that calls `echo` once per prompt turn.
struct PerTurnEchoProvider;

#[async_trait]
impl ModelProvider for PerTurnEchoProvider {
    async fn generate(
        &self,
        prompt: &str,
        _config: &GenerationConfig,
    ) -> anyhow::Result<ModelResponse> {
        // Count user messages vs echo results in the prompt to decide whether this turn already ran echo.
        let last_segment = prompt.rsplit("User:").next().unwrap_or(prompt);
        let already_ran = last_segment.contains("TOOL_RESULT from echo:")
            || last_segment.contains("Tool 'echo' was denied");

        if !already_ran {
            Ok(ModelResponse {
                content: String::new(),
                model: "echo-mock".to_string(),
                usage: None,
                finish_reason: Some("tool_calls".to_string()),
                tool_calls: Some(vec![CoreToolCall {
                    id: "echo-call".to_string(),
                    function_name: "echo".to_string(),
                    arguments: json!({ "message": "ping" }),
                }]),
                reasoning: None,
            })
        } else {
            Ok(ModelResponse {
                content: "Echo complete.".to_string(),
                model: "echo-mock".to_string(),
                usage: None,
                finish_reason: Some("stop".to_string()),
                tool_calls: None,
                reasoning: None,
            })
        }
    }

    async fn stream(
        &self,
        _prompt: &str,
        _config: &GenerationConfig,
    ) -> anyhow::Result<Pin<Box<dyn Stream<Item = anyhow::Result<ModelStreamItem>> + Send>>> {
        anyhow::bail!("tool-capable mock uses generate")
    }

    fn metadata(&self) -> ProviderMetadata {
        ProviderMetadata {
            name: "PerTurnEchoProvider".to_string(),
            supported_models: vec!["echo-mock".to_string()],
            supports_streaming: false,
        }
    }

    fn kind(&self) -> ProviderKind {
        ProviderKind::Mock
    }
}

#[tokio::test]
async fn allow_always_remembers_tool_decision_and_cancel_interrupts_pending_permission() {
    let storage_dir = TempDir::new().unwrap();
    let project_dir = TempDir::new().unwrap();
    std::fs::create_dir_all(project_dir.path().join(".git")).unwrap();
    let cwd = project_dir.path().canonicalize().unwrap();

    let options = AcpServerOptions {
        config: test_app_config(storage_dir.path()),
        approval_override: Some(ApprovalMode::Ask),
        provider_override: Some(Arc::new(PerTurnEchoProvider)),
        ..Default::default()
    };

    let (transport, server_task) = spawn_duplex_server(options);
    let perm_calls = Arc::new(AtomicUsize::new(0));
    let perm_calls_handler = perm_calls.clone();
    let completed_tools = Arc::new(AtomicUsize::new(0));
    let completed_tools_sink = completed_tools.clone();
    let hold_permission = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let hold_permission_handler = hold_permission.clone();
    let permission_arrived = Arc::new(Notify::new());
    let permission_arrived_handler = permission_arrived.clone();

    tokio::time::timeout(TEST_TIMEOUT, async move {
        Client
            .v1()
            .on_receive_notification(
                async move |notification: v1::SessionNotification, _cx| {
                    if let v1::SessionUpdate::ToolCallUpdate(upd) = notification.update
                        && upd.fields.status == Some(v1::ToolCallStatus::Completed)
                    {
                        completed_tools_sink.fetch_add(1, Ordering::SeqCst);
                    }
                    Ok(())
                },
                agent_client_protocol::on_receive_notification!(),
            )
            .on_receive_request(
                async move |request: v1::RequestPermissionRequest, responder, cx| {
                    perm_calls_handler.fetch_add(1, Ordering::SeqCst);
                    if hold_permission_handler.load(Ordering::SeqCst) {
                        permission_arrived_handler.notify_waiters();
                        return spawn_cancelled_permission_response(responder, &cx);
                    }
                    respond_with_permission_kind(
                        &request,
                        responder,
                        v1::PermissionOptionKind::AllowAlways,
                    )
                },
                agent_client_protocol::on_receive_request!(),
            )
            .connect_with(transport, |cx: ConnectionTo<Agent>| async move {
                cx.send_request(v1::InitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                let session1 = cx
                    .send_request(v1::NewSessionRequest::new(cwd.clone()))
                    .block_task()
                    .await?;

                // Turn 1 triggers RequestPermissionRequest and selects AllowAlways.
                let r1 = cx
                    .send_request(v1::PromptRequest::new(
                        session1.session_id.clone(),
                        vec![v1::ContentBlock::Text(v1::TextContent::new("Run echo 1"))],
                    ))
                    .block_task()
                    .await?;
                assert_eq!(r1.stop_reason, v1::StopReason::EndTurn);
                assert_eq!(perm_calls.load(Ordering::SeqCst), 1);
                assert_eq!(completed_tools.load(Ordering::SeqCst), 1);

                // Turn 2 in the same session reuses AllowAlways without prompting again
                // and must still execute `echo` to `ToolCallStatus::Completed`.
                let r2 = cx
                    .send_request(v1::PromptRequest::new(
                        session1.session_id,
                        vec![v1::ContentBlock::Text(v1::TextContent::new("Run echo 2"))],
                    ))
                    .block_task()
                    .await?;
                assert_eq!(r2.stop_reason, v1::StopReason::EndTurn);
                assert_eq!(perm_calls.load(Ordering::SeqCst), 1);
                assert_eq!(completed_tools.load(Ordering::SeqCst), 2);

                // A fresh session does not inherit session1's remembered permission;
                // cancelling while the permission modal is open returns StopReason::Cancelled.
                hold_permission.store(true, Ordering::SeqCst);
                let session2 = cx
                    .send_request(v1::NewSessionRequest::new(cwd))
                    .block_task()
                    .await?;
                let arrived = permission_arrived.notified();
                let pending_prompt = cx.send_request(v1::PromptRequest::new(
                    session2.session_id.clone(),
                    vec![v1::ContentBlock::Text(v1::TextContent::new(
                        "Run echo then cancel",
                    ))],
                ));
                arrived.await;
                cx.send_notification(v1::CancelNotification::new(session2.session_id))?;
                let cancelled = pending_prompt.block_task().await?;
                assert_eq!(cancelled.stop_reason, v1::StopReason::Cancelled);
                Ok(())
            })
            .await
            .unwrap();
    })
    .await
    .expect("allow_always and cancel-during-permission test timed out");

    server_task.abort();
}

/// Provider that advertises image support and echoes how many image bytes it received.
struct VisionEchoProvider;

#[async_trait]
impl ModelProvider for VisionEchoProvider {
    fn supports_images(&self) -> bool {
        true
    }

    async fn generate(
        &self,
        prompt: &str,
        config: &GenerationConfig,
    ) -> anyhow::Result<ModelResponse> {
        self.generate_with_attachments(prompt, &[], config).await
    }

    async fn generate_with_attachments(
        &self,
        _prompt: &str,
        attachments: &[spec_ai_core::agent::ImageAttachment],
        _config: &GenerationConfig,
    ) -> anyhow::Result<ModelResponse> {
        let total_bytes: usize = attachments.iter().map(|a| a.data.len()).sum();
        Ok(ModelResponse {
            content: format!("vision_images={} bytes={total_bytes}", attachments.len()),
            model: "vision-mock".to_string(),
            usage: None,
            finish_reason: Some("stop".to_string()),
            tool_calls: None,
            reasoning: None,
        })
    }

    async fn stream(
        &self,
        _prompt: &str,
        _config: &GenerationConfig,
    ) -> anyhow::Result<Pin<Box<dyn Stream<Item = anyhow::Result<ModelStreamItem>> + Send>>> {
        anyhow::bail!("vision mock uses generate")
    }

    fn metadata(&self) -> ProviderMetadata {
        ProviderMetadata {
            name: "VisionEchoProvider".to_string(),
            supported_models: vec!["vision-mock".to_string()],
            supports_streaming: false,
        }
    }

    fn kind(&self) -> ProviderKind {
        ProviderKind::Mock
    }
}

/// Provider that always invokes `file_read` on a relative `"notes.txt"` path on the first step
/// of each turn and returns the read contents as the assistant reply.
fn collect_session_text_and_tool_ids(
    notifications: &[v1::SessionNotification],
    sid: &v1::SessionId,
) -> (String, Vec<String>) {
    let mut text = String::new();
    let mut ids = Vec::new();
    for n in notifications.iter().filter(|n| &n.session_id == sid) {
        if let v1::SessionUpdate::AgentMessageChunk(c) = &n.update
            && let v1::ContentBlock::Text(t) = &c.content
        {
            text.push_str(&t.text);
        } else if let v1::SessionUpdate::ToolCall(tc) = &n.update {
            ids.push(tc.tool_call_id.0.to_string());
        }
    }
    (text, ids)
}

struct RelativeFileReadProvider;

#[async_trait]
impl ModelProvider for RelativeFileReadProvider {
    async fn generate(
        &self,
        prompt: &str,
        _config: &GenerationConfig,
    ) -> anyhow::Result<ModelResponse> {
        let marker = "TOOL_RESULT from file_read:";
        let last_segment = prompt.rsplit("User:").next().unwrap_or(prompt);
        if let Some(idx) = last_segment.find(marker) {
            let after = &last_segment[idx + marker.len()..];
            return Ok(ModelResponse {
                content: format!("Read content: {after}"),
                model: "read-mock".to_string(),
                usage: None,
                finish_reason: Some("stop".to_string()),
                tool_calls: None,
                reasoning: None,
            });
        }
        Ok(ModelResponse {
            content: String::new(),
            model: "read-mock".to_string(),
            usage: None,
            finish_reason: Some("tool_calls".to_string()),
            tool_calls: Some(vec![CoreToolCall {
                id: "read-rel".to_string(),
                function_name: "file_read".to_string(),
                arguments: json!({ "path": "notes.txt" }),
            }]),
            reasoning: None,
        })
    }

    async fn stream(
        &self,
        _prompt: &str,
        _config: &GenerationConfig,
    ) -> anyhow::Result<Pin<Box<dyn Stream<Item = anyhow::Result<ModelStreamItem>> + Send>>> {
        anyhow::bail!("read mock uses generate")
    }

    fn metadata(&self) -> ProviderMetadata {
        ProviderMetadata {
            name: "RelativeFileReadProvider".to_string(),
            supported_models: vec!["read-mock".to_string()],
            supports_streaming: false,
        }
    }

    fn kind(&self) -> ProviderKind {
        ProviderKind::Mock
    }
}

#[tokio::test]
async fn close_releases_project_lock_and_failed_new_session_rolls_back() {
    let storage_dir = TempDir::new().unwrap();
    let project_dir = TempDir::new().unwrap();
    std::fs::create_dir_all(project_dir.path().join(".git")).unwrap();
    let cwd = project_dir.path().canonicalize().unwrap();
    let app_cfg = test_app_config(storage_dir.path());
    let layout =
        spec_ai_config::persistence::storage::StorageLayout::from_config(&app_cfg.database)
            .unwrap();

    // 1. A failed `session/new` (non-existent agent_name) must neither leak a phantom session
    //    into `session/list` nor retain `owner.lock`.
    let bad_options = AcpServerOptions {
        config: app_cfg.clone(),
        agent_name: Some("nonexistent_profile".to_string()),
        provider_override: Some(Arc::new(MockProvider::default())),
        ..Default::default()
    };
    let (bad_transport, bad_task) = spawn_duplex_server(bad_options);
    let cwd_bad = cwd.clone();
    tokio::time::timeout(TEST_TIMEOUT, async move {
        Client
            .v1()
            .connect_with(bad_transport, |cx: ConnectionTo<Agent>| async move {
                // Negotiate with future protocol version 2 -> server must respond V1.
                let v2: ProtocolVersion = serde_json::from_value(json!(2)).unwrap();
                let init = cx
                    .send_request(v1::InitializeRequest::new(v2))
                    .block_task()
                    .await?;
                assert_eq!(init.protocol_version, ProtocolVersion::V1);

                assert!(
                    cx.send_request(v1::NewSessionRequest::new(cwd_bad.clone()))
                        .block_task()
                        .await
                        .is_err()
                );
                let listed = cx
                    .send_request(v1::ListSessionsRequest::new().cwd(cwd_bad))
                    .block_task()
                    .await?;
                assert!(
                    listed.sessions.is_empty(),
                    "failed session/new must not publish phantom session: {:?}",
                    listed.sessions
                );
                Ok(())
            })
            .await
            .unwrap();
    })
    .await
    .unwrap();

    // While `bad_task` is still alive, external `open_project` must succeed because failed setup released the lock.
    {
        let (_store, _persistence) =
            spec_ai_config::persistence::storage::open_project(&layout, &cwd)
                .expect("failed session/new must release project lock");
    }
    bad_task.abort();

    // 2. Post-insert setup failure (`builder.build()` rejects an unsupported model provider AFTER
    //    `ensure_session` inserted the provisional row) must delete the provisional row and release `owner.lock`.
    let mut bad_provider_cfg = app_cfg.clone();
    bad_provider_cfg.model.provider = "unsupported_provider_xyz".to_string();
    let post_insert_fail_opts = AcpServerOptions {
        config: bad_provider_cfg,
        provider_override: None,
        ..Default::default()
    };
    let (post_transport, post_task) = spawn_duplex_server(post_insert_fail_opts);
    let cwd_post = cwd.clone();
    tokio::time::timeout(TEST_TIMEOUT, async move {
        Client
            .v1()
            .connect_with(post_transport, |cx: ConnectionTo<Agent>| async move {
                cx.send_request(v1::InitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                assert!(
                    cx.send_request(v1::NewSessionRequest::new(cwd_post.clone()))
                        .block_task()
                        .await
                        .is_err()
                );
                let after_build_fail = cx
                    .send_request(v1::ListSessionsRequest::new().cwd(cwd_post))
                    .block_task()
                    .await?;
                assert!(
                    after_build_fail.sessions.is_empty(),
                    "post-insert builder failure must delete provisional session row: {:?}",
                    after_build_fail.sessions
                );
                Ok(())
            })
            .await
            .unwrap();
    })
    .await
    .unwrap();
    {
        let (_store, _persistence) =
            spec_ai_config::persistence::storage::open_project(&layout, &cwd)
                .expect("failed post-insert session/new must release project lock");
    }
    post_task.abort();

    // 3. Normal `session/new` followed by `session/close` releases `owner.lock` while connection stays open.
    let ok_options = AcpServerOptions {
        config: app_cfg,
        provider_override: Some(Arc::new(MockProvider::default())),
        ..Default::default()
    };
    let (ok_transport, ok_task) = spawn_duplex_server(ok_options);
    let layout_check = layout.clone();
    tokio::time::timeout(TEST_TIMEOUT, async move {
        Client
            .v1()
            .connect_with(ok_transport, |cx: ConnectionTo<Agent>| async move {
                cx.send_request(v1::InitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                let s = cx
                    .send_request(v1::NewSessionRequest::new(cwd.clone()))
                    .block_task()
                    .await?;
                // While open, external `open_project` must see ProjectInUse.
                assert!(
                    spec_ai_config::persistence::storage::open_project(&layout_check, &cwd)
                        .is_err()
                );
                cx.send_request(v1::CloseSessionRequest::new(s.session_id))
                    .block_task()
                    .await?;
                // After closing the last session, external `open_project` must succeed even while ACP stays connected.
                let (_store, _persistence) =
                    spec_ai_config::persistence::storage::open_project(&layout_check, &cwd)
                        .expect("session/close must release project owner.lock");
                Ok(())
            })
            .await
            .unwrap();
    })
    .await
    .unwrap();
    ok_task.abort();
}

#[tokio::test]
async fn subdirectory_sessions_preserve_distinct_cwds_for_tools_and_listing_and_unique_tool_ids_on_resume()
 {
    let storage_dir = TempDir::new().unwrap();
    let repo_dir = TempDir::new().unwrap();
    std::fs::create_dir_all(repo_dir.path().join(".git")).unwrap();
    let api_dir = repo_dir.path().join("api");
    let ui_dir = repo_dir.path().join("ui");
    std::fs::create_dir_all(&api_dir).unwrap();
    std::fs::create_dir_all(&ui_dir).unwrap();
    std::fs::write(api_dir.join("notes.txt"), "API_SECRET_MARKER").unwrap();
    std::fs::write(ui_dir.join("notes.txt"), "UI_SECRET_MARKER").unwrap();
    let api_cwd = api_dir.canonicalize().unwrap();
    let ui_cwd = ui_dir.canonicalize().unwrap();

    let options = AcpServerOptions {
        config: test_app_config(storage_dir.path()),
        approval_override: Some(ApprovalMode::AllowAll),
        provider_override: Some(Arc::new(RelativeFileReadProvider)),
        ..Default::default()
    };

    let (transport, server_task) = spawn_duplex_server(options);
    let updates = Arc::new(Mutex::new(Vec::new()));
    let updates_sink = updates.clone();

    tokio::time::timeout(TEST_TIMEOUT, async move {
        Client
            .v1()
            .on_receive_notification(
                async move |n: v1::SessionNotification, _cx| {
                    updates_sink.lock().unwrap().push(n);
                    Ok(())
                },
                agent_client_protocol::on_receive_notification!(),
            )
            .connect_with(transport, |cx: ConnectionTo<Agent>| async move {
                cx.send_request(v1::InitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                let api_session = cx
                    .send_request(v1::NewSessionRequest::new(api_cwd.clone()))
                    .block_task()
                    .await?;
                let ui_session = cx
                    .send_request(v1::NewSessionRequest::new(ui_cwd.clone()))
                    .block_task()
                    .await?;

                // Relative `file_read("notes.txt")` in each session reads its own subdirectory file
                // even though process current_dir is completely different!
                cx.send_request(v1::PromptRequest::new(
                    api_session.session_id.clone(),
                    vec![v1::ContentBlock::Text(v1::TextContent::new("read notes"))],
                ))
                .block_task()
                .await?;
                cx.send_request(v1::PromptRequest::new(
                    ui_session.session_id.clone(),
                    vec![v1::ContentBlock::Text(v1::TextContent::new("read notes"))],
                ))
                .block_task()
                .await?;

                let snapshot_before = updates.lock().unwrap().clone();
                let (api_text, api_tool_ids_before) =
                    collect_session_text_and_tool_ids(&snapshot_before, &api_session.session_id);
                let (ui_text, _) =
                    collect_session_text_and_tool_ids(&snapshot_before, &ui_session.session_id);
                assert!(api_text.contains("API_SECRET_MARKER"), "got {api_text}");
                assert!(ui_text.contains("UI_SECRET_MARKER"), "got {ui_text}");
                assert_eq!(api_tool_ids_before.len(), 1);

                // Listing filtered to `api_cwd` returns ONLY `api_session` with `cwd == api_cwd`.
                let api_listed = cx
                    .send_request(v1::ListSessionsRequest::new().cwd(api_cwd.clone()))
                    .block_task()
                    .await?;
                assert_eq!(api_listed.sessions.len(), 1);
                assert_eq!(api_listed.sessions[0].session_id, api_session.session_id);
                assert_eq!(api_listed.sessions[0].cwd, api_cwd);

                // Close and resume `api_session`, run another tool turn, and verify ToolCallId is distinct!
                cx.send_request(v1::CloseSessionRequest::new(api_session.session_id.clone()))
                    .block_task()
                    .await?;
                cx.send_request(v1::ResumeSessionRequest::new(
                    api_session.session_id.clone(),
                    api_cwd.clone(),
                ))
                .block_task()
                .await?;
                cx.send_request(v1::PromptRequest::new(
                    api_session.session_id.clone(),
                    vec![v1::ContentBlock::Text(v1::TextContent::new(
                        "read notes again",
                    ))],
                ))
                .block_task()
                .await?;

                let snapshot_after = updates.lock().unwrap().clone();
                let (_, api_tool_ids_after) =
                    collect_session_text_and_tool_ids(&snapshot_after, &api_session.session_id);
                assert_eq!(api_tool_ids_after.len(), 2);
                assert_ne!(
                    api_tool_ids_after[0], api_tool_ids_after[1],
                    "tool call IDs must remain unique after close + resume"
                );
                Ok(())
            })
            .await
            .unwrap();
    })
    .await
    .unwrap();

    server_task.abort();
}

#[tokio::test]
async fn rejects_images_for_non_vision_provider_and_forwards_bytes_for_vision_provider() {
    use base64::Engine as _;
    let png_b64 = base64::engine::general_purpose::STANDARD.encode(b"\x89PNG\r\n\x1a\n");

    let storage_dir = TempDir::new().unwrap();
    let project_dir = TempDir::new().unwrap();
    std::fs::create_dir_all(project_dir.path().join(".git")).unwrap();
    let cwd = project_dir.path().canonicalize().unwrap();

    // 1. Non-vision provider (MockProvider::supports_images() == false) rejects image prompt.
    let non_vision_opts = AcpServerOptions {
        config: test_app_config(storage_dir.path()),
        provider_override: Some(Arc::new(MockProvider::default())),
        ..Default::default()
    };
    let (t1, task1) = spawn_duplex_server(non_vision_opts);
    let cwd1 = cwd.clone();
    let png1 = png_b64.clone();
    tokio::time::timeout(TEST_TIMEOUT, async move {
        Client
            .v1()
            .on_receive_notification(
                async move |_n: v1::SessionNotification, _cx| Ok(()),
                agent_client_protocol::on_receive_notification!(),
            )
            .connect_with(t1, |cx: ConnectionTo<Agent>| async move {
                cx.send_request(v1::InitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                let s = cx
                    .send_request(v1::NewSessionRequest::new(cwd1))
                    .block_task()
                    .await?;
                let err = cx
                    .send_request(v1::PromptRequest::new(
                        s.session_id,
                        vec![v1::ContentBlock::Image(v1::ImageContent::new(
                            png1,
                            "image/png",
                        ))],
                    ))
                    .block_task()
                    .await
                    .expect_err("non-vision provider must reject image content blocks");
                assert_eq!(err.code, ErrorCode::INVALID_PARAMS);
                Ok(())
            })
            .await
            .unwrap();
    })
    .await
    .unwrap();
    task1.abort();

    // 2. Vision provider (`supports_images() == true`) receives the decoded image bytes.
    let storage_dir2 = TempDir::new().unwrap();
    let vision_opts = AcpServerOptions {
        config: test_app_config(storage_dir2.path()),
        provider_override: Some(Arc::new(VisionEchoProvider)),
        ..Default::default()
    };
    let (t2, task2) = spawn_duplex_server(vision_opts);
    let chunks = Arc::new(Mutex::new(String::new()));
    let chunks_sink = chunks.clone();
    tokio::time::timeout(TEST_TIMEOUT, async move {
        Client
            .v1()
            .on_receive_notification(
                async move |n: v1::SessionNotification, _cx| {
                    if let v1::SessionUpdate::AgentMessageChunk(c) = n.update
                        && let v1::ContentBlock::Text(t) = c.content
                    {
                        chunks_sink.lock().unwrap().push_str(&t.text);
                    }
                    Ok(())
                },
                agent_client_protocol::on_receive_notification!(),
            )
            .connect_with(t2, |cx: ConnectionTo<Agent>| async move {
                cx.send_request(v1::InitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                let s = cx
                    .send_request(v1::NewSessionRequest::new(cwd))
                    .block_task()
                    .await?;
                let resp = cx
                    .send_request(v1::PromptRequest::new(
                        s.session_id,
                        vec![v1::ContentBlock::Image(v1::ImageContent::new(
                            png_b64,
                            "image/png",
                        ))],
                    ))
                    .block_task()
                    .await?;
                assert_eq!(resp.stop_reason, v1::StopReason::EndTurn);
                assert_eq!(*chunks.lock().unwrap(), "vision_images=1 bytes=8");
                Ok(())
            })
            .await
            .unwrap();
    })
    .await
    .unwrap();
    task2.abort();
}

struct RecordingResumedProvider {
    captured_prompts: Arc<Mutex<Vec<String>>>,
    reply: String,
}

#[async_trait]
impl ModelProvider for RecordingResumedProvider {
    async fn generate(
        &self,
        prompt: &str,
        _config: &GenerationConfig,
    ) -> anyhow::Result<ModelResponse> {
        self.captured_prompts
            .lock()
            .unwrap()
            .push(prompt.to_string());
        Ok(ModelResponse {
            content: self.reply.clone(),
            model: "recording-resumed-mock".into(),
            usage: None,
            reasoning: None,
            finish_reason: Some("stop".into()),
            tool_calls: None,
        })
    }

    async fn stream(
        &self,
        _prompt: &str,
        _config: &GenerationConfig,
    ) -> anyhow::Result<Pin<Box<dyn Stream<Item = anyhow::Result<ModelStreamItem>> + Send>>> {
        anyhow::bail!("streaming disabled for RecordingResumedProvider")
    }

    fn metadata(&self) -> ProviderMetadata {
        ProviderMetadata {
            name: "recording-resumed-mock".into(),
            supports_streaming: false,
            supported_models: vec!["recording-resumed-mock".into()],
        }
    }

    fn kind(&self) -> ProviderKind {
        ProviderKind::Mock
    }
}

#[tokio::test]
async fn acp_resume_session_compacts_large_persisted_history() {
    let workspace = TempDir::new().unwrap();
    let storage_dir = TempDir::new().unwrap();
    let cwd = workspace.path().canonicalize().unwrap();

    // Server 1: accumulate a long persisted history (> 20k chars).
    let mut server1_config = test_app_config(storage_dir.path());
    server1_config.safety.max_context_chars_on_resume = 100_000;
    let server1_opts = AcpServerOptions {
        config: server1_config,
        provider_override: Some(Arc::new(RecordingResumedProvider {
            captured_prompts: Arc::new(Mutex::new(Vec::new())),
            reply: format!("VERBOSE_ASSISTANT_REPLY {}", "payload_block ".repeat(150)),
        })),
        ..Default::default()
    };
    let (transport1, server_task1) = spawn_duplex_server(server1_opts);
    let cwd_for_client = cwd.clone();
    let saved_session_id = tokio::time::timeout(TEST_TIMEOUT, async move {
        Client
            .v1()
            .on_receive_notification(
                async move |_n: v1::SessionNotification, _cx| Ok(()),
                agent_client_protocol::on_receive_notification!(),
            )
            .connect_with(transport1, |cx: ConnectionTo<Agent>| async move {
                cx.send_request(v1::InitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                let session = cx
                    .send_request(v1::NewSessionRequest::new(cwd_for_client))
                    .block_task()
                    .await?;
                for turn in 1..=10 {
                    let resp = cx
                        .send_request(v1::PromptRequest::new(
                            session.session_id.clone(),
                            vec![v1::ContentBlock::Text(v1::TextContent::new(format!(
                                "Turn {turn} request: {}",
                                "context_detail ".repeat(40)
                            )))],
                        ))
                        .block_task()
                        .await?;
                    assert_eq!(resp.stop_reason, v1::StopReason::EndTurn);
                }
                Ok(session.session_id)
            })
            .await
            .unwrap()
    })
    .await
    .expect("server 1 timed out");
    server_task1.abort();
    let _ = server_task1.await;

    // Server 2: resume with a tight resume context budget and verify compaction.
    let captured_prompts = Arc::new(Mutex::new(Vec::new()));
    let mut config = test_app_config(storage_dir.path());
    config.safety.max_context_chars_on_resume = 4_000;
    config.safety.resume_recent_messages_to_keep = 4;
    let opts = AcpServerOptions {
        config,
        provider_override: Some(Arc::new(RecordingResumedProvider {
            captured_prompts: captured_prompts.clone(),
            reply: "Resumed concisely.".into(),
        })),
        ..Default::default()
    };
    let (transport, server_task) = spawn_duplex_server(opts);
    tokio::time::timeout(TEST_TIMEOUT, async move {
        Client
            .v1()
            .on_receive_notification(
                async move |_n: v1::SessionNotification, _cx| Ok(()),
                agent_client_protocol::on_receive_notification!(),
            )
            .connect_with(transport, |cx: ConnectionTo<Agent>| async move {
                cx.send_request(v1::InitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                cx.send_request(v1::ResumeSessionRequest::new(
                    saved_session_id.clone(),
                    cwd.clone(),
                ))
                .block_task()
                .await?;
                let resp = cx
                    .send_request(v1::PromptRequest::new(
                        saved_session_id.clone(),
                        vec![v1::ContentBlock::Text(v1::TextContent::new(
                            "Continue after resume",
                        ))],
                    ))
                    .block_task()
                    .await?;
                assert_eq!(resp.stop_reason, v1::StopReason::EndTurn);
                Ok(())
            })
            .await
            .unwrap();
    })
    .await
    .expect("server 2 timed out");
    server_task.abort();

    let prompts = captured_prompts.lock().unwrap();
    assert_eq!(prompts.len(), 1);
    let resumed_prompt = &prompts[0];
    let history_section = resumed_prompt
        .split("Previous conversation:\n")
        .nth(1)
        .expect("expected Previous conversation section in resumed prompt")
        .split("\nuser: Continue after resume")
        .next()
        .expect("expected current user turn after Previous conversation");
    assert!(
        history_section.contains("Context compaction summary:"),
        "expected compaction summary in resumed history"
    );
    assert!(
        history_section.contains("Turn 10 request:"),
        "expected most recent turn preserved in resumed history"
    );
    assert!(
        history_section.len() <= 5_000,
        "resumed history section should be bounded after auto-compaction, got {} bytes",
        history_section.len()
    );
}

#[tokio::test]
async fn acp_bash_nonzero_exit_completes_with_exit_code_while_tool_error_fails() {
    struct BashOutcomeProvider {
        calls: AtomicUsize,
    }

    #[async_trait]
    impl ModelProvider for BashOutcomeProvider {
        async fn generate(
            &self,
            _prompt: &str,
            _config: &GenerationConfig,
        ) -> anyhow::Result<ModelResponse> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                Ok(ModelResponse {
                    content: String::new(),
                    model: "mock-bash-outcome".into(),
                    usage: None,
                    finish_reason: Some("tool_calls".into()),
                    tool_calls: Some(vec![
                        spec_ai_core::agent::model::ToolCall {
                            id: "call_nonzero".into(),
                            function_name: "bash".into(),
                            arguments: serde_json::json!({
                                "command": "echo failing test >&2; exit 1"
                            }),
                        },
                        spec_ai_core::agent::model::ToolCall {
                            id: "call_denylisted".into(),
                            function_name: "bash".into(),
                            arguments: serde_json::json!({
                                "command": "sudo echo blocked"
                            }),
                        },
                    ]),
                    reasoning: None,
                })
            } else {
                Ok(ModelResponse {
                    content: "Observed both tool outcomes.".into(),
                    model: "mock-bash-outcome".into(),
                    usage: None,
                    finish_reason: Some("stop".into()),
                    tool_calls: None,
                    reasoning: None,
                })
            }
        }

        async fn stream(
            &self,
            _prompt: &str,
            _config: &GenerationConfig,
        ) -> anyhow::Result<Pin<Box<dyn Stream<Item = anyhow::Result<ModelStreamItem>> + Send>>>
        {
            anyhow::bail!("BashOutcomeProvider does not stream")
        }

        fn metadata(&self) -> ProviderMetadata {
            ProviderMetadata {
                name: "mock-bash-outcome".into(),
                supported_models: vec!["mock-bash-outcome".into()],
                supports_streaming: false,
            }
        }

        fn kind(&self) -> ProviderKind {
            ProviderKind::Mock
        }
    }

    let storage_dir = TempDir::new().unwrap();
    let project_dir = TempDir::new().unwrap();
    std::fs::create_dir_all(project_dir.path().join(".git")).unwrap();
    let cwd = project_dir.path().canonicalize().unwrap();

    let options = AcpServerOptions {
        config: test_app_config(storage_dir.path()),
        approval_override: Some(ApprovalMode::AllowAll),
        provider_override: Some(Arc::new(BashOutcomeProvider {
            calls: AtomicUsize::new(0),
        })),
        ..Default::default()
    };

    let (transport, server_task) = spawn_duplex_server(options);
    let notifications = Arc::new(Mutex::new(Vec::<v1::SessionUpdate>::new()));
    let notif_sink = notifications.clone();

    tokio::time::timeout(TEST_TIMEOUT, async move {
        Client
            .v1()
            .on_receive_notification(
                async move |n: v1::SessionNotification, _cx| {
                    notif_sink.lock().unwrap().push(n.update);
                    Ok(())
                },
                agent_client_protocol::on_receive_notification!(),
            )
            .connect_with(transport, |cx: ConnectionTo<Agent>| async move {
                cx.send_request(v1::InitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                let session = cx
                    .send_request(v1::NewSessionRequest::new(cwd))
                    .block_task()
                    .await?;
                let resp = cx
                    .send_request(v1::PromptRequest::new(
                        session.session_id,
                        vec![v1::ContentBlock::Text(v1::TextContent::new(
                            "Run bash commands",
                        ))],
                    ))
                    .block_task()
                    .await?;
                assert_eq!(resp.stop_reason, v1::StopReason::EndTurn);
                Ok(())
            })
            .await
            .unwrap();
    })
    .await
    .expect("ACP bash outcome test timed out");
    server_task.abort();

    let updates = notifications.lock().unwrap();
    let terminal_updates: Vec<_> = updates
        .iter()
        .filter_map(|u| match u {
            v1::SessionUpdate::ToolCallUpdate(tu)
                if matches!(
                    tu.fields.status,
                    Some(v1::ToolCallStatus::Completed | v1::ToolCallStatus::Failed)
                ) =>
            {
                Some(tu)
            },
            _ => None,
        })
        .collect();
    assert_eq!(
        terminal_updates.len(),
        2,
        "expected 2 terminal tool updates, got {terminal_updates:?}"
    );

    // 1. Non-zero exit code reports Completed with exit_code preserved in rawOutput.
    let nonzero_update = terminal_updates[0];
    assert_eq!(
        nonzero_update.fields.status,
        Some(v1::ToolCallStatus::Completed)
    );
    let nonzero_raw = nonzero_update
        .fields
        .raw_output
        .as_ref()
        .expect("raw_output on non-zero bash exit");
    assert_eq!(nonzero_raw["success"], true);
    assert_eq!(nonzero_raw["exit_code"], 1);
    assert!(nonzero_raw["error"].is_null());

    // 2. Denylisted command is a real tool error: Failed, no exit_code, error populated.
    let denied_update = terminal_updates[1];
    assert_eq!(
        denied_update.fields.status,
        Some(v1::ToolCallStatus::Failed)
    );
    let denied_raw = denied_update
        .fields
        .raw_output
        .as_ref()
        .expect("raw_output on denylisted bash command");
    assert_eq!(denied_raw["success"], false);
    assert!(denied_raw.get("exit_code").is_none());
    assert!(
        denied_raw["error"]
            .as_str()
            .unwrap_or_default()
            .contains("forbidden"),
        "expected denylist error message, got {denied_raw:?}"
    );
}

#[derive(Debug)]
struct MidFlightErrorMockProvider {
    calls: AtomicUsize,
    fail_immediately: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl ModelProvider for MidFlightErrorMockProvider {
    async fn generate(
        &self,
        _prompt: &str,
        _config: &GenerationConfig,
    ) -> anyhow::Result<ModelResponse> {
        if self.fail_immediately.load(Ordering::SeqCst) {
            anyhow::bail!("immediate upstream failure");
        }
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        if call == 0 {
            Ok(ModelResponse {
                content: String::new(),
                model: "mid-flight-error-mock".to_string(),
                usage: Some(TokenUsage {
                    prompt_tokens: 420,
                    completion_tokens: 85,
                    total_tokens: 505,
                    cached_tokens: 300,
                }),
                finish_reason: Some("tool_calls".to_string()),
                tool_calls: Some(vec![CoreToolCall {
                    id: "call-bash-1".to_string(),
                    function_name: "bash".to_string(),
                    arguments: json!({"command": "echo partial-usage"}),
                }]),
                reasoning: None,
            })
        } else {
            anyhow::bail!("simulated provider error after tool call")
        }
    }

    async fn stream(
        &self,
        _prompt: &str,
        _config: &GenerationConfig,
    ) -> anyhow::Result<Pin<Box<dyn Stream<Item = anyhow::Result<ModelStreamItem>> + Send>>> {
        anyhow::bail!("MidFlightErrorMockProvider uses generate")
    }

    fn metadata(&self) -> ProviderMetadata {
        ProviderMetadata {
            name: "MidFlightErrorMockProvider".to_string(),
            supported_models: vec!["mid-flight-error-mock".to_string()],
            supports_streaming: false,
        }
    }

    fn kind(&self) -> ProviderKind {
        ProviderKind::Mock
    }
}

#[tokio::test]
async fn prompt_error_after_tool_call_reports_partial_usage_in_error_data() {
    let storage_dir = TempDir::new().unwrap();
    let project_dir = TempDir::new().unwrap();

    let mut cfg = test_app_config(storage_dir.path());
    cfg.agents.insert(
        "default".to_string(),
        spec_ai_config::config::AgentProfile {
            enable_graph: false,
            ..Default::default()
        },
    );

    let provider = Arc::new(MidFlightErrorMockProvider {
        calls: AtomicUsize::new(0),
        fail_immediately: std::sync::atomic::AtomicBool::new(false),
    });

    let options = AcpServerOptions {
        config: cfg,
        agent_name: Some("default".to_string()),
        approval_override: Some(ApprovalMode::Allow),
        provider_override: Some(provider.clone()),
        ..Default::default()
    };

    let (client_transport, server_task) = spawn_duplex_server(options);
    let cwd = project_dir.path().to_path_buf();

    let (mid_flight_err, zero_usage_err) = tokio::time::timeout(TEST_TIMEOUT, async move {
        Client
            .v1()
            .name("test-client")
            .on_receive_notification(
                async move |_notif: v1::SessionNotification, _cx| Ok(()),
                agent_client_protocol::on_receive_notification!(),
            )
            .connect_with(client_transport, async move |cx| {
                cx.send_request(v1::InitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                let session = cx
                    .send_request(v1::NewSessionRequest::new(cwd))
                    .block_task()
                    .await?;

                // Turn 1: request 1 succeeds with a tool call + usage, request 2 fails.
                let err1 = cx
                    .send_request(v1::PromptRequest::new(
                        session.session_id.clone(),
                        vec![v1::ContentBlock::Text(v1::TextContent::new(
                            "Run a tool then fail mid-flight",
                        ))],
                    ))
                    .block_task()
                    .await
                    .expect_err("mid-flight provider error should return JSON-RPC error");

                // Turn 2: fails immediately on request 1 with zero accumulated usage.
                provider.fail_immediately.store(true, Ordering::SeqCst);
                let err2 = cx
                    .send_request(v1::PromptRequest::new(
                        session.session_id,
                        vec![v1::ContentBlock::Text(v1::TextContent::new(
                            "Fail immediately with zero usage",
                        ))],
                    ))
                    .block_task()
                    .await
                    .expect_err("immediate provider error should return JSON-RPC error");

                Ok((err1, err2))
            })
            .await
            .unwrap()
    })
    .await
    .expect("ACP partial-usage error test timed out");
    server_task.abort();

    // Verify Turn 1 carries partial usage in JSON-RPC error `data.usage` and preserves message.
    assert_eq!(mid_flight_err.code, ErrorCode::INTERNAL_ERROR);
    let data = mid_flight_err
        .data
        .expect("mid-flight error should include data object");
    assert!(
        data["message"]
            .as_str()
            .unwrap_or_default()
            .contains("simulated provider error after tool call"),
        "expected provider error message in data.message, got {data:?}"
    );
    assert_eq!(
        data["usage"],
        json!({
            "inputTokens": 420,
            "outputTokens": 85,
            "cachedTokens": 300,
            "totalTokens": 505,
        })
    );

    // Verify Turn 2 (zero usage) omits `usage` and preserves plain string error data.
    assert_eq!(zero_usage_err.code, ErrorCode::INTERNAL_ERROR);
    let zero_data = zero_usage_err
        .data
        .expect("immediate error should include error string data");
    assert!(
        zero_data
            .as_str()
            .unwrap_or_default()
            .contains("immediate upstream failure"),
        "expected plain string error data when no usage was accumulated, got {zero_data:?}"
    );
}
