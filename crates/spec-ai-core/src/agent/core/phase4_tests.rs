use super::*;
use crate::config::Effort;
use crate::persistence::usage::UsagePurpose;
use std::sync::Mutex;

struct Capture {
    configs: Mutex<Vec<GenerationConfig>>,
    prompts: Mutex<Vec<String>>,
    fail: bool,
    already_recorded: bool,
}

impl Capture {
    fn new(fail: bool) -> Self {
        Self {
            configs: Mutex::new(Vec::new()),
            prompts: Mutex::new(Vec::new()),
            fail,
            already_recorded: false,
        }
    }
}

#[async_trait]
impl ModelProvider for Capture {
    async fn generate(&self, prompt: &str, config: &GenerationConfig) -> Result<ModelResponse> {
        self.configs.lock().unwrap().push(config.clone());
        self.prompts.lock().unwrap().push(prompt.into());
        if self.fail {
            anyhow::bail!("model unavailable");
        }
        Ok(ModelResponse {
            content: "A concise summary.".into(),
            model: "capture-model".into(),
            usage: None,
            finish_reason: Some("stop".into()),
            tool_calls: None,
            reasoning: None,
        })
    }
    async fn stream(
        &self,
        prompt: &str,
        config: &GenerationConfig,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ModelStreamItem>> + Send>>> {
        let response = self.generate(prompt, config).await?;
        Ok(Box::pin(stream::iter([Ok(ModelStreamItem::Content(
            response.content,
        ))])))
    }
    fn kind(&self) -> ProviderKind {
        ProviderKind::Mock
    }
    fn metadata(&self) -> ProviderMetadata {
        MockProvider::default().metadata()
    }
    fn model_name(&self) -> Option<String> {
        Some("capture-model".into())
    }
    fn records_usage(&self) -> bool {
        self.already_recorded
    }
}

#[tokio::test]
async fn invocation_usage_and_effort_are_not_accumulated_twice() {
    let (mut agent, _dir) = create_test_agent("usage");
    let capture = Arc::new(Capture::new(false));
    agent.provider = capture.clone();
    agent.set_effort(Some(Effort::High));
    agent.run_step("hello").await.unwrap();
    let records = agent.persistence.list_usage("usage").unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].purpose, "main");
    assert_eq!(records[0].model, "capture-model");
    assert!(records[0].estimated);
    assert!(records[0].run_id.is_some());
    assert_eq!(
        capture.configs.lock().unwrap()[0].effort,
        Some(Effort::High)
    );

    let _stream = agent.run_step_streaming("another").await.unwrap();
    agent
        .finalize_streaming_step(
            "answer",
            Some(TokenUsage {
                prompt_tokens: 10,
                completion_tokens: 2,
                total_tokens: 12,
                cached_tokens: 0,
            }),
            Some("stop".into()),
        )
        .await
        .unwrap();
    let records = agent.persistence.list_usage("usage").unwrap();
    assert_eq!(records.len(), 2);
    assert_eq!(records[1].purpose, "streaming");
    assert_eq!(records[1].model, "capture-model");
    assert!(!records[1].estimated);
    assert_eq!(records[1].total_tokens, 12);
    // A repeated finalize cannot create another model invocation.
    agent
        .finalize_streaming_step("answer", None, Some("stop".into()))
        .await
        .unwrap();
    assert_eq!(agent.persistence.list_usage("usage").unwrap().len(), 2);
    assert!(
        capture
            .configs
            .lock()
            .unwrap()
            .iter()
            .all(|c| c.effort == Some(Effort::High))
    );
}

#[tokio::test]
async fn fast_summary_code_and_approval_have_separate_purposes() {
    let (mut agent, _dir) = create_test_agent("aux");
    agent.set_effort(Some(Effort::XHigh));
    agent.provider = Arc::new(Capture::new(false));
    agent.fast_provider = Some(Arc::new(Capture::new(false)));
    let safety = agent.start_safety_budget();
    agent
        .fast_reasoning(&safety, "summarization", "hello")
        .await
        .unwrap();
    agent.profile.show_reasoning = true;
    agent.summarize_reasoning(&safety, "reasoning").await;
    agent
        .auto_approve_tool_call("echo", &json!({"message":"hi"}), Some(&safety))
        .await
        .unwrap();
    let tool = GenerateCodeTool::new(agent.provider.clone());
    tool.execute_with_context(
        json!({"prompt":"code"}),
        ToolExecutionContext {
            persistence: Some(agent.persistence.clone()),
            session_id: Some("aux".into()),
            effort: agent.effort(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let records = agent.persistence.list_usage("aux").unwrap();
    assert_eq!(
        records
            .iter()
            .map(|r| r.purpose.as_str())
            .collect::<Vec<_>>(),
        ["fast", "summarizer", "auto_approval", "code"]
    );
    assert!(records.iter().all(|r| r.estimated));
}

#[tokio::test]
async fn failed_compaction_is_unchanged_success_keeps_complete_tool_pairs() {
    let (mut agent, _dir) = create_test_agent("compact");
    agent.persistence.ensure_session("compact", None).unwrap();
    agent.run_step("remember the project").await.unwrap();
    agent
        .persistence
        .log_tool(
            "compact",
            "a",
            "r",
            "echo",
            &json!({"message":"pair-input"}),
            &json!({"output":"pair-result"}),
            true,
            None,
        )
        .unwrap();
    let before = agent.conversation_history.clone();
    agent.provider = Arc::new(Capture::new(true));
    assert!(agent.compact(Some("keep goals")).await.is_err());
    assert_eq!(agent.conversation_history.len(), before.len());
    assert!(
        agent
            .persistence
            .latest_compaction("compact")
            .unwrap()
            .is_none()
    );
    let capture = Arc::new(Capture::new(false));
    agent.provider = capture.clone();
    agent.compact(Some("keep goals")).await.unwrap();
    assert_eq!(
        agent
            .persistence
            .list_messages("compact", 100)
            .unwrap()
            .len(),
        before.len()
    );
    assert_eq!(agent.conversation_history.len(), 1);
    let c = agent
        .persistence
        .latest_compaction("compact")
        .unwrap()
        .unwrap();
    assert_eq!(c.instructions.as_deref(), Some("keep goals"));
    assert!(c.provenance.unwrap().contains("goals"));
    let prompt = capture.prompts.lock().unwrap()[0].clone();
    assert!(prompt.contains("pair-input") && prompt.contains("pair-result"));
    agent.conversation_history.clear();
    agent.load_history(100).unwrap();
    assert_eq!(agent.conversation_history.len(), 1);
    assert!(agent.conversation_history[0].content.contains("summary"));
    let recalled = agent.recall_memories("remember").await.unwrap();
    assert_eq!(recalled.messages.len(), 1);
    assert!(
        !recalled.messages[0]
            .content
            .contains("remember the project")
    );
    let records = agent.persistence.list_usage("compact").unwrap();
    assert_eq!(records.iter().filter(|r| r.purpose == "compact").count(), 2);
}

#[tokio::test]
async fn proxy_provider_does_not_double_count_usage() {
    let (mut agent, _dir) = create_test_agent("proxy");
    let mut capture = Capture::new(false);
    capture.already_recorded = true;
    agent.provider = Arc::new(capture);
    agent.run_step("hello").await.unwrap();
    assert!(agent.persistence.list_usage("proxy").unwrap().is_empty());
}
