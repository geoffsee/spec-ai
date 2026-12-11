//! Loopback fixtures shared by this crate's tests and by integrators' tests.
use crate::server::{Authenticate, ExecutionResult, Executor, Server};
use crate::types::*;
use anyhow::Result;
use spec_ai_config::config::a2a::A2aServerConfig;
use spec_ai_config::persistence::Persistence;
use std::{collections::HashMap, sync::Arc, time::Duration};

/// Deterministic executor: `slow` waits, `ask` requests input once, other
/// text is echoed as an artifact.
pub struct EchoExecutor;
#[async_trait::async_trait]
impl Executor for EchoExecutor {
    async fn execute(&self, _owner: &str, task: &Task) -> Result<ExecutionResult> {
        let history = task.history.clone().unwrap_or_default();
        let last = history
            .iter()
            .rev()
            .find(|m| m.role == "ROLE_USER")
            .map(Message::text)
            .unwrap_or_default();
        if last.contains("slow") {
            tokio::time::sleep(Duration::from_secs(30)).await;
        }
        if last.contains("ask") && history.iter().filter(|m| m.role == "ROLE_USER").count() == 1 {
            return Ok(ExecutionResult {
                state: TaskState::InputRequired,
                message: Some("Which one?".into()),
                artifacts: Vec::new(),
            });
        }
        Ok(ExecutionResult::completed(format!("echo: {last}")))
    }
}

/// A running loopback server with token principals `alice` and `bob`.
pub struct TestServer {
    pub base: String,
    pub server: Server,
    handle: tokio::task::JoinHandle<()>,
}
impl Drop for TestServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

pub const ALICE: &str = "alice-test-token";
pub const BOB: &str = "bob-test-token";

pub async fn spawn(persistence: Persistence, executor: Arc<dyn Executor>) -> Result<TestServer> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let config = A2aServerConfig {
        enabled: true,
        max_concurrent_tasks: 8,
        task_timeout_secs: 60,
        ..Default::default()
    };
    let tokens: HashMap<&str, &str> = [(ALICE, "alice"), (BOB, "bob")].into();
    let authenticate: Authenticate =
        Arc::new(move |token: &str| tokens.get(token).map(|s| s.to_string()));
    let server = Server::new(config, persistence, executor, authenticate, &base)?;
    let router = server.router();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    Ok(TestServer {
        base,
        server,
        handle,
    })
}
