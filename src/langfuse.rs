use crate::model::TokenUsage;
use anyhow::{Context, Result};
use reqwest::Client;
use serde_json::{Value, json};
use std::time::Duration;
use time::OffsetDateTime;
use time::macros::format_description;
use uuid::Uuid;

const DEFAULT_BASE_URL: &str = "https://cloud.langfuse.com";
const INGESTION_TIMEOUT: Duration = Duration::from_secs(5);

const TIMESTAMP_FORMAT: &[time::format_description::BorrowedFormatItem<'_>] =
    format_description!("[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z");

/// Minimal Langfuse ingestion client. Uses the public ingestion API directly,
/// so no third-party SDK is required. Configurable via environment variables.
#[derive(Clone)]
pub struct LangfuseClient {
    client: Client,
    ingestion_url: String,
    public_key: String,
    secret_key: String,
}

impl LangfuseClient {
    /// Builds a client from `LANGFUSE_PUBLIC_KEY` and `LANGFUSE_SECRET_KEY`.
    /// The base URL comes from `LANGFUSE_BASE_URL`, falling back to the
    /// Langfuse cloud default.
    /// Returns `None` when the keys are not configured.
    pub fn from_env() -> Option<Self> {
        let public_key = std::env::var("LANGFUSE_PUBLIC_KEY").ok()?;
        let secret_key = std::env::var("LANGFUSE_SECRET_KEY").ok()?;
        if public_key.trim().is_empty() || secret_key.trim().is_empty() {
            return None;
        }
        let base_url = std::env::var("LANGFUSE_BASE_URL")
            .unwrap_or_else(|_| DEFAULT_BASE_URL.to_string())
            .trim_end_matches('/')
            .to_string();
        let client = Client::builder().timeout(INGESTION_TIMEOUT).build().ok()?;
        Some(Self {
            client,
            ingestion_url: format!("{base_url}/api/public/ingestion"),
            public_key,
            secret_key,
        })
    }

    /// The full ingestion endpoint this client reports to.
    pub fn ingestion_url(&self) -> &str {
        &self.ingestion_url
    }

    /// Sends a batch of ingestion events to Langfuse.
    pub async fn ingest(&self, events: Vec<Value>) -> Result<()> {
        if events.is_empty() {
            return Ok(());
        }
        let response = self
            .client
            .post(&self.ingestion_url)
            .basic_auth(&self.public_key, Some(&self.secret_key))
            .json(&json!({ "batch": events }))
            .send()
            .await
            .context("langfuse ingestion request failed")?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            anyhow::bail!("langfuse ingestion failed: {status}: {body}");
        }
        Ok(())
    }
}

/// Generates a random unique identifier for traces, generations, and spans.
pub fn new_id() -> String {
    Uuid::new_v4().to_string()
}

fn now_iso() -> String {
    OffsetDateTime::now_utc()
        .format(&TIMESTAMP_FORMAT)
        .unwrap_or_default()
}

fn event(event_type: &str, body: Value) -> Value {
    json!({
        "id": new_id(),
        "type": event_type,
        "timestamp": now_iso(),
        "body": body,
    })
}

/// Event marking the start of a run-level trace.
pub fn trace_create(trace_id: &str, name: &str, session_id: Option<&str>, input: Value) -> Value {
    let mut body = json!({
        "id": trace_id,
        "name": name,
        "input": input,
    });
    if let Some(session_id) = session_id {
        body["sessionId"] = json!(session_id);
    }
    event("trace-create", body)
}

/// Event attaching final output to a trace.
pub fn trace_update(trace_id: &str, output: Value) -> Value {
    event(
        "trace-update",
        json!({
            "id": trace_id,
            "output": output,
        }),
    )
}

/// Event marking the start of one model step inside a trace.
pub fn generation_create(trace_id: &str, generation_id: &str, model: &str, input: Value) -> Value {
    event(
        "generation-create",
        json!({
            "id": generation_id,
            "traceId": trace_id,
            "name": "model-step",
            "model": model,
            "input": input,
            "startTime": now_iso(),
        }),
    )
}

/// Event completing a model step with its output and token usage.
pub fn generation_update(
    trace_id: &str,
    generation_id: &str,
    output: Value,
    usage: Option<&TokenUsage>,
) -> Value {
    let mut body = json!({
        "id": generation_id,
        "traceId": trace_id,
        "output": output,
        "endTime": now_iso(),
    });
    if let Some(usage) = usage {
        body["usage"] = json!({
            "input": usage.prompt_tokens,
            "output": usage.completion_tokens,
            "total": usage.total_tokens,
            "unit": "TOKENS",
        });
    }
    event("generation-update", body)
}

/// Event marking the start of a tool call nested under a generation.
pub fn span_create(
    trace_id: &str,
    span_id: &str,
    generation_id: Option<&str>,
    name: &str,
    input: Value,
) -> Value {
    let mut body = json!({
        "id": span_id,
        "traceId": trace_id,
        "name": name,
        "input": input,
        "startTime": now_iso(),
    });
    if let Some(generation_id) = generation_id {
        body["parentObservationId"] = json!(generation_id);
    }
    event("span-create", body)
}

/// Event completing a tool call with its result and status level.
pub fn span_update(trace_id: &str, span_id: &str, output: Value, level: &str) -> Value {
    event(
        "span-update",
        json!({
            "id": span_id,
            "traceId": trace_id,
            "output": output,
            "endTime": now_iso(),
            "level": level,
        }),
    )
}
