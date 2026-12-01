use anyhow::{Context, Result};
use async_trait::async_trait;
use log::error;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::env;
use std::time::{Duration, Instant};
use twilight_http::client::InteractionClient;
use twilight_interactions::command::{CommandModel, CreateCommand};
use twilight_model::channel::Attachment as ChannelAttachment;
use twilight_model::http::interaction::{
    InteractionResponse, InteractionResponseData, InteractionResponseType,
};
use twilight_model::id::marker::InteractionMarker;
use twilight_model::id::Id;
use twilight_util::builder::embed::{
    EmbedBuilder, EmbedFieldBuilder, EmbedFooterBuilder, ImageSource,
};

use crate::utils::embed;

use super::{CommandHandler, CommandHandlerData};

#[derive(CommandModel, CreateCommand)]
#[command(name = "chat", desc = "Chat with GPT 5.6 Luna")]
pub struct ChatCommand {
    /// Prompt to send to the model.
    prompt: String,
    /// Optional image to send alongside the prompt.
    image: Option<ChannelAttachment>,
}

const API_URL: &str = "https://api.replicate.com/v1/models/openai/gpt-5.6-luna/predictions";
const MAX_EMBED_LEN: usize = 4096;
const MAX_ERROR_LEN: usize = 1000;
const POLL_INTERVAL: Duration = Duration::from_secs(1);
const POLL_TIMEOUT: Duration = Duration::from_secs(300);

struct ChatContext<'a> {
    prompt: &'a str,
    image_url: Option<&'a str>,
    interaction_client: &'a InteractionClient<'a>,
    interaction_token: &'a str,
    reqwest_client: &'a Client,
}

impl<'a> ChatContext<'a> {
    fn prompt_embed(&self) -> EmbedBuilder {
        let builder = embed::prompt(self.prompt);
        match self.image_url.and_then(|url| ImageSource::url(url).ok()) {
            Some(source) => builder.image(source),
            None => builder,
        }
    }

    async fn update_embeds(&self, prediction_id: &str, status_embed: EmbedBuilder) {
        self.interaction_client
            .update_response(self.interaction_token)
            .embeds(Some(&[
                self.prompt_embed()
                    .footer(EmbedFooterBuilder::new(prediction_id))
                    .build(),
                status_embed
                    .footer(EmbedFooterBuilder::new(prediction_id))
                    .build(),
            ]))
            .await
            .ok();
    }

    async fn poll_output(
        &self,
        prediction_id: &str,
        get_url: &str,
        auth_header: &str,
    ) -> Result<String> {
        let start = Instant::now();
        let mut last_status = String::new();

        loop {
            if start.elapsed() >= POLL_TIMEOUT {
                anyhow::bail!("Prediction timed out waiting for output.");
            }

            tokio::time::sleep(POLL_INTERVAL).await;

            let response = self
                .reqwest_client
                .get(get_url)
                .header("Authorization", auth_header)
                .send()
                .await
                .context("Failed to poll prediction status")?;

            let status = response.status();
            let body = response
                .text()
                .await
                .context("Failed to read poll response body")?;

            if !status.is_success() {
                anyhow::bail!(
                    "Replicate poll error ({status}): {}",
                    truncate_chars(&body, 500)
                );
            }

            let prediction: ReplicatePrediction = serde_json::from_str(&body).with_context(|| {
                format!(
                    "Failed to parse poll response: {}",
                    truncate_chars(&body, 500)
                )
            })?;

            match prediction.status.as_str() {
                "succeeded" => {
                    return Ok(prediction
                        .output
                        .map(ReplicateOutput::into_string)
                        .unwrap_or_default());
                }
                "failed" | "canceled" => {
                    let detail = prediction
                        .error
                        .unwrap_or_else(|| "No error details returned.".to_string());
                    anyhow::bail!("Prediction {}: {detail}", prediction.status);
                }
                "starting" | "processing" => {
                    let partial = prediction
                        .output
                        .map(ReplicateOutput::into_string)
                        .unwrap_or_default();

                    if !partial.is_empty() {
                        self.update_embeds(
                            prediction_id,
                            embed::pending("Processing...", &truncate_display(&partial)),
                        )
                        .await;
                    } else if prediction.status != last_status {
                        let title = if prediction.status == "starting" {
                            "Starting..."
                        } else {
                            "Processing..."
                        };
                        self.update_embeds(prediction_id, embed::pending(title, ""))
                            .await;
                        last_status = prediction.status;
                    }
                }
                other => {
                    anyhow::bail!("Unexpected prediction status: {other}");
                }
            }
        }
    }

    async fn run(&self) -> Result<()> {
        let token = env::var("REPLICATE_TOKEN").context("REPLICATE_TOKEN is not set")?;
        let auth_header = format!("Bearer {token}");

        let response = self
            .reqwest_client
            .post(API_URL)
            .header("Authorization", &auth_header)
            .header("Prefer", "wait=60")
            .json(&ReplicateRequest {
                input: ReplicateInput {
                    prompt: self.prompt,
                    reasoning_effort: "medium",
                    verbosity: "medium",
                    image_input: self.image_url.into_iter().collect(),
                },
            })
            .send()
            .await
            .context("Failed to submit request")?;

        let status = response.status();
        let body = response
            .text()
            .await
            .context("Failed to read submit response body")?;

        if !status.is_success() {
            anyhow::bail!(
                "Replicate API error ({status}): {}",
                truncate_chars(&body, 500)
            );
        }

        let prediction: ReplicatePrediction = serde_json::from_str(&body).with_context(|| {
            format!(
                "Failed to parse submit response: {}",
                truncate_chars(&body, 500)
            )
        })?;

        let prediction_id = prediction.id;

        let full_output = match prediction.status.as_str() {
            "succeeded" => prediction
                .output
                .map(ReplicateOutput::into_string)
                .unwrap_or_default(),
            "failed" | "canceled" => {
                let detail = prediction
                    .error
                    .unwrap_or_else(|| "No error details returned.".to_string());
                anyhow::bail!("Prediction {}: {detail}", prediction.status);
            }
            _ => {
                let urls = prediction
                    .urls
                    .context("Submit response missing polling URL")?;
                self.update_embeds(&prediction_id, embed::pending("Processing...", ""))
                    .await;
                self.poll_output(&prediction_id, &urls.get, &auth_header)
                    .await?
            }
        };

        let final_embed = if full_output.is_empty() {
            embed::failure("The model finished but generated no output.")
        } else {
            embed::success().description(truncate_display(&full_output))
        };

        self.update_embeds(&prediction_id, final_embed).await;

        Ok(())
    }
}

#[async_trait]
impl CommandHandler for ChatCommand {
    async fn handle_command(
        &self,
        command_handler_data: CommandHandlerData<'_>,
        interaction_id: Id<InteractionMarker>,
        interaction_token: &'_ str,
    ) {
        let ctx = ChatContext {
            prompt: &self.prompt,
            image_url: self.image.as_ref().map(|img| img.url.as_str()),
            interaction_client: &command_handler_data.interaction_client,
            interaction_token,
            reqwest_client: &command_handler_data.reqwest_client,
        };

        ctx.interaction_client
            .create_response(
                interaction_id,
                interaction_token,
                &(InteractionResponse {
                    kind: InteractionResponseType::ChannelMessageWithSource,
                    data: Some(InteractionResponseData {
                        embeds: Some(vec![embed::pending("Chatting", "")
                            .field(EmbedFieldBuilder::new("Prompt", ctx.prompt))
                            .build()]),
                        ..Default::default()
                    }),
                }),
            )
            .await
            .ok();

        if let Err(e) = ctx.run().await {
            error!("Error executing 'chat' command: {e:#}");
            let message = truncate_chars(&format!("{e:#}"), MAX_ERROR_LEN);
            ctx.interaction_client
                .update_response(interaction_token)
                .embeds(Some(&[
                    ctx.prompt_embed().build(),
                    embed::failure(message).build(),
                ]))
                .await
                .ok();
        }
    }
}

#[derive(Serialize)]
struct ReplicateInput<'a> {
    prompt: &'a str,
    reasoning_effort: &'static str,
    verbosity: &'static str,
    image_input: Vec<&'a str>,
}

#[derive(Serialize)]
struct ReplicateRequest<'a> {
    input: ReplicateInput<'a>,
}

#[derive(Deserialize)]
struct Urls {
    get: String,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ReplicateOutput {
    Text(String),
    Chunks(Vec<String>),
}

impl ReplicateOutput {
    fn into_string(self) -> String {
        match self {
            Self::Text(text) => text,
            Self::Chunks(chunks) => chunks.concat(),
        }
    }
}

#[derive(Deserialize)]
struct ReplicatePrediction {
    id: String,
    status: String,
    urls: Option<Urls>,
    output: Option<ReplicateOutput>,
    error: Option<String>,
}

fn truncate_display(s: &str) -> String {
    truncate_chars(s, MAX_EMBED_LEN)
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() > max_chars {
        let truncated: String = s.chars().take(max_chars.saturating_sub(3)).collect();
        format!("{truncated}...")
    } else {
        s.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_string_output_prediction() {
        let json = r#"{
            "id": "4qrz8mjsjsrzt0d26a2tcs982w",
            "model": "openai/gpt-5.6-luna",
            "version": "hidden",
            "status": "succeeded",
            "output": "Hello from Luna",
            "urls": {
                "get": "https://api.replicate.com/v1/predictions/4qrz8mjsjsrzt0d26a2tcs982w",
                "cancel": "https://api.replicate.com/v1/predictions/4qrz8mjsjsrzt0d26a2tcs982w/cancel",
                "web": "https://replicate.com/p/4qrz8mjsjsrzt0d26a2tcs982w"
            }
        }"#;

        let pred: ReplicatePrediction = serde_json::from_str(json).unwrap();
        assert_eq!(pred.id, "4qrz8mjsjsrzt0d26a2tcs982w");
        assert_eq!(pred.status, "succeeded");
        assert_eq!(
            pred.urls.unwrap().get,
            "https://api.replicate.com/v1/predictions/4qrz8mjsjsrzt0d26a2tcs982w"
        );
        assert_eq!(pred.output.unwrap().into_string(), "Hello from Luna");
    }

    #[test]
    fn parses_chunk_array_output_prediction() {
        let json = r#"{
            "id": "abc123",
            "status": "succeeded",
            "output": ["Hello", ", ", "world!"],
            "urls": {
                "get": "https://api.replicate.com/v1/predictions/abc123"
            }
        }"#;

        let pred: ReplicatePrediction = serde_json::from_str(json).unwrap();
        assert_eq!(pred.output.unwrap().into_string(), "Hello, world!");
    }

    #[test]
    fn truncates_by_character_count() {
        assert_eq!(truncate_chars("hello", 5), "hello");
        assert_eq!(truncate_chars("hello world", 8), "hello...");
        assert_eq!(truncate_chars("🎉🎉🎉🎉🎉", 4), "🎉...");
    }
}
