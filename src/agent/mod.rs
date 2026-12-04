pub mod client;
pub mod session;
pub mod tools;

use anyhow::Result;
use async_trait::async_trait;
use jiff::Timestamp;
use reqwest::Client as ReqwestClient;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use twilight_http::Client as TwilightClient;
use twilight_model::channel::{Attachment as ChannelAttachment, Message};
use twilight_model::http::attachment::Attachment as HttpAttachment;
use twilight_model::id::marker::{ChannelMarker, MessageMarker};
use twilight_model::id::Id;

use crate::solana::client::SolanaClient;
use crate::solana::storage::WalletDeriver;

use self::client::{ChatMessage, OpenCodeClient, StreamDelta, StreamHandler};
use self::session::{ChannelSession, SessionStore, MAX_STORED_MESSAGES};
use self::tools::{
    author_label, execute_tool, format_message_line, format_timestamp_utc, format_user_directory,
    ingest_attachments, tool_definitions, OutgoingAttachment, ToolContext,
};

const MAX_TOOL_ROUNDS: usize = 8;
const INITIAL_CONTEXT_LIMIT: u16 = 20;
const DELTA_CONTEXT_LIMIT: u16 = 30;
const MAX_INLINE_IMAGES: usize = 4;
const STALE_CHANNEL_SECS: i64 = 24 * 60 * 60;
const DISCORD_CHUNK_LIMIT: usize = 1950;
const STREAM_EDIT_INTERVAL: Duration = Duration::from_millis(1200);
const TOOL_EDIT_INTERVAL: Duration = Duration::from_millis(400);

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

#[async_trait]
pub trait StatusOutput: Send {
    async fn update(&mut self, rendered: &str);
}

#[derive(Default)]
struct StatusState {
    completed_tools: Vec<String>,
    active_tool: Option<String>,
    current_thought: String,
    draft_text: String,
}

impl StatusState {
    fn start_round(&mut self) {
        self.current_thought.clear();
        self.draft_text.clear();
        self.active_tool = None;
    }

    fn render(&self) -> String {
        let draft = self.draft_text.trim();
        if !draft.is_empty() && self.active_tool.is_none() {
            let mut out = truncate_chars(draft, 1750);
            if !self.completed_tools.is_empty() {
                let summary = self
                    .completed_tools
                    .iter()
                    .map(|t| format!("✓ {t}"))
                    .collect::<Vec<_>>()
                    .join(" · ");
                out.push_str(&format!("\n\n-# {summary}"));
            }
            return out;
        }

        let mut lines = Vec::new();
        let recent_start = self.completed_tools.len().saturating_sub(4);
        for tool in &self.completed_tools[recent_start..] {
            lines.push(format!("-# ✓ {tool}"));
        }
        if let Some(active) = &self.active_tool {
            lines.push(format!("-# ⏳ {active}..."));
        }
        let thought = tail_thought(&self.current_thought, 180);
        if !thought.is_empty() {
            lines.push(format!("-# 💭 *{thought}*"));
        }
        if lines.is_empty() {
            "-# Thinking...".to_string()
        } else {
            lines.join("\n")
        }
    }
}

struct LiveProgress<'a> {
    state: StatusState,
    output: &'a mut dyn StatusOutput,
    last_edit: Instant,
    last_rendered: String,
}

impl<'a> LiveProgress<'a> {
    fn new(output: &'a mut dyn StatusOutput) -> Self {
        Self {
            state: StatusState::default(),
            output,
            // Allow the first meaningful update to flush immediately.
            last_edit: Instant::now() - STREAM_EDIT_INTERVAL,
            last_rendered: String::new(),
        }
    }

    async fn flush_if_due(&mut self, min_interval: Duration) {
        if self.last_edit.elapsed() < min_interval {
            return;
        }
        let rendered = self.state.render();
        if rendered == self.last_rendered {
            return;
        }
        self.output.update(&rendered).await;
        self.last_rendered = rendered;
        self.last_edit = Instant::now();
    }

    async fn on_tool_start(&mut self, label: String) {
        self.state.active_tool = Some(label);
        self.flush_if_due(TOOL_EDIT_INTERVAL).await;
    }

    async fn on_tool_finish(&mut self, label: String) {
        self.state.active_tool = None;
        self.state.completed_tools.push(label);
        self.flush_if_due(TOOL_EDIT_INTERVAL).await;
    }
}

#[async_trait]
impl StreamHandler for LiveProgress<'_> {
    async fn on_delta(&mut self, delta: StreamDelta) {
        match delta {
            StreamDelta::Reasoning(chunk) => {
                self.state.current_thought.push_str(&chunk);
                self.flush_if_due(STREAM_EDIT_INTERVAL).await;
            }
            StreamDelta::Content(chunk) => {
                self.state.draft_text.push_str(&chunk);
                self.flush_if_due(STREAM_EDIT_INTERVAL).await;
            }
            StreamDelta::ToolCallStarted { name } => {
                self.state.active_tool = Some(name);
                self.flush_if_due(TOOL_EDIT_INTERVAL).await;
            }
        }
    }
}

struct MessageStatusOutput<'a> {
    twilight_client: &'a TwilightClient,
    channel_id: Id<ChannelMarker>,
    message_id: Option<Id<MessageMarker>>,
}

#[async_trait]
impl StatusOutput for MessageStatusOutput<'_> {
    async fn update(&mut self, rendered: &str) {
        let Some(msg_id) = self.message_id else {
            return;
        };
        if let Err(err) = self
            .twilight_client
            .update_message(self.channel_id, msg_id)
            .content(Some(rendered))
            .await
        {
            log::debug!("Failed to update live status message: {err}");
        }
    }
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

        let status_msg_id = match services
            .twilight_client
            .create_message(channel_id)
            .content("-# Thinking...")
            .await
        {
            Ok(resp) => resp.model().await.ok().map(|m| m.id),
            Err(err) => {
                log::warn!("Failed to send initial status message: {err}");
                None
            }
        };

        let mut status_out = MessageStatusOutput {
            twilight_client: services.twilight_client,
            channel_id,
            message_id: status_msg_id,
        };

        let outcome = self
            .process_discord_message(message, services, &mut status_out)
            .await;

        match outcome {
            Ok((mut session, result)) => {
                match finalize_discord_message(
                    services.twilight_client,
                    channel_id,
                    status_msg_id,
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
                if let Some(msg_id) = status_msg_id {
                    let _ = services
                        .twilight_client
                        .update_message(channel_id, msg_id)
                        .content(Some(&err_text))
                        .await;
                } else {
                    let _ = services
                        .twilight_client
                        .create_message(channel_id)
                        .content(&err_text)
                        .await;
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn run_slash_chat(
        &self,
        channel_id: Id<ChannelMarker>,
        invoking_user_name: &str,
        invoking_user_id: Option<u64>,
        prompt: &str,
        image: Option<&ChannelAttachment>,
        services: &AgentServices<'_>,
        status_out: &mut dyn StatusOutput,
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
        let ts = format_timestamp_utc(Timestamp::now().as_second());
        let mut sections = Vec::new();
        if let Some(uid) = invoking_user_id {
            sections.push(format!("Users: {invoking_user_name}={uid}"));
        }
        sections.push(format!(
            "[{ts}] {invoking_user_name} (/chat): {prompt}{suffix}"
        ));
        let user_msg = ChatMessage::user_multimodal(sections.join("\n"), image_data_urls);

        let result = self
            .run_turn_loop(
                &mut session,
                user_msg,
                channel_id,
                invoking_user_id,
                services,
                status_out,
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
        status_out: &mut dyn StatusOutput,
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
        let referenced_msg = trigger
            .referenced_message
            .as_deref()
            .filter(|r| !seen_ids.contains(&r.id.get()));

        let mut referenced_line: Option<String> = None;
        let mut referenced_images = Vec::new();
        if let Some(referenced) = referenced_msg {
            let remaining = MAX_INLINE_IMAGES.saturating_sub(trigger_images.len());
            let (ref_notes, ref_imgs) = ingest_attachments(
                &referenced.attachments,
                services.reqwest_client,
                &self.store,
                remaining,
            )
            .await;
            referenced_images = ref_imgs;
            referenced_line = Some(format!(
                "[Replying to]\n{}",
                format_message_line(referenced, &referenced.content, &ref_notes)
            ));
        }

        // Send a single deduplicated Name=ID map for participants in this turn.
        let participant_users = context_messages
            .iter()
            .chain(referenced_msg)
            .chain(std::iter::once(trigger))
            .map(|m| (m.author.id.get(), author_label(&m.author)));
        if let Some(dir) = format_user_directory(participant_users) {
            sections.push(dir);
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
                formatted_lines[idx] = format_message_line(msg, &msg.content, &notes);
            }

            let oldest_id = context_messages[0].id.get();
            image_data_urls.extend(context_images_rev.into_iter().rev());
            sections.push(format!(
                "[{context_heading} | oldest_id={oldest_id}]\n{}",
                formatted_lines.join("\n")
            ));
        }

        image_data_urls.extend(referenced_images);
        if let Some(ref_line) = referenced_line {
            sections.push(ref_line);
        }

        image_data_urls.extend(trigger_images);
        let cleaned_trigger = strip_bot_mention(&trigger.content, services.bot_user_id);
        sections.push(format_message_line(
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
                Some(trigger.author.id.get()),
                services,
                status_out,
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
            ("Messages since last reply", res)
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
            ("Recent history", res)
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

    #[allow(clippy::too_many_arguments)]
    async fn run_turn_loop(
        &self,
        session: &mut ChannelSession,
        user_msg: ChatMessage,
        channel_id: Id<ChannelMarker>,
        invoking_user_id: Option<u64>,
        services: &AgentServices<'_>,
        status_out: &mut dyn StatusOutput,
    ) -> Result<AgentTurnResult> {
        let tools = tool_definitions();
        let mut tool_ctx = ToolContext {
            channel_id,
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
        let mut progress = LiveProgress::new(status_out);
        let mut final_reply = None;

        for round in 0..MAX_TOOL_ROUNDS {
            progress.state.start_round();
            let reply = self
                .client
                .chat_completion_streaming(
                    &session.session_id,
                    &live_messages,
                    &tools,
                    &mut progress,
                )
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
                let label = format_tool_label(&tool_name, &call.function.arguments);
                tools_used.push(tool_name.clone());

                progress.on_tool_start(label.clone()).await;
                let output =
                    execute_tool(&mut tool_ctx, &tool_name, &call.function.arguments).await;
                progress.on_tool_finish(label).await;

                let tool_msg = ChatMessage::tool_result(call.id, tool_name, output);
                live_messages.push(tool_msg.clone());
                persisted_turn.push(tool_msg);
            }
        }

        // If the model hit MAX_TOOL_ROUNDS without a final reply, ask once more with tools disabled.
        let final_reply = match final_reply {
            Some(reply) => reply,
            None => {
                progress.state.start_round();
                self.client
                    .chat_completion_streaming(
                        &session.session_id,
                        &live_messages,
                        &[],
                        &mut progress,
                    )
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
`web_search` (current events/facts), `web_fetch` (read URLs friends share), `fetch_discord_history` (scroll further back using `oldest_id`), \
`wordle_stats` (Wordle leaderboard + score grid), and `check_balances` (Solana token balances).\n\
- Images returned by `generate_image` and `wordle_stats` are automatically attached to your Discord message — don't invent fake image URLs, just briefly comment on the result.\n\
- When editing a previously shared or generated image, pass its `img_...` ID in `generate_image.reference_image_ids`.\n\
- Chat lines use `[MM-DD HH:MM] Name: text` (UTC) with a `Users: Name=ID` header; mention users with `<@ID>` when natural."
    )
}

async fn finalize_discord_message(
    twilight_client: &TwilightClient,
    channel_id: Id<ChannelMarker>,
    status_msg_id: Option<Id<MessageMarker>>,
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
        let sent_id = if let Some(msg_id) = status_msg_id {
            twilight_client
                .update_message(channel_id, msg_id)
                .content(Some(""))
                .attachments(&http_attachments)
                .await?
                .model()
                .await?
                .id
        } else {
            twilight_client
                .create_message(channel_id)
                .attachments(&http_attachments)
                .await?
                .model()
                .await?
                .id
        };
        return Ok(Some(sent_id));
    }

    let mut last_id = None;
    for (idx, chunk) in chunks.iter().enumerate() {
        let sent_id = if idx == 0 {
            if let Some(msg_id) = status_msg_id {
                let mut req = twilight_client
                    .update_message(channel_id, msg_id)
                    .content(Some(chunk));
                if !http_attachments.is_empty() {
                    req = req.attachments(&http_attachments);
                }
                req.await?.model().await?.id
            } else {
                let mut req = twilight_client.create_message(channel_id).content(chunk);
                if !http_attachments.is_empty() {
                    req = req.attachments(&http_attachments);
                }
                req.await?.model().await?.id
            }
        } else {
            twilight_client
                .create_message(channel_id)
                .content(chunk)
                .await?
                .model()
                .await?
                .id
        };
        last_id = Some(sent_id);
    }

    Ok(last_id)
}

fn format_tool_label(name: &str, raw_args: &str) -> String {
    let parsed: Option<Value> = serde_json::from_str(raw_args).ok();
    let detail = parsed.as_ref().and_then(|v| {
        ["prompt", "query", "url", "scope"]
            .iter()
            .find_map(|key| v.get(*key).and_then(Value::as_str))
            .map(|s| truncate_chars(s.trim(), 50))
    });
    match detail {
        Some(d) if !d.is_empty() => format!("{name}(\"{d}\")"),
        _ => name.to_string(),
    }
}

fn tail_thought(thought: &str, max_chars: usize) -> String {
    let collapsed = thought
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace(['*', '`', '\n', '\r'], "");
    let char_count = collapsed.chars().count();
    if char_count <= max_chars {
        return collapsed;
    }
    let skip = char_count - max_chars.saturating_sub(3);
    let tail: String = collapsed.chars().skip(skip).collect();
    let clean_tail = tail
        .find(' ')
        .map(|idx| tail[idx + 1..].trim_start())
        .unwrap_or(tail.as_str());
    format!("...{clean_tail}")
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

    #[test]
    fn formats_tool_labels_and_status_display() {
        assert_eq!(
            format_tool_label("web_search", r#"{"query":"seattle weather"}"#),
            "web_search(\"seattle weather\")"
        );
        assert_eq!(format_tool_label("wordle_stats", "{}"), "wordle_stats");

        let mut state = StatusState::default();
        assert_eq!(state.render(), "-# Thinking...");
        state
            .completed_tools
            .push("web_search(\"news\")".to_string());
        state.active_tool = Some("generate_image(\"cat\")".to_string());
        state.current_thought = "Checking *results* and drawing a cat.".to_string();
        let rendered = state.render();
        assert!(rendered.contains("-# ✓ web_search(\"news\")"));
        assert!(rendered.contains("-# ⏳ generate_image(\"cat\")..."));
        assert!(rendered.contains("-# 💭 *Checking results and drawing a cat.*"));
    }
}
