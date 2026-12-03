use anyhow::{anyhow, Context, Result};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::env;
use std::time::Duration;

pub const DEFAULT_BASE_URL: &str = "https://opencode.ai/inference/go/openai/v1";
pub const DEFAULT_MODEL: &str = "deepseek-v4.1-flash";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone)]
pub struct OpenCodeClient {
    http: Client,
    base_url: String,
    model: String,
    api_key: Option<String>,
}

impl OpenCodeClient {
    pub fn from_env(http: Client) -> Self {
        let base_url =
            env_non_empty("OPENCODE_BASE_URL").unwrap_or_else(|| DEFAULT_BASE_URL.to_string());
        let model = env_non_empty("OPENCODE_MODEL").unwrap_or_else(|| DEFAULT_MODEL.to_string());
        let api_key = env_non_empty("OPENCODE_API_KEY");

        Self {
            http,
            base_url: base_url.trim_end_matches('/').to_string(),
            model,
            api_key,
        }
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    pub async fn chat_completion(
        &self,
        session_id: &str,
        messages: &[ChatMessage],
        tools: &[ToolDefinition],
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
            max_tokens: 4096,
        };

        let response = self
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
        let body = response
            .text()
            .await
            .context("Failed to read OpenCode Go response body")?;

        if !status.is_success() {
            let preview: String = body.chars().take(500).collect();
            anyhow::bail!("OpenCode Go API error ({status}): {preview}");
        }

        let parsed: ChatCompletionResponse = serde_json::from_str(&body).with_context(|| {
            let preview: String = body.chars().take(500).collect();
            format!("Failed to parse OpenCode Go response: {preview}")
        })?;

        parsed
            .choices
            .into_iter()
            .next()
            .map(|choice| choice.message)
            .ok_or_else(|| anyhow!("OpenCode Go returned no completion choices"))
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
    max_tokens: u32,
}

#[derive(Deserialize)]
struct ChatCompletionResponse {
    choices: Vec<ChatChoice>,
}

#[derive(Deserialize)]
struct ChatChoice {
    message: ChatMessage,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_opencode_tool_call_response() {
        let json = r#"{
            "id": "gw-123",
            "object": "chat.completion",
            "choices": [{
                "index": 0,
                "finish_reason": "tool_calls",
                "message": {
                    "role": "assistant",
                    "content": null,
                    "reasoning_content": "I should call get_weather.",
                    "tool_calls": [{
                        "id": "call_abc",
                        "type": "function",
                        "function": {
                            "name": "get_weather",
                            "arguments": "{\"city\":\"Seattle\"}"
                        }
                    }]
                }
            }]
        }"#;

        let resp: ChatCompletionResponse = serde_json::from_str(json).unwrap();
        let msg = &resp.choices[0].message;
        assert_eq!(msg.role, "assistant");
        assert_eq!(
            msg.reasoning_content.as_deref(),
            Some("I should call get_weather.")
        );
        let calls = msg.tool_calls.as_ref().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].function.name, "get_weather");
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
