use async_trait::async_trait;
use reqwest::Client as ReqwestClient;
use std::sync::Arc;
use twilight_http::{client::InteractionClient, Client as TwilightClient};
use twilight_interactions::command::{CommandModel, CreateCommand};
use twilight_model::{
    application::{
        command::Command,
        interaction::{Interaction, InteractionData},
    },
    id::{
        marker::{ApplicationMarker, ChannelMarker, InteractionMarker},
        Id,
    },
    user::User,
};

use crate::agent::AgentRuntime;
use crate::solana::client::SolanaClient;
use crate::solana::storage::WalletDeriver;

use self::{balance::BalanceCommand, reset::ResetCommand, send::SendCommand, stats::StatsCommand};

pub mod balance;
mod reset;
mod send;
pub mod stats;
mod stats_grid;

pub struct CommandHandlerData<'a> {
    pub interaction_client: InteractionClient<'a>,
    pub twilight_client: &'a TwilightClient,
    pub invoking_user: Option<User>,
    pub channel_id: Option<Id<ChannelMarker>>,
    pub solana_client: Option<Arc<SolanaClient>>,
    pub wallet_deriver: Option<Arc<WalletDeriver>>,
    pub agent: Arc<AgentRuntime>,
    pub bot_user_id: u64,
}

#[async_trait]
pub trait CommandHandler {
    async fn handle_command(
        &self,
        command_handler_data: CommandHandlerData<'_>,
        interaction_id: Id<InteractionMarker>,
        interaction_token: &'_ str,
    );
}

pub struct CommandDelegateData {
    pub reqwest_client: ReqwestClient,
    pub twilight_client: TwilightClient,
    pub solana_client: Option<Arc<SolanaClient>>,
    pub wallet_deriver: Option<Arc<WalletDeriver>>,
    pub agent: Arc<AgentRuntime>,
    pub bot_user_id: u64,
}

#[async_trait]
pub trait CommandDelegate {
    fn command_definitions(&self) -> Vec<Command>;
    async fn handle_interaction(
        &self,
        interaction: Interaction,
        application_id: Id<ApplicationMarker>,
    );
}

#[async_trait]
impl CommandDelegate for CommandDelegateData {
    fn command_definitions(&self) -> Vec<Command> {
        [
            ResetCommand::create_command(),
            StatsCommand::create_command(),
            BalanceCommand::create_command(),
            SendCommand::create_command(),
        ]
        .map(std::convert::Into::into)
        .to_vec()
    }

    async fn handle_interaction(
        &self,
        interaction: Interaction,
        application_id: Id<ApplicationMarker>,
    ) {
        if let Some(InteractionData::ApplicationCommand(command_data)) = interaction.data {
            let command_name = command_data.name.clone();

            let invoking_user = interaction
                .member
                .as_ref()
                .and_then(|m| m.user.clone())
                .or_else(|| interaction.user.clone());

            let command_handler_data = CommandHandlerData {
                interaction_client: self.twilight_client.interaction(application_id),
                twilight_client: &self.twilight_client,
                invoking_user,
                channel_id: interaction.channel.as_ref().map(|c| c.id),
                solana_client: self.solana_client.clone(),
                wallet_deriver: self.wallet_deriver.clone(),
                agent: Arc::clone(&self.agent),
                bot_user_id: self.bot_user_id,
            };

            macro_rules! dispatch {
                ($command_type:ty) => {
                    match <$command_type>::from_interaction((*command_data).into()) {
                        Ok(command) => {
                            command
                                .handle_command(
                                    command_handler_data,
                                    interaction.id,
                                    &interaction.token,
                                )
                                .await
                        }
                        Err(error) => {
                            log::error!(
                                "Failed to parse /{} interaction: {:?}",
                                command_name,
                                error
                            );
                        }
                    }
                };
            }

            match command_name.as_str() {
                "reset" => {
                    dispatch!(ResetCommand);
                }
                "stats" => {
                    dispatch!(StatsCommand);
                }
                "balance" => {
                    dispatch!(BalanceCommand);
                }
                "send" => {
                    dispatch!(SendCommand);
                }
                _ => {}
            }
        }
    }
}
