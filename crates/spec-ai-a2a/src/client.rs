use crate::types::*;
use anyhow::{Result, bail};
use eventsource_stream::Eventsource;
use futures::{Stream, StreamExt};
use reqwest::{Url, header};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use spec_ai_config::config::a2a::{A2aRemoteConfig, resolve_credential};
use std::{pin::Pin, time::Duration};

pub type EventStream = Pin<Box<dyn Stream<Item = Result<StreamResponse>> + Send>>;

/// Credentials are sensitive headers; redirects are disabled and discovery
/// cannot move credentials to another origin.
#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    base: Url,
}
impl Client {
    pub fn new(config: &A2aRemoteConfig) -> Result<Self> {
        let base = Url::parse(&config.url)?;
        validate_url(&base)?;
        let mut headers = header::HeaderMap::new();
        headers.insert("a2a-version", header::HeaderValue::from_static(VERSION));
        if let Some(reference) = &config.auth {
            let secret = resolve_credential(reference)?;
            let (name, value) = match &config.api_key_header {
                Some(name) => (header::HeaderName::from_bytes(name.as_bytes())?, secret),
                None => (header::AUTHORIZATION, format!("Bearer {secret}")),
            };
            let mut value = header::HeaderValue::from_str(&value)
                .map_err(|_| anyhow::anyhow!("invalid credential header value"))?;
            value.set_sensitive(true);
            headers.insert(name, value);
        }
        let http = reqwest::Client::builder()
            .default_headers(headers)
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(config.timeout_secs))
            .build()?;
        Ok(Self { http, base })
    }
    pub async fn card(&self) -> Result<AgentCard> {
        let url = if self.base.path().ends_with("agent-card.json") {
            self.base.clone()
        } else {
            Url::parse(&format!(
                "{}/.well-known/agent-card.json",
                self.base.as_str().trim_end_matches('/')
            ))?
        };
        let card: AgentCard = self
            .http
            .get(url)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        self.interface(&card)?;
        Ok(card)
    }
    fn interface(&self, card: &AgentCard) -> Result<Url> {
        let Some(interface) = card
            .supported_interfaces
            .iter()
            .find(|i| i.protocol_binding == "JSONRPC" && i.protocol_version == VERSION)
        else {
            bail!("remote does not advertise A2A 1.0 JSONRPC")
        };
        let url = Url::parse(&interface.url)?;
        validate_url(&url)?;
        if url.origin() != self.base.origin() {
            bail!("agent card interface must have the configured origin");
        }
        Ok(url)
    }
    async fn request(&self, method: &str, params: Value) -> Result<reqwest::Response> {
        let card = self.card().await?;
        let endpoint = self.interface(&card)?;
        Ok(self
            .http
            .post(endpoint)
            .json(&RpcRequest {
                jsonrpc: "2.0".into(),
                id: json!(uuid::Uuid::new_v4().to_string()),
                method: method.into(),
                params,
            })
            .send()
            .await?
            .error_for_status()?)
    }
    pub async fn call<T: DeserializeOwned>(&self, method: &str, params: Value) -> Result<T> {
        let value: Value = self.request(method, params).await?.json().await?;
        if let Some(error) = value.get("error") {
            return Err(serde_json::from_value::<RpcError>(error.clone())?.into());
        }
        if value.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            bail!("invalid JSON-RPC response");
        }
        Ok(serde_json::from_value(
            value
                .get("result")
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("missing JSON-RPC result"))?,
        )?)
    }
    pub async fn send(&self, request: SendMessageRequest) -> Result<SendMessageResponse> {
        self.call("SendMessage", serde_json::to_value(request)?)
            .await
    }
    pub async fn send_text(&self, text: impl Into<String>) -> Result<SendMessageResponse> {
        self.send(SendMessageRequest {
            message: Message::user(text),
            configuration: None,
            extra: Extra::new(),
        })
        .await
    }
    /// Continuations preserve both IDs; no resend occurs during polling.
    pub async fn continue_task(
        &self,
        task: &Task,
        text: impl Into<String>,
    ) -> Result<SendMessageResponse> {
        let mut message = Message::user(text);
        message.task_id = Some(task.id.clone());
        message.context_id = Some(task.context_id.clone());
        self.send(SendMessageRequest {
            message,
            configuration: None,
            extra: Extra::new(),
        })
        .await
    }
    pub async fn get(&self, id: &str, history_length: Option<usize>) -> Result<Task> {
        let mut params = json!({"id":id});
        if let Some(n) = history_length {
            params["historyLength"] = json!(n);
        }
        self.call("GetTask", params).await
    }
    pub async fn list(&self, request: ListTasksRequest) -> Result<ListTasksResponse> {
        self.call("ListTasks", serde_json::to_value(request)?).await
    }
    pub async fn cancel(&self, id: &str) -> Result<Task> {
        self.call("CancelTask", json!({"id":id})).await
    }
    async fn stream(&self, method: &str, params: Value) -> Result<EventStream> {
        let response = self.request(method, params).await?;
        if !response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|h| h.to_str().ok())
            .is_some_and(|s| s.starts_with("text/event-stream"))
        {
            let value: Value = response.json().await?;
            if let Some(error) = value.get("error") {
                return Err(serde_json::from_value::<RpcError>(error.clone())?.into());
            }
            bail!("expected SSE response");
        }
        let events = response.bytes_stream().eventsource();
        Ok(Box::pin(async_stream::try_stream! {
            futures::pin_mut!(events);
            while let Some(event) = events.next().await {
                let value: Value = serde_json::from_str(&event?.data)?;
                if let Some(error) = value.get("error") {
                    Err(serde_json::from_value::<RpcError>(error.clone())?)?;
                }
                let result: StreamResponse = serde_json::from_value(value.get("result").cloned()
                    .ok_or_else(|| anyhow::anyhow!("missing SSE result"))?)?;
                let done = result.final_event();
                yield result;
                if done { break; }
            }
        }))
    }
    pub async fn send_stream(&self, request: SendMessageRequest) -> Result<EventStream> {
        self.stream("SendStreamingMessage", serde_json::to_value(request)?)
            .await
    }
    pub async fn subscribe(&self, id: &str) -> Result<EventStream> {
        self.stream("SubscribeToTask", json!({"id":id})).await
    }
    /// Push methods may only be used when the remote advertises them.
    pub async fn push_config(&self, method: &str, params: Value) -> Result<Value> {
        if !matches!(
            method,
            "CreateTaskPushNotificationConfig"
                | "GetTaskPushNotificationConfig"
                | "ListTaskPushNotificationConfigs"
                | "DeleteTaskPushNotificationConfig"
        ) {
            bail!("invalid push configuration method");
        }
        if !self.card().await?.capabilities.push_notifications {
            return Err(RpcError::new(-32003, "Push notifications not supported").into());
        }
        self.call(method, params).await
    }
}
fn validate_url(url: &Url) -> Result<()> {
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        bail!("A2A URLs cannot contain credentials, query strings, or fragments");
    }
    let loopback = url
        .host_str()
        .is_some_and(spec_ai_config::config::a2a::is_loopback_host);
    if url.scheme() != "https" && !(url.scheme() == "http" && loopback) {
        bail!("A2A URLs require HTTPS (HTTP is allowed only on loopback)");
    }
    Ok(())
}
