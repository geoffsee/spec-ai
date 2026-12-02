use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};

struct ImageTool;
#[async_trait]
impl Tool for ImageTool {
    fn name(&self) -> &str {
        "mcp__fixture__image"
    }
    fn description(&self) -> &str {
        "Fixture image"
    }
    fn parameters(&self) -> Value {
        json!({"type":"object"})
    }
    async fn execute(&self, _: Value) -> Result<ToolResult> {
        Ok(crate::tools::content::from_mcp(
            json!({"content":[{"type":"image",
            "mimeType":"image/png","data":STANDARD.encode([1,2,3])}]}),
            self.name(),
        ))
    }
}
struct ImageProvider {
    supported: bool,
}
#[async_trait]
impl ModelProvider for ImageProvider {
    fn supports_images(&self) -> bool {
        self.supported
    }
    async fn generate(&self, prompt: &str, config: &GenerationConfig) -> Result<ModelResponse> {
        self.generate_with_attachments(prompt, &[], config).await
    }
    async fn generate_with_attachments(
        &self,
        prompt: &str,
        images: &[ImageAttachment],
        _: &GenerationConfig,
    ) -> Result<ModelResponse> {
        let pending = !prompt.contains("TOOL_RESULT from mcp__fixture__image:");
        if !pending {
            assert_eq!(images.len(), usize::from(self.supported));
            if self.supported {
                assert_eq!(images[0].data, vec![1, 2, 3]);
                assert!(prompt.contains("from mcp__fixture__image: attached"));
            } else {
                assert!(prompt.contains("not supported by this provider"));
            }
        }
        Ok(ModelResponse {
            content: "checked".into(),
            model: "fixture".into(),
            usage: None,
            reasoning: None,
            finish_reason: Some(if pending { "tool_calls" } else { "stop" }.into()),
            tool_calls: pending.then(|| {
                vec![ToolCall {
                    id: "image".into(),
                    function_name: "mcp__fixture__image".into(),
                    arguments: json!({}),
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
        ProviderKind::Mock
    }
}

#[tokio::test]
async fn tool_images_reach_capable_provider_or_explicit_fallback() {
    for supported in [true, false] {
        let (mut agent, _dir) = create_test_agent("mcp-image-provider");
        agent.provider = Arc::new(ImageProvider { supported });
        agent.tool_registry.register(Arc::new(ImageTool));
        agent.set_approval_override(Some(ApprovalMode::Allow));
        let output = agent.run_step("Inspect the fixture image").await.unwrap();
        assert_eq!(output.tool_invocations.len(), 1);
        assert!(output.tool_invocations[0].success);
    }
}
