use crate::commands::CommandDelegateData;
use activity::get_random_activity;
use commands::CommandDelegate;
use dotenv::dotenv;
use std::{env, error::Error, sync::Arc, time::Duration};
use twilight_cache_inmemory::DefaultInMemoryCache;
use twilight_gateway::{ConfigBuilder, Event, EventTypeFlags, Intents, Shard, ShardId, StreamExt};
use twilight_http::Client as HttpClient;
use twilight_model::{
    gateway::{
        payload::outgoing::{update_presence::UpdatePresencePayload, UpdatePresence},
        presence::Status,
    },
    id::{marker::ApplicationMarker, Id},
};

mod activity;
mod commands;
mod solana;
mod utils;

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error + Send + Sync>> {
    dotenv().ok();
    env_logger::init();
    log::info!("Starting diffusion-bot-rust...");

    let token = env::var("DISCORD_TOKEN")?;

    let intents = Intents::GUILDS | Intents::GUILD_MESSAGES | Intents::DIRECT_MESSAGES;

    let initial_presence =
        UpdatePresencePayload::new(vec![get_random_activity()], false, None, Status::Online)
            .unwrap();
    let config = ConfigBuilder::new(token.clone(), intents)
        .presence(initial_presence)
        .build();
    let mut shard = Shard::with_config(ShardId::ONE, config);
    let sender = shard.sender();

    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(1800)).await;

            let activity = get_random_activity();
            let presence =
                UpdatePresence::new(vec![activity], false, None, Status::Online).unwrap();

            log::debug!("Queueing presence update: {:?}", presence.d.status);
            if let Err(e) = sender.command(&presence) {
                log::error!("Failed to send presence update: {}", e);
            }
        }
    });

    let wallet_deriver = match solana::storage::create_wallet_deriver() {
        Ok(d) => Some(d),
        Err(e) => {
            log::warn!("Wallet deriver not configured: {}", e);
            None
        }
    };

    let solana_client = match solana::client::SolanaClient::new() {
        Ok(client) => {
            let client = Arc::new(client);
            if let Some(ref deriver) = wallet_deriver {
                if let Err(e) = solana::admin::initialize_admin_if_needed(&client, deriver).await {
                    log::warn!("Failed to initialize admin wallet: {}", e);
                }
            }
            Some(client)
        }
        Err(e) => {
            log::warn!("Solana client not configured: {}", e);
            None
        }
    };

    let twilight_client = HttpClient::new(token.clone());

    let bot_user_id = twilight_client
        .current_user()
        .await?
        .model()
        .await?
        .id
        .get();

    let application = twilight_client
        .current_user_application()
        .await?
        .model()
        .await?;
    let application_id = application.id;

    log::info!(
        "Authenticated as bot user {bot_user_id} (app {application_id}, interactions_endpoint_url={:?}, flags={:?})",
        application.interactions_endpoint_url,
        application.flags
    );

    let command_data = Arc::new(CommandDelegateData {
        reqwest_client: reqwest::Client::new(),
        twilight_client,
        solana_client,
        wallet_deriver,
        bot_user_id,
    });

    let interaction_client = command_data.twilight_client.interaction(application_id);

    interaction_client
        .set_global_commands(&command_data.command_definitions())
        .await?;

    log::info!("Registered global slash commands; connecting to Discord gateway...");

    let cache = DefaultInMemoryCache::builder()
        .message_cache_size(10)
        .build();

    while let Some(item) = shard.next_event(EventTypeFlags::all()).await {
        let event = match item {
            Ok(event) => event,
            Err(error) => {
                log::error!("Discord gateway error: {error:?}");
                continue;
            }
        };

        match &event {
            Event::Ready(ready) => {
                log::info!(
                    "Discord gateway ready (user={} id={} guilds={} session={})",
                    ready.user.name,
                    ready.user.id,
                    ready.guilds.len(),
                    ready.session_id
                );
            }
            Event::Resumed => log::info!("Discord gateway resumed"),
            Event::GatewayClose(frame) => log::warn!("Discord gateway closed: {frame:?}"),
            Event::GatewayInvalidateSession(resumable) => {
                log::warn!("Discord gateway invalidated session (resumable={resumable})");
            }
            Event::GatewayReconnect => log::info!("Discord gateway requested reconnect"),
            Event::GatewayHeartbeatAck => log::debug!("Received GatewayHeartbeatAck"),
            Event::InteractionCreate(i) => {
                log::info!("Received interaction id={} kind={:?}", i.id, i.kind);
            }
            Event::MessageCreate(m) => {
                log::debug!(
                    "MessageCreate channel={} guild={:?} author={}",
                    m.channel_id,
                    m.guild_id,
                    m.author.id
                );
            }
            _ => {}
        }

        cache.update(&event);

        tokio::spawn(handle_event(
            event,
            application_id,
            Arc::clone(&command_data),
        ));
    }

    log::error!("Discord gateway event stream ended");

    Ok(())
}

async fn handle_event(
    event: Event,
    application_id: Id<ApplicationMarker>,
    command_data: Arc<CommandDelegateData>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    if let Event::InteractionCreate(i) = event {
        command_data.handle_interaction(i.0, application_id).await;
    }

    Ok(())
}
