use async_trait::async_trait;
use twilight_interactions::command::{CommandModel, CreateCommand};
use twilight_model::http::interaction::{
    InteractionResponse, InteractionResponseData, InteractionResponseType,
};
use twilight_model::id::marker::InteractionMarker;
use twilight_model::id::Id;

use crate::utils::embed;

use super::{CommandHandler, CommandHandlerData};

#[derive(CommandModel, CreateCommand)]
#[command(
    name = "reset",
    desc = "Clear the bot's conversation memory for this channel or thread"
)]
pub struct ResetCommand {}

#[async_trait]
impl CommandHandler for ResetCommand {
    async fn handle_command(
        &self,
        command_handler_data: CommandHandlerData<'_>,
        interaction_id: Id<InteractionMarker>,
        interaction_token: &'_ str,
    ) {
        let embed_result = match command_handler_data.channel_id {
            Some(channel_id) => match command_handler_data
                .agent
                .reset_channel(channel_id.get())
                .await
            {
                Ok(true) => embed::success()
                    .title("Conversation Reset")
                    .description("Cleared conversation memory for this channel.")
                    .build(),
                Ok(false) => embed::info()
                    .title("Already Fresh")
                    .description("There was no saved conversation memory for this channel.")
                    .build(),
                Err(err) => {
                    embed::failure(format!("Failed to reset conversation: {err:#}")).build()
                }
            },
            None => embed::failure("Could not determine channel ID.").build(),
        };

        command_handler_data
            .interaction_client
            .create_response(
                interaction_id,
                interaction_token,
                &InteractionResponse {
                    kind: InteractionResponseType::ChannelMessageWithSource,
                    data: Some(InteractionResponseData {
                        embeds: Some(vec![embed_result]),
                        ..Default::default()
                    }),
                },
            )
            .await
            .ok();
    }
}
