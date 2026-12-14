//! Recording at invocation boundaries, before run totals are accumulated.
use super::model::{ModelProvider, ModelResponse, TokenUsage};
use crate::persistence::Persistence;
use crate::persistence::usage::{UsagePurpose, UsageRecord};

pub async fn generate(
    persistence: &Persistence,
    session: &str,
    run: Option<&str>,
    provider: &dyn ModelProvider,
    purpose: UsagePurpose,
    prompt: &str,
    config: &super::model::GenerationConfig,
) -> anyhow::Result<ModelResponse> {
    let result = provider.generate(prompt, config).await;
    match &result {
        Ok(result) => response(persistence, session, run, provider, purpose, prompt, result),
        Err(_) => record(
            persistence,
            session,
            run,
            provider,
            purpose,
            prompt,
            "",
            None,
            None,
        ),
    }
    result
}

#[allow(clippy::too_many_arguments)]
pub fn record(
    persistence: &Persistence,
    session: &str,
    run: Option<&str>,
    provider: &dyn ModelProvider,
    purpose: UsagePurpose,
    prompt: &str,
    content: &str,
    model: Option<&str>,
    usage: Option<&TokenUsage>,
) {
    if provider.records_usage() {
        return;
    }
    let record = UsageRecord::new(
        session,
        run.map(str::to_string),
        provider.kind().as_str(),
        model
            .map(str::to_string)
            .or_else(|| provider.model_name())
            .unwrap_or_else(|| "unknown".into()),
        purpose,
    );
    let record = match usage {
        Some(u) => record
            .with_tokens(
                u.prompt_tokens.into(),
                u.completion_tokens.into(),
                u.total_tokens.into(),
            )
            .with_cached_tokens(u.cached_tokens.into()),
        None => record.estimated_from(prompt.len(), content.len()),
    };
    if let Err(error) = persistence.record_usage(&record) {
        tracing::warn!(%error, "Failed to persist model usage");
    }
}

pub fn response(
    persistence: &Persistence,
    session: &str,
    run: Option<&str>,
    provider: &dyn ModelProvider,
    purpose: UsagePurpose,
    prompt: &str,
    response: &ModelResponse,
) {
    let completion_bytes = response.content.len()
        + response.reasoning.as_ref().map_or(0, String::len)
        + response
            .tool_calls
            .as_ref()
            .map_or(0, |c| serde_json::to_string(c).unwrap_or_default().len());
    if provider.records_usage() {
        return;
    }
    let record = UsageRecord::new(
        session,
        run.map(str::to_string),
        provider.kind().as_str(),
        &response.model,
        purpose,
    );
    let record = match &response.usage {
        Some(u) => record
            .with_tokens(
                u.prompt_tokens.into(),
                u.completion_tokens.into(),
                u.total_tokens.into(),
            )
            .with_cached_tokens(u.cached_tokens.into()),
        None => record.estimated_from(prompt.len(), completion_bytes),
    };
    if let Err(error) = persistence.record_usage(&record) {
        tracing::warn!(%error, "Failed to persist model usage");
    }
}
