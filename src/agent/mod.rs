pub mod client;
pub mod session;
pub mod tools;

use anyhow::Result;
use jiff::Timestamp;
use reqwest::Client as ReqwestClient;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use twilight_http::Client as TwilightClient;
use twilight_model::channel::{Attachment as ChannelAttachment, Message};
use twilight_model::http::attachment::Attachment as HttpAttachment;
use twilight_model::id::marker::{ChannelMarker, MessageMarker};
use twilight_model::id::Id;

use crate::solana::client::SolanaClient;
use crate::solana::storage::WalletDeriver;

use self::client::{ChatMessage, OpenCodeClient};
use self::session::{ChannelSession, SessionStore, MAX_STORED_MESSAGES};
use self::tools::{
    execute_tool, format_message_line, ingest_attachments, tool_definitions, OutgoingAttachment,
    ToolContext,
};

const MAX_TOOL_ROUNDS: usize = 8;
const INITIAL_CONTEXT_LIMIT: u16 = 20;
const DELTA_CONTEXT_LIMIT: u16 = 30;
const MAX_INLINE_IMAGES: usize = 4;
const STALE_CHANNEL_SECS: i64 = 24 * 60 * 60;
const DISCORD_CHUNK_LIMIT: usize = 1950;

pub struct AgentRuntime {
    client: OpenCodeClient,
    store: SessionStore,
    channel_locks: Mutex<HashMap<u64, Arc<Mutex<()>>>>,
}

pub struct AgentTurnResult {
    pub text: String,
    pub attachments: Vec<OutgoingAttachment>,
    pub tools_used: Vec<String>,
}

pub struct AgentServices<'a> {
    pub reqwest_client: &'a ReqwestClient,
    pub twilight_client: &'a TwilightClient,
    pub solana_client: Option<&'a Arc<SolanaClient>>,
    pub wallet_deriver: Option<&'a Arc<WalletDeriver>>,
    pub bot_user_id: u64,
}

impl AgentRuntime {
    pub fn from_env(reqwest_client: ReqwestClient) -> Result<Self> {
        let client = OpenCodeClient::from_env(reqwest_client);
        let store = SessionStore::from_env()?;
        log::info!("Agent runtime initialized with model `{}`", client.model());
        Ok(Self {
            client,
            store,
            channel_locks: Mutex::new(HashMap::new()),
        })
    }

    pub fn model(&self) -> &str {
        self.client.model()
    }

    async fn channel_lock(&self, channel_id: u64) -> Arc<Mutex<()>> {
        let mut locks = self.channel_locks.lock().await;
        locks
            .entry(channel_id)
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    pub async fn reset_channel(&self, channel_id: u64) -> Result<bool> {
        let lock = self.channel_lock(channel_id).await;
        let _guard = lock.lock().await;
        self.store.reset_session(channel_id)
    }

    pub fn should_respond_to_message(&self, message: &Message, bot_user_id: u64) -> bool {
        if message.author.bot || message.author.id.get() == bot_user_id {
            return false;
        }
        message.guild_id.is_none()
            || message.mentions.iter().any(|u| u.id.get() == bot_user_id)
            || message
                .referenced_message
                .as_deref()
                .is_some_and(|r| r.author.id.get() == bot_user_id)
    }

    pub async fn handle_message_event(&self, message: &Message, services: &AgentServices<'_>) {
        if !self.should_respond_to_message(message, services.bot_user_id) {
            return;
        }

        let channel_id = message.channel_id;
        let lock = self.channel_lock(channel_id.get()).await;
        let _guard = lock.lock().await;

        let outcome = tokio::select! {
            res = self.process_discord_message(message, services) => res,
            _ = run_typing_loop(services.twilight_client, channel_id) => unreachable!(),
        };

        match outcome {
            Ok((mut session, result)) => {
                match send_discord_reply(
                    services.twilight_client,
                    channel_id,
                    message.id,
                    &result.text,
                    result.attachments,
                )
                .await
                {
                    Ok(last_sent_id) => {
                        let high_water = last_sent_id
                            .map(|id| id.get().max(message.id.get()))
                            .unwrap_or_else(|| message.id.get());
                        session.last_seen_message_id = Some(high_water);
                        session.touch();
                        if let Err(err) = self.store.save_session(&session) {
                            log::error!("Failed to save channel session: {err:#}");
                        }
                    }
                    Err(err) => {
                        log::error!("Failed to send agent reply to Discord: {err:#}");
                    }
                }
            }
            Err(err) => {
                log::error!("Agent error handling message {}: {err:#}", message.id.get());
                let err_text = format!(
                    "Sorry, I hit an error: `{}`",
                    truncate_chars(&format!("{err:#}"), 400)
                );
                let _ = services
                    .twilight_client
                    .create_message(channel_id)
                    .reply(message.id)
                    .content(&err_text)
                    .await;
            }
        }
    }

    pub async fn run_slash_chat(
        &self,
        channel_id: Id<ChannelMarker>,
        invoking_user_name: &str,
        invoking_user_id: Option<u64>,
        prompt: &str,
        image: Option<&ChannelAttachment>,
        services: &AgentServices<'_>,
    ) -> Result<AgentTurnResult> {
        let lock = self.channel_lock(channel_id.get()).await;
        let _guard = lock.lock().await;

        let mut session = self.load_or_rollover_session(channel_id.get(), true);
        let attachments = image.map(std::slice::from_ref).unwrap_or(&[]);
        let (notes, image_data_urls) =
            ingest_attachments(attachments, services.reqwest_client, &self.store, 1).await;

        let suffix = if notes.is_empty() {
            String::new()
        } else {
            format!(" {}", notes.join(" "))
        };
        let user_text = format!(
            "[{} (id={}) via /chat]: {prompt}{suffix}",
            invoking_user_name,
            invoking_user_id.unwrap_or(0),
        );
        let user_msg = ChatMessage::user_multimodal(user_text, image_data_urls);

        let result = self
            .run_turn_loop(
                &mut session,
                user_msg,
                channel_id,
                None,
                invoking_user_id,
                services,
            )
            .await?;

        session.touch();
        if let Err(err) = self.store.save_session(&session) {
            log::error!("Failed to save channel session after /chat: {err:#}");
        }

        Ok(result)
    }

    fn load_or_rollover_session(&self, channel_id: u64, allow_stale_reset: bool) -> ChannelSession {
        let session = self.store.load_session(channel_id);
        if allow_stale_reset && session.is_stale(STALE_CHANNEL_SECS) {
            log::info!("Resetting stale channel session {channel_id} (>24h idle)");
            ChannelSession::new(channel_id)
        } else {
            session
        }
    }

    async fn process_discord_message(
        &self,
        trigger: &Message,
        services: &AgentServices<'_>,
    ) -> Result<(ChannelSession, AgentTurnResult)> {
        let channel_id = trigger.channel_id;
        let mut session =
            self.load_or_rollover_session(channel_id.get(), trigger.guild_id.is_some());

        let (context_heading, context_messages) = self
            .fetch_context_messages(channel_id, trigger, &session, services)
            .await;

        let mut image_data_urls: Vec<String> = Vec::new();
        let mut sections: Vec<String> = Vec::new();

        // Prioritize inline vision slots: triggering message -> replied-to message -> newest unseen context.
        let (trigger_notes, trigger_images) = ingest_attachments(
            &trigger.attachments,
            services.reqwest_client,
            &self.store,
            MAX_INLINE_IMAGES,
        )
        .await;

        let seen_ids: HashSet<u64> = context_messages.iter().map(|m| m.id.get()).collect();
        let mut referenced_line: Option<String> = None;
        let mut referenced_images = Vec::new();
        if let Some(referenced) = trigger
            .referenced_message
            .as_deref()
            .filter(|r| !seen_ids.contains(&r.id.get()))
        {
            let remaining = MAX_INLINE_IMAGES.saturating_sub(trigger_images.len());
            let (ref_notes, ref_imgs) = ingest_attachments(
                &referenced.attachments,
                services.reqwest_client,
                &self.store,
                remaining,
            )
            .await;
            referenced_images = ref_imgs;
            referenced_line = Some(format_message_line(
                Some("Replied-to message"),
                referenced,
                &referenced.content,
                &ref_notes,
            ));
        }

        let mut remaining_image_slots = MAX_INLINE_IMAGES
            .saturating_sub(trigger_images.len())
            .saturating_sub(referenced_images.len());

        if !context_messages.is_empty() {
            let mut formatted_lines = vec![String::new(); context_messages.len()];
            let mut context_images_rev: Vec<String> = Vec::new();

            for (idx, msg) in context_messages.iter().enumerate().rev() {
                let (notes, imgs) = ingest_attachments(
                    &msg.attachments,
                    services.reqwest_client,
                    &self.store,
                    remaining_image_slots,
                )
                .await;
                remaining_image_slots = remaining_image_slots.saturating_sub(imgs.len());
                context_images_rev.extend(imgs.into_iter().rev());
                formatted_lines[idx] = format_message_line(None, msg, &msg.content, &notes);
            }

            image_data_urls.extend(context_images_rev.into_iter().rev());
            sections.push(format!("{context_heading}\n{}", formatted_lines.join("\n")));
        }

        image_data_urls.extend(referenced_images);
        if let Some(ref_line) = referenced_line {
            sections.push(ref_line);
        }

        image_data_urls.extend(trigger_images);
        let cleaned_trigger = strip_bot_mention(&trigger.content, services.bot_user_id);
        sections.push(format_message_line(
            Some("Current message"),
            trigger,
            &cleaned_trigger,
            &trigger_notes,
        ));

        let user_msg = ChatMessage::user_multimodal(sections.join("\n\n"), image_data_urls);

        let result = self
            .run_turn_loop(
                &mut session,
                user_msg,
                channel_id,
                Some(trigger.id),
                Some(trigger.author.id.get()),
                services,
            )
            .await?;

        Ok((session, result))
    }

    async fn fetch_context_messages(
        &self,
        channel_id: Id<ChannelMarker>,
        trigger: &Message,
        session: &ChannelSession,
        services: &AgentServices<'_>,
    ) -> (&'static str, Vec<Message>) {
        let (heading, fetched) = if let Some(last_seen_id) = session.last_seen_message_id {
            let res: Result<Vec<Message>> = async {
                let mut msgs = services
                    .twilight_client
                    .channel_messages(channel_id)
                    .after(Id::new(last_seen_id))
                    .limit(DELTA_CONTEXT_LIMIT)
                    .await?
                    .model()
                    .await?;
                msgs.retain(|m| m.id != trigger.id && m.author.id.get() != services.bot_user_id);
                Ok(msgs)
            }
            .await;
            ("[Channel messages since your last reply]", res)
        } else {
            let res: Result<Vec<Message>> = async {
                Ok(services
                    .twilight_client
                    .channel_messages(channel_id)
                    .before(trigger.id)
                    .limit(INITIAL_CONTEXT_LIMIT)
                    .await?
                    .model()
                    .await?)
            }
            .await;
            ("[Recent channel history before you were mentioned]", res)
        };

        let mut msgs = match fetched {
            Ok(msgs) => msgs,
            Err(err) => {
                log::warn!("Failed to fetch Discord context for {heading}: {err:#}");
                Vec::new()
            }
        };
        msgs.sort_by_key(|m| m.id.get());
        (heading, msgs)
    }

    async fn run_turn_loop(
        &self,
        session: &mut ChannelSession,
        user_msg: ChatMessage,
        channel_id: Id<ChannelMarker>,
        trigger_message_id: Option<Id<MessageMarker>>,
        invoking_user_id: Option<u64>,
        services: &AgentServices<'_>,
    ) -> Result<AgentTurnResult> {
        let tools = tool_definitions();
        let mut tool_ctx = ToolContext {
            channel_id,
            trigger_message_id,
            invoking_user_id,
            bot_user_id: services.bot_user_id,
            reqwest_client: services.reqwest_client,
            twilight_client: services.twilight_client,
            solana_client: services.solana_client,
            wallet_deriver: services.wallet_deriver,
            store: &self.store,
            outgoing_attachments: Vec::new(),
        };

        let mut live_messages = Vec::with_capacity(session.messages.len() + 4);
        live_messages.push(ChatMessage::system(system_prompt(services.bot_user_id)));
        live_messages.extend(session.messages.iter().cloned());
        live_messages.push(user_msg.clone());

        let mut persisted_turn = vec![user_msg.compacted_for_storage()];
        let mut tools_used = Vec::new();
        let mut final_reply = None;

        for round in 0..MAX_TOOL_ROUNDS {
            let reply = self
                .client
                .chat_completion(&session.session_id, &live_messages, &tools)
                .await?;

            let calls = reply.tool_calls.clone().unwrap_or_default();
            if calls.is_empty() {
                final_reply = Some(reply);
                break;
            }

            log::info!(
                "Agent round {} executing {} tool call(s) in channel {}",
                round + 1,
                calls.len(),
                channel_id.get()
            );

            live_messages.push(reply.clone());
            persisted_turn.push(reply.compacted_for_storage());

            for call in calls {
                let tool_name = call.function.name.clone();
                tools_used.push(tool_name.clone());
                let output =
                    execute_tool(&mut tool_ctx, &tool_name, &call.function.arguments).await;
                let tool_msg = ChatMessage::tool_result(call.id, tool_name, output);
                live_messages.push(tool_msg.clone());
                persisted_turn.push(tool_msg);
            }
        }

        // If the model hit MAX_TOOL_ROUNDS without a final reply, ask once more with tools disabled.
        let final_reply = match final_reply {
            Some(reply) => reply,
            None => {
                self.client
                    .chat_completion(&session.session_id, &live_messages, &[])
                    .await?
            }
        };

        let final_text = final_reply.text_content().trim().to_string();
        persisted_turn.push(final_reply.compacted_for_storage());
        session.messages.extend(persisted_turn);
        session.prune(MAX_STORED_MESSAGES);

        Ok(AgentTurnResult {
            text: final_text,
            attachments: tool_ctx.outgoing_attachments,
            tools_used,
        })
    }
}

fn system_prompt(bot_user_id: u64) -> String {
    let today = Timestamp::now().strftime("%Y-%m-%d %H:%M UTC");
    format!(
        "You are a helpful, witty AI assistant hanging out in a private Discord server with a close group of friends. \
Your Discord user ID is {bot_user_id}. Current time: {today}.\n\n\
Guidelines:\n\
- Be concise and conversational; format responses cleanly for Discord markdown.\n\
- Use your tools whenever helpful: `generate_image` (create or edit images using `reference_image_ids` from `[image id=...]` tags), \
`web_search` (current events/facts), `web_fetch` (read URLs friends share), `fetch_discord_history` (scroll further back in chat), \
`wordle_stats` (Wordle leaderboard + score grid), `check_balances` (Solana token balances), and `react_to_message` (emoji reactions).\n\
- Images returned by `generate_image` and `wordle_stats` are automatically attached to your Discord reply — don't invent fake image URLs, just briefly comment on the result.\n\
- When editing a previously shared or generated image, pass its `img_...` ID in `generate_image.reference_image_ids`.\n\
- Messages include speaker names and Discord IDs like `Name (12345)`. You can mention users with `<@12345>` when natural."
    )
}

async fn run_typing_loop(twilight_client: &TwilightClient, channel_id: Id<ChannelMarker>) {
    loop {
        let _ = twilight_client.create_typing_trigger(channel_id).await;
        tokio::time::sleep(Duration::from_secs(8)).await;
    }
}

async fn send_discord_reply(
    twilight_client: &TwilightClient,
    channel_id: Id<ChannelMarker>,
    reply_to: Id<MessageMarker>,
    text: &str,
    attachments: Vec<OutgoingAttachment>,
) -> Result<Option<Id<MessageMarker>>> {
    let http_attachments: Vec<HttpAttachment> = attachments
        .into_iter()
        .enumerate()
        .map(|(i, att)| HttpAttachment::from_bytes(att.filename, att.bytes, (i + 1) as u64))
        .collect();

    let mut chunks = split_discord_message(text, DISCORD_CHUNK_LIMIT);
    if chunks.is_empty() && http_attachments.is_empty() {
        chunks.push("*(no output)*".to_string());
    }

    if chunks.is_empty() {
        let sent = twilight_client
            .create_message(channel_id)
            .reply(reply_to)
            .attachments(&http_attachments)
            .await?
            .model()
            .await?;
        return Ok(Some(sent.id));
    }

    let mut last_id = None;
    for (idx, chunk) in chunks.iter().enumerate() {
        let mut req = twilight_client.create_message(channel_id).content(chunk);
        if idx == 0 {
            req = req.reply(reply_to);
            if !http_attachments.is_empty() {
                req = req.attachments(&http_attachments);
            }
        }
        let sent = req.await?.model().await?;
        last_id = Some(sent.id);
    }

    Ok(last_id)
}

fn strip_bot_mention(content: &str, bot_user_id: u64) -> String {
    let plain = format!("<@{bot_user_id}>");
    let nick = format!("<@!{bot_user_id}>");
    content
        .replace(&plain, "")
        .replace(&nick, "")
        .trim()
        .to_string()
}

pub fn split_discord_message(text: &str, max_chars: usize) -> Vec<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    if trimmed.chars().count() <= max_chars {
        return vec![trimmed.to_string()];
    }

    let mut chunks = Vec::new();
    let mut remaining = trimmed;

    while !remaining.is_empty() {
        if remaining.chars().count() <= max_chars {
            chunks.push(remaining.trim().to_string());
            break;
        }

        let byte_limit = remaining
            .char_indices()
            .nth(max_chars)
            .map(|(idx, _)| idx)
            .unwrap_or(remaining.len());

        let window = &remaining[..byte_limit];
        let split_at = window
            .rfind("\n\n")
            .filter(|&i| i > byte_limit / 3)
            .or_else(|| window.rfind('\n').filter(|&i| i > byte_limit / 3))
            .or_else(|| window.rfind(' ').filter(|&i| i > byte_limit / 3))
            .unwrap_or(byte_limit);

        let (head, tail) = remaining.split_at(split_at);
        let head = head.trim();
        if !head.is_empty() {
            chunks.push(head.to_string());
        }
        remaining = tail.trim_start();
    }

    chunks
}

pub(crate) fn truncate_chars(s: &str, max_chars: usize) -> String {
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
    fn splits_long_messages_on_boundaries() {
        let text =
            "Paragraph one is here.\n\nParagraph two has more words in it.\n\nParagraph three.";
        let chunks = split_discord_message(text, 40);
        assert!(chunks.len() >= 2);
        for chunk in &chunks {
            assert!(chunk.chars().count() <= 40);
        }
        assert!(chunks.join(" ").contains("Paragraph three."));
    }

    #[test]
    fn strips_bot_mentions() {
        assert_eq!(
            strip_bot_mention("<@12345> hello there", 12345),
            "hello there"
        );
        assert_eq!(
            strip_bot_mention("<@!12345> draw a cat", 12345),
            "draw a cat"
        );
    }

    #[test]
    fn truncates_by_character_count() {
        assert_eq!(truncate_chars("hello", 5), "hello");
        assert_eq!(truncate_chars("hello world", 8), "hello...");
        assert_eq!(truncate_chars("🎉🎉🎉🎉🎉", 4), "🎉...");
    }
}
