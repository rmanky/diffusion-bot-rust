use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::env;
use std::time::Duration;

pub const DEFAULT_BASE_URL: &str = "https://opencode.ai/inference/go/openai/v1";
pub const DEFAULT_MODEL: &str = "deepseek-v4.1-flash";
pub const DEFAULT_REASONING_EFFORT: &str = "low";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone)]
pub enum StreamDelta {
    Reasoning(String),
    Content(String),
    ToolCallStarted { name: String },
}

#[async_trait]
pub trait StreamHandler: Send {
    async fn on_delta(&mut self, delta: StreamDelta);
}

#[cfg(test)]
pub struct NoopStreamHandler;

#[cfg(test)]
#[async_trait]
impl StreamHandler for NoopStreamHandler {
    async fn on_delta(&mut self, _delta: StreamDelta) {}
}

#[derive(Debug, Clone)]
pub struct OpenCodeClient {
    http: Client,
    base_url: String,
    model: String,
    reasoning_effort: Option<String>,
    api_key: Option<String>,
}

impl OpenCodeClient {
    pub fn from_env(http: Client) -> Self {
        let base_url =
            env_non_empty("OPENCODE_BASE_URL").unwrap_or_else(|| DEFAULT_BASE_URL.to_string());
        let model = env_non_empty("OPENCODE_MODEL").unwrap_or_else(|| DEFAULT_MODEL.to_string());
        let reasoning_effort = match env_non_empty("OPENCODE_REASONING_EFFORT") {
            Some(v) if v.eq_ignore_ascii_case("none") || v.eq_ignore_ascii_case("off") => None,
            Some(v) => Some(v),
            None => Some(DEFAULT_REASONING_EFFORT.to_string()),
        };
        let api_key = env_non_empty("OPENCODE_API_KEY");

        Self {
            http,
            base_url: base_url.trim_end_matches('/').to_string(),
            model,
            reasoning_effort,
            api_key,
        }
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    #[cfg(test)]
    pub async fn chat_completion(
        &self,
        session_id: &str,
        messages: &[ChatMessage],
        tools: &[ToolDefinition],
    ) -> Result<ChatMessage> {
        self.chat_completion_streaming(session_id, messages, tools, &mut NoopStreamHandler)
            .await
    }

    pub async fn chat_completion_streaming(
        &self,
        session_id: &str,
        messages: &[ChatMessage],
        tools: &[ToolDefinition],
        handler: &mut dyn StreamHandler,
    ) -> Result<ChatMessage> {
        let api_key = self
            .api_key
            .as_deref()
            .ok_or_else(|| anyhow!("OPENCODE_API_KEY is not set"))?;

        let url = format!("{}/chat/completions", self.base_url);
        let request_body = ChatCompletionRequest {
            model: &self.model,
            messages,
            tools: (!tools.is_empty()).then_some(tools),
            tool_choice: (!tools.is_empty()).then_some("auto"),
            reasoning_effort: self.reasoning_effort.as_deref(),
            stream: true,
            max_tokens: 4096,
        };

        let mut response = self
            .http
            .post(&url)
            .timeout(REQUEST_TIMEOUT)
            .bearer_auth(api_key)
            .header("x-opencode-session", session_id)
            .json(&request_body)
            .send()
            .await
            .context("Failed to send request to OpenCode Go")?;

        let status = response.status();
        if !status.is_success() {
            let body = response
                .text()
                .await
                .context("Failed to read OpenCode Go error body")?;
            let preview: String = body.chars().take(500).collect();
            anyhow::bail!("OpenCode Go API error ({status}): {preview}");
        }

        let mut acc = StreamAccumulator::default();
        let mut line_buf = Vec::new();

        while let Some(chunk) = response
            .chunk()
            .await
            .context("Failed reading OpenCode Go stream chunk")?
        {
            line_buf.extend_from_slice(&chunk);
            while let Some(pos) = line_buf.iter().position(|&b| b == b'\n') {
                let raw_line: Vec<u8> = line_buf.drain(..=pos).collect();
                if let Some(done) = process_sse_line(&raw_line, &mut acc, handler).await? {
                    if done {
                        return Ok(acc.into_message());
                    }
                }
            }
        }

        if !line_buf.is_empty() {
            let _ = process_sse_line(&line_buf, &mut acc, handler).await?;
        }

        Ok(acc.into_message())
    }
}

async fn process_sse_line(
    raw_line: &[u8],
    acc: &mut StreamAccumulator,
    handler: &mut dyn StreamHandler,
) -> Result<Option<bool>> {
    let line = String::from_utf8_lossy(raw_line);
    let trimmed = line.trim();
    let Some(payload) = trimmed.strip_prefix("data:") else {
        return Ok(None);
    };
    let payload = payload.trim();
    if payload.is_empty() {
        return Ok(None);
    }
    if payload == "[DONE]" {
        return Ok(Some(true));
    }

    let chunk: StreamChunk = serde_json::from_str(payload).with_context(|| {
        let preview: String = payload.chars().take(300).collect();
        format!("Failed to parse OpenCode Go SSE chunk: {preview}")
    })?;

    for event in acc.apply_chunk(chunk) {
        handler.on_delta(event).await;
    }

    Ok(Some(false))
}

#[derive(Default)]
struct StreamAccumulator {
    content: String,
    reasoning: String,
    tool_calls: BTreeMap<usize, ToolCall>,
}

impl StreamAccumulator {
    fn apply_chunk(&mut self, chunk: StreamChunk) -> Vec<StreamDelta> {
        let mut events = Vec::new();
        let Some(choice) = chunk.choices.into_iter().next() else {
            return events;
        };
        let delta = choice.delta;

        if let Some(reasoning) = delta.reasoning_content {
            if !reasoning.is_empty() {
                self.reasoning.push_str(&reasoning);
                events.push(StreamDelta::Reasoning(reasoning));
            }
        }

        if let Some(content) = delta.content {
            if !content.is_empty() {
                self.content.push_str(&content);
                events.push(StreamDelta::Content(content));
            }
        }

        if let Some(tool_deltas) = delta.tool_calls {
            for td in tool_deltas {
                let entry = self.tool_calls.entry(td.index).or_insert_with(|| ToolCall {
                    id: String::new(),
                    kind: "function".to_string(),
                    function: ToolCallFunction {
                        name: String::new(),
                        arguments: String::new(),
                    },
                });
                if let Some(id) = td.id {
                    entry.id = id;
                }
                if let Some(kind) = td.kind {
                    entry.kind = kind;
                }
                if let Some(func) = td.function {
                    if let Some(name) = func.name {
                        let was_empty = entry.function.name.is_empty();
                        entry.function.name.push_str(&name);
                        if was_empty && !entry.function.name.is_empty() {
                            events.push(StreamDelta::ToolCallStarted {
                                name: entry.function.name.clone(),
                            });
                        }
                    }
                    if let Some(args) = func.arguments {
                        entry.function.arguments.push_str(&args);
                    }
                }
            }
        }

        events
    }

    fn into_message(self) -> ChatMessage {
        let tool_calls: Vec<ToolCall> = self.tool_calls.into_values().collect();
        ChatMessage {
            role: "assistant".to_string(),
            content: (!self.content.is_empty()).then_some(MessageContent::Text(self.content)),
            reasoning_content: (!self.reasoning.is_empty()).then_some(self.reasoning),
            tool_calls: (!tool_calls.is_empty()).then_some(tool_calls),
            ..Default::default()
        }
    }
}

fn env_non_empty(key: &str) -> Option<String> {
    env::var(key).ok().filter(|v| !v.trim().is_empty())
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum MessageContent {
    Text(String),
    Parts(Vec<ContentPart>),
}

impl MessageContent {
    pub fn as_text(&self) -> String {
        match self {
            Self::Text(text) => text.clone(),
            Self::Parts(parts) => parts
                .iter()
                .filter_map(|part| match part {
                    ContentPart::Text { text } => Some(text.as_str()),
                    ContentPart::ImageUrl { .. } => None,
                })
                .collect::<Vec<_>>()
                .join("\n"),
        }
    }

    pub fn strip_images(&self) -> Self {
        Self::Text(self.as_text())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentPart {
    Text { text: String },
    ImageUrl { image_url: ImageUrlPart },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ImageUrlPart {
    pub url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolCall {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub function: ToolCallFunction,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolCallFunction {
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ChatMessage {
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<MessageContent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

impl ChatMessage {
    pub fn system(text: impl Into<String>) -> Self {
        Self {
            role: "system".to_string(),
            content: Some(MessageContent::Text(text.into())),
            ..Default::default()
        }
    }

    pub fn user_text(text: impl Into<String>) -> Self {
        Self {
            role: "user".to_string(),
            content: Some(MessageContent::Text(text.into())),
            ..Default::default()
        }
    }

    pub fn user_multimodal(text: String, image_data_urls: Vec<String>) -> Self {
        if image_data_urls.is_empty() {
            return Self::user_text(text);
        }
        let mut parts = Vec::with_capacity(1 + image_data_urls.len());
        parts.push(ContentPart::Text { text });
        parts.extend(
            image_data_urls
                .into_iter()
                .map(|url| ContentPart::ImageUrl {
                    image_url: ImageUrlPart { url },
                }),
        );
        Self {
            role: "user".to_string(),
            content: Some(MessageContent::Parts(parts)),
            ..Default::default()
        }
    }

    pub fn tool_result(
        tool_call_id: impl Into<String>,
        name: impl Into<String>,
        content: impl Into<String>,
    ) -> Self {
        Self {
            role: "tool".to_string(),
            content: Some(MessageContent::Text(content.into())),
            tool_call_id: Some(tool_call_id.into()),
            name: Some(name.into()),
            ..Default::default()
        }
    }

    /// Returns a compact version safe to persist across turns:
    /// strips inline base64 image payloads and reasoning traces.
    pub fn compacted_for_storage(&self) -> Self {
        Self {
            content: self.content.as_ref().map(MessageContent::strip_images),
            reasoning_content: None,
            ..self.clone()
        }
    }

    pub fn text_content(&self) -> String {
        self.content
            .as_ref()
            .map(MessageContent::as_text)
            .unwrap_or_default()
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ToolDefinition {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub function: ToolFunctionDefinition,
}

#[derive(Debug, Clone, Serialize)]
pub struct ToolFunctionDefinition {
    pub name: &'static str,
    pub description: &'static str,
    pub parameters: Value,
}

impl ToolDefinition {
    pub fn function(name: &'static str, description: &'static str, parameters: Value) -> Self {
        Self {
            kind: "function",
            function: ToolFunctionDefinition {
                name,
                description,
                parameters,
            },
        }
    }
}

#[derive(Serialize)]
struct ChatCompletionRequest<'a> {
    model: &'a str,
    messages: &'a [ChatMessage],
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<&'a [ToolDefinition]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<&'a str>,
    stream: bool,
    max_tokens: u32,
}

#[derive(Deserialize)]
struct StreamChunk {
    #[serde(default)]
    choices: Vec<StreamChoice>,
}

#[derive(Deserialize)]
struct StreamChoice {
    #[serde(default)]
    delta: StreamChoiceDelta,
}

#[derive(Default, Deserialize)]
struct StreamChoiceDelta {
    content: Option<String>,
    reasoning_content: Option<String>,
    tool_calls: Option<Vec<ToolCallDelta>>,
}

#[derive(Deserialize)]
struct ToolCallDelta {
    #[serde(default)]
    index: usize,
    id: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    function: Option<ToolCallFunctionDelta>,
}

#[derive(Deserialize)]
struct ToolCallFunctionDelta {
    name: Option<String>,
    arguments: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accumulates_streamed_reasoning_and_tool_calls() {
        let chunks = [
            r#"{"choices":[{"delta":{"reasoning_content":"Thinking "}}]}"#,
            r#"{"choices":[{"delta":{"reasoning_content":"about Tokyo."}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"get_weather","arguments":""}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"city\":"}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"Tokyo\"}"}}]}}]}"#,
        ];

        let mut acc = StreamAccumulator::default();
        let mut saw_tool_start = false;
        for raw in chunks {
            let chunk: StreamChunk = serde_json::from_str(raw).unwrap();
            for ev in acc.apply_chunk(chunk) {
                if matches!(ev, StreamDelta::ToolCallStarted { ref name } if name == "get_weather")
                {
                    saw_tool_start = true;
                }
            }
        }

        assert!(saw_tool_start);
        let msg = acc.into_message();
        assert_eq!(
            msg.reasoning_content.as_deref(),
            Some("Thinking about Tokyo.")
        );
        let calls = msg.tool_calls.unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "call_1");
        assert_eq!(calls[0].function.name, "get_weather");
        assert_eq!(calls[0].function.arguments, r#"{"city":"Tokyo"}"#);
    }

    #[test]
    fn compacts_multimodal_messages_for_storage() {
        let msg = ChatMessage::user_multimodal(
            "Check [image img_1]".to_string(),
            vec!["data:image/png;base64,AAAA".to_string()],
        );
        let compacted = msg.compacted_for_storage();
        assert_eq!(
            compacted.content,
            Some(MessageContent::Text("Check [image img_1]".to_string()))
        );
    }

    #[tokio::test]
    #[ignore = "hits live OpenCode Go API using OPENCODE_API_KEY from .env"]
    async fn live_opencode_go_tool_roundtrip() {
        dotenv::dotenv().ok();
        let client = OpenCodeClient::from_env(reqwest::Client::new());
        assert_eq!(client.model(), DEFAULT_MODEL);

        let tools = vec![ToolDefinition::function(
            "get_lucky_number",
            "Returns the server's secret lucky number.",
            serde_json::json!({ "type": "object", "properties": {} }),
        )];

        let mut messages = vec![
            ChatMessage::system("Always call get_lucky_number when asked for the lucky number."),
            ChatMessage::user_text("What is the server's secret lucky number?"),
        ];

        let first = client
            .chat_completion("live-test-session", &messages, &tools)
            .await
            .expect("first completion failed");
        let calls = first
            .tool_calls
            .clone()
            .expect("model should request get_lucky_number");
        assert_eq!(calls[0].function.name, "get_lucky_number");

        messages.push(first);
        messages.push(ChatMessage::tool_result(
            &calls[0].id,
            "get_lucky_number",
            "{\"lucky_number\": 4242}",
        ));

        let final_reply = client
            .chat_completion("live-test-session", &messages, &tools)
            .await
            .expect("second completion failed");
        assert!(
            final_reply.text_content().contains("4242"),
            "expected final reply to mention 4242, got: {}",
            final_reply.text_content()
        );
    }
}
