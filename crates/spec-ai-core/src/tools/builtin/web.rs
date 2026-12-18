use crate::embeddings::EmbeddingsClient;
use crate::tools::{Tool, ToolExecutionContext, ToolResult};
use anyhow::Result;
use async_trait::async_trait;
use serde_json::{Value, json};
use std::sync::Arc;

#[cfg(feature = "api")]
use super::WebSearchTool;

#[cfg(feature = "web-scraping")]
use super::WebScraperTool;

/// Categorical tool grouping web search and web scraping behind an `action` discriminator.
pub struct WebTool {
    search: Option<Arc<dyn Tool>>,
    scraper: Option<Arc<dyn Tool>>,
}

impl WebTool {
    /// Construct a `WebTool` backed by whichever web features are enabled at compile time.
    #[allow(unused_variables)]
    pub fn new(embeddings: Option<EmbeddingsClient>) -> Self {
        #[cfg(feature = "api")]
        let search: Option<Arc<dyn Tool>> =
            Some(Arc::new(WebSearchTool::new().with_embeddings(embeddings)));
        #[cfg(not(feature = "api"))]
        let search: Option<Arc<dyn Tool>> = None;

        #[cfg(feature = "web-scraping")]
        let scraper: Option<Arc<dyn Tool>> = Some(Arc::new(WebScraperTool::new()));
        #[cfg(not(feature = "web-scraping"))]
        let scraper: Option<Arc<dyn Tool>> = None;

        Self { search, scraper }
    }

    /// Construct a `WebTool` with explicit backend tools (useful for testing or custom wiring).
    pub fn with_backends(search: Option<Arc<dyn Tool>>, scraper: Option<Arc<dyn Tool>>) -> Self {
        Self { search, scraper }
    }

    fn supported_actions(&self) -> Vec<&'static str> {
        let mut actions = Vec::new();
        if self.search.is_some() {
            actions.push("search");
        }
        if self.scraper.is_some() {
            actions.push("scrape");
        }
        actions
    }
}

#[async_trait]
impl Tool for WebTool {
    fn name(&self) -> &str {
        "web"
    }

    fn is_read_only(&self, _args: &Value) -> bool {
        true
    }

    fn description(&self) -> &str {
        "Search the web or scrape a web page. Pass action: 'search' (with query) or 'scrape' (with url)."
    }

    fn parameters(&self) -> Value {
        let actions = self.supported_actions();
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": actions,
                    "description": "Web operation: 'search' or 'scrape'"
                },
                "query": { "type": "string", "description": "Search query (for action='search')" },
                "max_results": { "type": "integer", "description": "Max search results (for action='search')" },
                "region": { "type": "string", "description": "Region filter (for action='search')" },
                "time_range": { "type": "string", "description": "Time range filter (for action='search')" },
                "site": { "type": "string", "description": "Restrict search to domain (for action='search')" },
                "url": { "type": "string", "description": "URL to scrape (for action='scrape')" },
                "max_pages": { "type": "integer", "description": "Max pages to crawl (for action='scrape')" },
                "depth": { "type": "integer", "description": "Crawl depth (for action='scrape')" },
                "extract_links": { "type": "boolean", "description": "Include extracted links (for action='scrape')" }
            },
            "required": ["action"]
        })
    }

    async fn execute(&self, args: Value) -> Result<ToolResult> {
        self.execute_with_context(args, ToolExecutionContext::default())
            .await
    }

    async fn execute_with_context(
        &self,
        args: Value,
        context: ToolExecutionContext,
    ) -> Result<ToolResult> {
        let Some(action) = args.get("action").and_then(Value::as_str) else {
            return Ok(ToolResult::failure(
                "web requires an 'action' string parameter ('search' or 'scrape')",
            ));
        };

        match action {
            "search" => match &self.search {
                Some(tool) => tool.execute_with_context(args, context).await,
                None => Ok(ToolResult::failure(
                    "web action 'search' is not enabled in this build",
                )),
            },
            "scrape" => match &self.scraper {
                Some(tool) => tool.execute_with_context(args, context).await,
                None => Ok(ToolResult::failure(
                    "web action 'scrape' is not enabled in this build",
                )),
            },
            other => Ok(ToolResult::failure(format!(
                "Unknown web action '{other}'. Expected 'search' or 'scrape'"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct StubBackend(&'static str);

    #[async_trait]
    impl Tool for StubBackend {
        fn name(&self) -> &str {
            self.0
        }

        fn description(&self) -> &str {
            "stub"
        }

        fn parameters(&self) -> Value {
            json!({"type": "object"})
        }

        async fn execute(&self, args: Value) -> Result<ToolResult> {
            Ok(ToolResult::success(format!("{}:{}", self.0, args)))
        }
    }

    #[tokio::test]
    async fn web_tool_dispatches_search_and_scrape_and_rejects_invalid_actions() {
        let tool = WebTool::with_backends(
            Some(Arc::new(StubBackend("web_search"))),
            Some(Arc::new(StubBackend("web_scraper"))),
        );

        assert_eq!(tool.name(), "web");
        assert!(tool.is_read_only(&json!({"action": "search"})));

        let search_res = tool
            .execute(json!({"action": "search", "query": "rust"}))
            .await
            .unwrap();
        assert!(search_res.success);
        assert!(search_res.output.starts_with("web_search:"));
        assert!(search_res.output.contains("rust"));

        let scrape_res = tool
            .execute(json!({"action": "scrape", "url": "https://example.com"}))
            .await
            .unwrap();
        assert!(scrape_res.success);
        assert!(scrape_res.output.starts_with("web_scraper:"));
        assert!(scrape_res.output.contains("example.com"));

        let missing = tool.execute(json!({})).await.unwrap();
        assert!(!missing.success);
        assert!(missing.error.unwrap().contains("requires an 'action'"));

        let invalid = tool.execute(json!({"action": "post"})).await.unwrap();
        assert!(!invalid.success);
        assert!(invalid.error.unwrap().contains("Unknown web action 'post'"));
    }

    #[tokio::test]
    async fn web_tool_reports_disabled_backend_cleanly() {
        let tool = WebTool::with_backends(None, None);
        let res = tool
            .execute(json!({"action": "search", "query": "rust"}))
            .await
            .unwrap();
        assert!(!res.success);
        assert!(res.error.unwrap().contains("not enabled"));
    }
}
