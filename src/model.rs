use anyhow::{Context, Result, bail};
use async_stream::try_stream;
use eventsource_stream::Eventsource;
use futures_util::{Stream, StreamExt};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::pin::Pin;
use std::time::Duration;

#[derive(Debug, Clone, Serialize)]
pub struct ChatRequest {
    pub model: String,
    pub messages: Vec<ChatMessage>,
    pub tools: Vec<ApiTool>,
    pub tool_choice: &'static str,
    pub stream: bool,
    pub temperature: f32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_completion_tokens: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub tool_calls: Vec<ToolCall>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

impl ChatMessage {
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: "system".to_string(),
            content: Some(content.into()),
            tool_calls: Vec::new(),
            tool_call_id: None,
        }
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: "user".to_string(),
            content: Some(content.into()),
            tool_calls: Vec::new(),
            tool_call_id: None,
        }
    }

    pub fn tool_result(call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: "tool".to_string(),
            content: Some(content.into()),
            tool_calls: Vec::new(),
            tool_call_id: Some(call_id.into()),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    #[serde(rename = "type")]
    pub call_type: String,
    pub function: FunctionCall,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FunctionCall {
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ApiTool {
    #[serde(rename = "type")]
    pub tool_type: &'static str,
    pub function: ApiFunction,
}

#[derive(Debug, Clone, Serialize)]
pub struct ApiFunction {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

#[derive(Debug, Deserialize)]
struct ChatResponse {
    choices: Vec<Choice>,
}

#[derive(Debug, Deserialize)]
struct Choice {
    message: ChatMessage,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct TokenUsage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelEvent {
    TextDelta(String),
    ToolCallDelta {
        index: usize,
        id: Option<String>,
        name: Option<String>,
        arguments: Option<String>,
    },
    Usage(TokenUsage),
    Done,
}

pub type ModelStream = Pin<Box<dyn Stream<Item = Result<ModelEvent>> + Send>>;

#[derive(Debug, Deserialize)]
struct ChatStreamChunk {
    #[serde(default)]
    choices: Vec<StreamChoice>,
    #[serde(default)]
    usage: Option<TokenUsage>,
}

#[derive(Debug, Deserialize)]
struct StreamChoice {
    delta: StreamDelta,
}

#[derive(Debug, Deserialize)]
struct StreamDelta {
    content: Option<String>,
    #[serde(default)]
    tool_calls: Option<Vec<StreamToolCallDelta>>,
}

#[derive(Debug, Deserialize)]
struct StreamToolCallDelta {
    index: usize,
    id: Option<String>,
    function: Option<StreamFunctionDelta>,
}

#[derive(Debug, Deserialize)]
struct StreamFunctionDelta {
    name: Option<String>,
    arguments: Option<String>,
}

fn parse_stream_chunk(data: &str) -> Result<Vec<ModelEvent>> {
    let chunk: ChatStreamChunk = serde_json::from_str(data)
        .with_context(|| format!("invalid streaming model response: {data}"))?;
    let mut events = Vec::new();
    for choice in chunk.choices {
        if let Some(content) = choice.delta.content
            && !content.is_empty()
        {
            events.push(ModelEvent::TextDelta(content));
        }
        for tool_call in choice.delta.tool_calls.unwrap_or_default() {
            let (name, arguments) = tool_call
                .function
                .map_or((None, None), |function| (function.name, function.arguments));
            events.push(ModelEvent::ToolCallDelta {
                index: tool_call.index,
                id: tool_call.id,
                name,
                arguments,
            });
        }
    }
    if let Some(usage) = chunk.usage {
        events.push(ModelEvent::Usage(usage));
    }
    Ok(events)
}

#[derive(Clone)]
pub struct ModelClient {
    client: Client,
    endpoint: String,
    api_key: String,
    model: String,
    timeout: Duration,
    temperature: f32,
    max_completion_tokens: Option<u32>,
    supports_images: bool,
}

impl ModelClient {
    pub fn new(
        endpoint: impl Into<String>,
        api_key: impl Into<String>,
        model: impl Into<String>,
        timeout: Duration,
        temperature: f32,
        max_completion_tokens: Option<u32>,
        supports_images: bool,
    ) -> Result<Self> {
        let client = Client::builder()
            .timeout(timeout)
            .build()
            .context("failed to build HTTP client")?;
        Ok(Self {
            client,
            endpoint: endpoint.into(),
            api_key: api_key.into(),
            model: model.into(),
            timeout,
            temperature,
            max_completion_tokens,
            supports_images,
        })
    }

    pub fn model_name(&self) -> &str {
        &self.model
    }

    /// 当前模型是否支持图片输入(由配置中的 `attachment`/`modalities` 推导)。
    pub fn supports_images(&self) -> bool {
        self.supports_images
    }

    pub async fn complete(
        &self,
        messages: Vec<ChatMessage>,
        tools: Vec<ApiTool>,
    ) -> Result<ChatMessage> {
        let request = ChatRequest {
            model: self.model.clone(),
            messages,
            tools,
            tool_choice: "auto",
            stream: false,
            temperature: self.temperature,
            max_completion_tokens: self.max_completion_tokens,
        };

        tracing::debug!(model = %self.model, timeout_secs = self.timeout.as_secs(), "sending model request");
        let response = self
            .client
            .post(&self.endpoint)
            .bearer_auth(&self.api_key)
            .json(&request)
            .send()
            .await
            .context("model request failed")?;
        let status = response.status();
        let body = response
            .text()
            .await
            .context("failed to read model response")?;
        if !status.is_success() {
            bail!("model request returned {status}: {body}");
        }

        let parsed: ChatResponse = serde_json::from_str(&body)
            .with_context(|| format!("invalid model response: {body}"))?;
        parsed
            .choices
            .into_iter()
            .next()
            .map(|choice| choice.message)
            .context("model response contained no choices")
    }

    pub async fn complete_stream(
        &self,
        messages: Vec<ChatMessage>,
        tools: Vec<ApiTool>,
    ) -> Result<ModelStream> {
        let request = ChatRequest {
            model: self.model.clone(),
            messages,
            tools,
            tool_choice: "auto",
            stream: true,
            temperature: self.temperature,
            max_completion_tokens: self.max_completion_tokens,
        };

        tracing::debug!(model = %self.model, timeout_secs = self.timeout.as_secs(), "sending streaming model request");
        let response = self
            .client
            .post(&self.endpoint)
            .bearer_auth(&self.api_key)
            .json(&request)
            .send()
            .await
            .context("streaming model request failed")?;
        let status = response.status();
        if !status.is_success() {
            let body = response
                .text()
                .await
                .context("failed to read streaming model error")?;
            bail!("model request returned {status}: {body}");
        }

        const UTF8_BOM: &[u8] = &[0xEF, 0xBB, 0xBF];
        let mut is_first = true;
        let byte_stream = response.bytes_stream().map(move |result| {
            result.map(|bytes| {
                if is_first {
                    is_first = false;
                    if bytes.starts_with(UTF8_BOM) {
                        return bytes.slice(UTF8_BOM.len()..);
                    }
                }
                bytes
            })
        });
        let mut event_stream = byte_stream.eventsource();
        let stream = try_stream! {
            while let Some(event_result) = event_stream.next().await {
                let event = event_result.context("invalid server-sent event")?;
                if event.data.trim() == "[DONE]" {
                    yield ModelEvent::Done;
                    break;
                }
                if event.data.trim().is_empty() {
                    continue;
                }

                for event in parse_stream_chunk(&event.data)? {
                    yield event;
                }
            }
        };
        Ok(Box::pin(stream))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_text_and_tool_call_deltas() {
        let events = parse_stream_chunk(
            r#"{
                "choices": [{
                    "delta": {
                        "content": "Inspecting",
                        "tool_calls": [{
                            "index": 1,
                            "id": "call-2",
                            "type": "function",
                            "function": {"name": "read_file", "arguments": "{\"path\":"}
                        }]
                    }
                }]
            }"#,
        )
        .unwrap();

        assert_eq!(events.len(), 2);
        assert_eq!(events[0], ModelEvent::TextDelta("Inspecting".to_string()));
        assert_eq!(
            events[1],
            ModelEvent::ToolCallDelta {
                index: 1,
                id: Some("call-2".to_string()),
                name: Some("read_file".to_string()),
                arguments: Some(r#"{"path":"#.to_string()),
            }
        );
    }
}
