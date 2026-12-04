use async_trait::async_trait;
use log::error;
use twilight_http::client::InteractionClient;
use twilight_interactions::command::{CommandModel, CreateCommand};
use twilight_model::channel::Attachment as ChannelAttachment;
use twilight_model::http::attachment::Attachment as HttpAttachment;
use twilight_model::http::interaction::{
    InteractionResponse, InteractionResponseData, InteractionResponseType,
};
use twilight_model::id::marker::InteractionMarker;
use twilight_model::id::Id;
use twilight_util::builder::embed::{
    EmbedBuilder, EmbedFieldBuilder, EmbedFooterBuilder, ImageSource,
};

use crate::agent::{truncate_chars, AgentServices, StatusOutput};
use crate::utils::embed;

use super::{CommandHandler, CommandHandlerData};

struct InteractionStatusOutput<'a> {
    interaction_client: &'a InteractionClient<'a>,
    interaction_token: &'a str,
    prompt_embed: EmbedBuilder,
}

#[async_trait]
impl StatusOutput for InteractionStatusOutput<'_> {
    async fn update(&mut self, rendered: &str) {
        let embeds = [
            self.prompt_embed.clone().build(),
            embed::pending(
                "Working...",
                truncate_chars(rendered, MAX_EMBED_LEN).as_str(),
            )
            .build(),
        ];
        let _ = self
            .interaction_client
            .update_response(self.interaction_token)
            .embeds(Some(&embeds))
            .await;
    }
}

#[derive(CommandModel, CreateCommand)]
#[command(name = "chat", desc = "Chat with DeepSeek V4.1 Flash (with tools)")]
pub struct ChatCommand {
    /// Prompt to send to the model.
    prompt: String,
    /// Optional image to send alongside the prompt.
    image: Option<ChannelAttachment>,
}

const MAX_EMBED_LEN: usize = 4096;
const MAX_ERROR_LEN: usize = 1000;

#[async_trait]
impl CommandHandler for ChatCommand {
    async fn handle_command(
        &self,
        command_handler_data: CommandHandlerData<'_>,
        interaction_id: Id<InteractionMarker>,
        interaction_token: &'_ str,
    ) {
        let interaction_client = &command_handler_data.interaction_client;

        interaction_client
            .create_response(
                interaction_id,
                interaction_token,
                &(InteractionResponse {
                    kind: InteractionResponseType::ChannelMessageWithSource,
                    data: Some(InteractionResponseData {
                        embeds: Some(vec![embed::pending("Thinking...", "")
                            .field(EmbedFieldBuilder::new("Prompt", &self.prompt))
                            .build()]),
                        ..Default::default()
                    }),
                }),
            )
            .await
            .ok();

        let prompt_embed = {
            let builder = embed::prompt(&self.prompt);
            match self
                .image
                .as_ref()
                .and_then(|img| ImageSource::url(&img.url).ok())
            {
                Some(source) => builder.image(source),
                None => builder,
            }
        };

        let Some(channel_id) = command_handler_data.channel_id else {
            interaction_client
                .update_response(interaction_token)
                .embeds(Some(&[
                    prompt_embed.build(),
                    embed::failure("Could not determine channel ID.").build(),
                ]))
                .await
                .ok();
            return;
        };

        let invoking_user_name = command_handler_data
            .invoking_user
            .as_ref()
            .map(crate::agent::tools::author_label)
            .unwrap_or("User");
        let invoking_user_id = command_handler_data
            .invoking_user
            .as_ref()
            .map(|u| u.id.get());

        let services = AgentServices {
            reqwest_client: &command_handler_data.reqwest_client,
            twilight_client: command_handler_data.twilight_client,
            solana_client: command_handler_data.solana_client.as_ref(),
            wallet_deriver: command_handler_data.wallet_deriver.as_ref(),
            bot_user_id: command_handler_data.bot_user_id,
        };

        let mut status_out = InteractionStatusOutput {
            interaction_client,
            interaction_token,
            prompt_embed: prompt_embed.clone(),
        };

        match command_handler_data
            .agent
            .run_slash_chat(
                channel_id,
                invoking_user_name,
                invoking_user_id,
                &self.prompt,
                self.image.as_ref(),
                &services,
                &mut status_out,
            )
            .await
        {
            Ok(result) => {
                let mut footer_parts =
                    vec![format!("Model: {}", command_handler_data.agent.model())];
                if !result.tools_used.is_empty() {
                    footer_parts.push(format!("Tools: {}", result.tools_used.join(", ")));
                }
                let footer_text = footer_parts.join(" | ");

                let http_attachments: Vec<HttpAttachment> = result
                    .attachments
                    .into_iter()
                    .enumerate()
                    .map(|(i, att)| {
                        HttpAttachment::from_bytes(att.filename, att.bytes, (i + 1) as u64)
                    })
                    .collect();

                let mut response_embed = if result.text.is_empty() && http_attachments.is_empty() {
                    embed::failure("The model finished but generated no output.")
                } else {
                    let mut builder =
                        embed::success().footer(EmbedFooterBuilder::new(&footer_text));
                    if !result.text.is_empty() {
                        builder = builder.description(truncate_chars(&result.text, MAX_EMBED_LEN));
                    }
                    if let Some(first_att) = http_attachments.first() {
                        if let Ok(source) = ImageSource::attachment(&first_att.filename) {
                            builder = builder.image(source);
                        }
                    }
                    builder
                };

                if result.text.is_empty() && !http_attachments.is_empty() {
                    response_embed = response_embed.description("Done!");
                }

                let embeds = [prompt_embed.build(), response_embed.build()];
                let mut req = interaction_client
                    .update_response(interaction_token)
                    .embeds(Some(&embeds));
                if !http_attachments.is_empty() {
                    req = req.attachments(&http_attachments);
                }
                req.await.ok();
            }
            Err(e) => {
                error!("Error executing 'chat' command: {e:#}");
                let message = truncate_chars(&format!("{e:#}"), MAX_ERROR_LEN);
                interaction_client
                    .update_response(interaction_token)
                    .embeds(Some(&[
                        prompt_embed.build(),
                        embed::failure(message).build(),
                    ]))
                    .await
                    .ok();
            }
        }
    }
}
