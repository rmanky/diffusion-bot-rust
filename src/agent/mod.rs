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
use twilight_model::channel::Message;
use twilight_model::http::attachment::Attachment as HttpAttachment;
use twilight_model::id::marker::{ChannelMarker, MessageMarker};
use twilight_model::id::Id;

use crate::solana::client::SolanaClient;
use crate::solana::storage::WalletDeriver;

use self::client::{ChatMessage, OpenCodeClient, StreamDelta, StreamHandler};
use self::session::{ChannelSession, SessionStore, MAX_STORED_MESSAGES};
use self::tools::{
    author_label, execute_tool, format_message_line, format_user_directory, ingest_attachments,
    tool_definitions, OutgoingAttachment, ToolContext,
};

const MAX_TOOL_ROUNDS: usize = 8;
const INITIAL_CONTEXT_LIMIT: u16 = 20;
const DELTA_CONTEXT_LIMIT: u16 = 30;
const MAX_INLINE_IMAGES: usize = 4;
const STALE_CHANNEL_SECS: i64 = 24 * 60 * 60;
const DISCORD_CHUNK_LIMIT: usize = 1950;
const INITIAL_STATUS_TEXT: &str = "-# Thinking...";
const MAX_STATUS_LINES: usize = 3;
const MAX_THOUGHT_CHARS: usize = 180;
const MIN_PREVIEW_CHARS: usize = 24;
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
}

pub struct AgentServices<'a> {
    pub reqwest_client: &'a ReqwestClient,
    pub twilight_client: &'a TwilightClient,
    pub solana_client: Option<&'a Arc<SolanaClient>>,
    pub wallet_deriver: Option<&'a Arc<WalletDeriver>>,
    pub bot_user_id: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolStatus {
    Preparing,
    Running,
    Done,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ProgressEntry {
    Thought(String),
    Tool { label: String, status: ToolStatus },
}

#[derive(Default)]
struct StatusState {
    entries: Vec<ProgressEntry>,
    draft_text: String,
}

impl StatusState {
    fn start_round(&mut self) {
        self.draft_text.clear();
        self.entries.retain(|entry| {
            !matches!(
                entry,
                ProgressEntry::Tool {
                    status: ToolStatus::Preparing | ToolStatus::Running,
                    ..
                }
            )
        });
    }

    fn push_thought(&mut self, chunk: &str) {
        match self.entries.last_mut() {
            Some(ProgressEntry::Thought(thought)) => thought.push_str(chunk),
            _ => self.entries.push(ProgressEntry::Thought(chunk.to_string())),
        }
    }

    fn push_draft(&mut self, chunk: &str) {
        self.draft_text.push_str(chunk);
    }

    fn on_tool_call_started(&mut self, name: String) {
        self.draft_text.clear();
        match self.entries.last_mut() {
            Some(ProgressEntry::Tool {
                label,
                status: ToolStatus::Preparing,
            }) => {
                *label = name;
            }
            _ => {
                self.entries.push(ProgressEntry::Tool {
                    label: name,
                    status: ToolStatus::Preparing,
                });
            }
        }
    }

    fn on_tool_start(&mut self, label: String) {
        self.draft_text.clear();
        if let Some(ProgressEntry::Tool {
            label: existing,
            status,
        }) = self.entries.iter_mut().find(|entry| {
            matches!(
                entry,
                ProgressEntry::Tool {
                    status: ToolStatus::Preparing,
                    ..
                }
            )
        }) {
            *existing = label;
            *status = ToolStatus::Running;
        } else {
            self.entries.push(ProgressEntry::Tool {
                label,
                status: ToolStatus::Running,
            });
        }
    }

    fn on_tool_finish(&mut self, label: String) {
        if let Some(ProgressEntry::Tool {
            label: existing,
            status,
        }) = self.entries.iter_mut().find(|entry| {
            matches!(
                entry,
                ProgressEntry::Tool {
                    status: ToolStatus::Running,
                    ..
                }
            )
        }) {
            *existing = label;
            *status = ToolStatus::Done;
        } else {
            self.entries.push(ProgressEntry::Tool {
                label,
                status: ToolStatus::Done,
            });
        }
    }

    fn has_pending_tool(&self) -> bool {
        self.entries.iter().any(|entry| {
            matches!(
                entry,
                ProgressEntry::Tool {
                    status: ToolStatus::Preparing | ToolStatus::Running,
                    ..
                }
            )
        })
    }

    fn completed_tool_labels(&self) -> Vec<&str> {
        self.entries
            .iter()
            .filter_map(|entry| match entry {
                ProgressEntry::Tool {
                    label,
                    status: ToolStatus::Done,
                } => Some(label.as_str()),
                _ => None,
            })
            .collect()
    }

    fn render(&self) -> String {
        let draft = self.draft_text.trim();
        if !self.has_pending_tool() && is_preview_ready(draft) {
            let mut out = truncate_chars(draft, 1750);
            let completed = self.completed_tool_labels();
            if !completed.is_empty() {
                let summary = completed
                    .into_iter()
                    .map(|t| format!("✓ {t}"))
                    .collect::<Vec<_>>()
                    .join(" · ");
                out.push_str(&format!("\n\n-# {summary}"));
            }
            return out;
        }

        let last_idx = self.entries.len().saturating_sub(1);
        let mut lines = Vec::new();
        for (idx, entry) in self.entries.iter().enumerate() {
            match entry {
                ProgressEntry::Thought(raw) => {
                    let thought = tail_thought(raw, MAX_THOUGHT_CHARS);
                    if thought.is_empty() {
                        continue;
                    }
                    let is_trailing = idx == last_idx;
                    if is_trailing && !is_preview_ready(&thought) {
                        continue;
                    }
                    if !is_trailing && !thought.contains(' ') && thought.chars().count() < 10 {
                        continue;
                    }
                    lines.push(format!("-# 💭 *{thought}*"));
                }
                ProgressEntry::Tool { label, status } => match status {
                    ToolStatus::Preparing | ToolStatus::Running => {
                        lines.push(format!("-# ⏳ {label}..."));
                    }
                    ToolStatus::Done => {
                        lines.push(format!("-# ✓ {label}"));
                    }
                },
            }
        }

        if lines.is_empty() {
            INITIAL_STATUS_TEXT.to_string()
        } else {
            let start = lines.len().saturating_sub(MAX_STATUS_LINES);
            lines[start..].join("\n")
        }
    }
}

struct LiveProgress<'a> {
    state: StatusState,
    twilight_client: &'a TwilightClient,
    channel_id: Id<ChannelMarker>,
    message_id: Option<Id<MessageMarker>>,
    last_edit: Instant,
    last_rendered: String,
}

impl<'a> LiveProgress<'a> {
    fn new(
        twilight_client: &'a TwilightClient,
        channel_id: Id<ChannelMarker>,
        message_id: Option<Id<MessageMarker>>,
    ) -> Self {
        Self {
            state: StatusState::default(),
            twilight_client,
            channel_id,
            message_id,
            // Allow the first meaningful update to flush immediately once ready.
            last_edit: Instant::now() - STREAM_EDIT_INTERVAL,
            last_rendered: INITIAL_STATUS_TEXT.to_string(),
        }
    }

    async fn flush_if_due(&mut self, min_interval: Duration) {
        let Some(msg_id) = self.message_id else {
            return;
        };
        if self.last_edit.elapsed() < min_interval {
            return;
        }
        let rendered = self.state.render();
        if rendered == self.last_rendered {
            return;
        }
        if let Err(err) = self
            .twilight_client
            .update_message(self.channel_id, msg_id)
            .content(Some(&rendered))
            .await
        {
            log::debug!("Failed to update live status message: {err}");
        }
        self.last_rendered = rendered;
        self.last_edit = Instant::now();
    }

    async fn on_tool_start(&mut self, label: String) {
        self.state.on_tool_start(label);
        self.flush_if_due(Duration::ZERO).await;
    }

    async fn on_tool_finish(&mut self, label: String) {
        self.state.on_tool_finish(label);
        self.flush_if_due(TOOL_EDIT_INTERVAL).await;
    }
}

#[async_trait]
impl StreamHandler for LiveProgress<'_> {
    async fn on_delta(&mut self, delta: StreamDelta) {
        match delta {
            StreamDelta::Reasoning(chunk) => {
                self.state.push_thought(&chunk);
                self.flush_if_due(STREAM_EDIT_INTERVAL).await;
            }
            StreamDelta::Content(chunk) => {
                self.state.push_draft(&chunk);
                self.flush_if_due(STREAM_EDIT_INTERVAL).await;
            }
            StreamDelta::ToolCallStarted { name } => {
                self.state.on_tool_call_started(name);
                self.flush_if_due(STREAM_EDIT_INTERVAL).await;
            }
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

    pub fn should_respond_to_message(
        &self,
        message: &Message,
        bot_user_id: u64,
        mentioned_bot_role_id: Option<u64>,
    ) -> bool {
        if message.author.bot || message.author.id.get() == bot_user_id {
            return false;
        }
        message.guild_id.is_none()
            || mentioned_bot_role_id.is_some()
            || message.mentions.iter().any(|u| u.id.get() == bot_user_id)
            || message
                .referenced_message
                .as_deref()
                .is_some_and(|r| r.author.id.get() == bot_user_id)
    }

    pub async fn handle_message_event(
        &self,
        message: &Message,
        mentioned_bot_role_id: Option<u64>,
        services: &AgentServices<'_>,
    ) {
        if !self.should_respond_to_message(message, services.bot_user_id, mentioned_bot_role_id) {
            return;
        }

        let channel_id = message.channel_id;
        let lock = self.channel_lock(channel_id.get()).await;
        let _guard = lock.lock().await;

        let status_msg_id = match services
            .twilight_client
            .create_message(channel_id)
            .content(INITIAL_STATUS_TEXT)
            .await
        {
            Ok(resp) => resp.model().await.ok().map(|m| m.id),
            Err(err) => {
                log::warn!("Failed to send initial status message: {err}");
                None
            }
        };

        let outcome = self
            .process_discord_message(message, mentioned_bot_role_id, services, status_msg_id)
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
        mentioned_bot_role_id: Option<u64>,
        services: &AgentServices<'_>,
        status_msg_id: Option<Id<MessageMarker>>,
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
        let cleaned_trigger = strip_bot_mention(
            &trigger.content,
            services.bot_user_id,
            mentioned_bot_role_id,
        );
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
                status_msg_id,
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

    async fn run_turn_loop(
        &self,
        session: &mut ChannelSession,
        user_msg: ChatMessage,
        channel_id: Id<ChannelMarker>,
        invoking_user_id: Option<u64>,
        services: &AgentServices<'_>,
        status_msg_id: Option<Id<MessageMarker>>,
    ) -> Result<AgentTurnResult> {
        let tools = tool_definitions();
        let mut tool_ctx = ToolContext {
            channel_id,
            invoking_user_id,
            reqwest_client: services.reqwest_client,
            twilight_client: services.twilight_client,
            solana_client: services.solana_client,
            wallet_deriver: services.wallet_deriver,
            store: &self.store,
            outgoing_attachments: Vec::new(),
            pending_vision_images: Vec::new(),
        };

        let mut live_messages = Vec::with_capacity(session.messages.len() + 4);
        live_messages.push(ChatMessage::system(system_prompt(services.bot_user_id)));
        live_messages.extend(session.messages.iter().cloned());
        live_messages.push(user_msg.clone());

        let mut persisted_turn = vec![user_msg.compacted_for_storage()];
        let mut progress = LiveProgress::new(services.twilight_client, channel_id, status_msg_id);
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

                progress.on_tool_start(label.clone()).await;
                let output =
                    execute_tool(&mut tool_ctx, &tool_name, &call.function.arguments).await;
                progress.on_tool_finish(label).await;

                let tool_msg = ChatMessage::tool_result(call.id, tool_name, output);
                live_messages.push(tool_msg.clone());
                persisted_turn.push(tool_msg);
            }

            if !tool_ctx.pending_vision_images.is_empty() {
                let (labels, data_urls): (Vec<String>, Vec<String>) =
                    tool_ctx.pending_vision_images.drain(..).unzip();
                let vision_msg = ChatMessage::user_multimodal(
                    format!(
                        "[Tool images attached for inspection: {}]",
                        labels.join(", ")
                    ),
                    data_urls,
                );
                live_messages.push(vision_msg.clone());
                persisted_turn.push(vision_msg.compacted_for_storage());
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
        })
    }
}

fn system_prompt(bot_user_id: u64) -> String {
    let now = Timestamp::now();
    let today = match now.in_tz("America/Los_Angeles") {
        Ok(zoned) => zoned.strftime("%A, %Y-%m-%d %I:%M %p %Z").to_string(),
        Err(_) => now.strftime("%A, %Y-%m-%d %H:%M UTC").to_string(),
    };
    format!(
        "You're a friendly, chill bot hanging out in a small private Discord server with friends. \
Your Discord user ID is {bot_user_id}. Current time: {today}.\n\n\
Style:\n\
- Be genuinely friendly, easygoing, and down-to-earth. Never talk down to people, lecture them, or act smug, aloof, or superior.\n\
- Write in casual, natural spoken English. Lowercase is fine when it feels natural, just keep normal punctuation where it makes sense (like question marks on questions) and write complete sentences.\n\
- Match length to the topic: short and relaxed for casual chat, fuller when explaining something real.\n\
- Avoid AI writing tics: no em-dashes (—), no 'you didn't X, you Y' / 'not X, Y' contrasts, no semicolons, no bolded punchlines, no markdown tables unless asked, and no trailing sign-off emojis.\n\
- Never ping people with `<@ID>`, and don't address the person you're replying to by name unless needed to clarify who you mean.\n\
- Reply with plain message text only; never prefix your reply with a timestamp or username.\n\n\
Tools & format:\n\
- Available tools: `generate_image` (create or edit images using `reference_image_ids` from `[image id=...]` tags), \
`get_user_avatar` (fetch and visually inspect a user's Discord avatar, returning an `image_id` you can also pass to `generate_image`), \
`web_search` (current events/facts), `web_fetch` (read shared URLs), `fetch_discord_history` (scroll further back using `oldest_id`), \
`wordle_stats` (Wordle leaderboard + score grid), and `check_balances` (Solana token balances).\n\
- Images from `generate_image` and `wordle_stats` attach automatically; keep your reply brief and don't narrate the prompt or add fake attachment text.\n\
- Chat lines use `[MM-DD HH:MM] Name: text` (Pacific time) with a `Users: Name=ID` header (IDs are only for tool arguments)."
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
        ["prompt", "query", "url", "user_id", "scope"]
            .iter()
            .find_map(|key| v.get(*key).and_then(Value::as_str))
            .map(|s| truncate_chars(s.trim(), 50))
    });
    match detail {
        Some(d) if !d.is_empty() => format!("{name}(\"{d}\")"),
        _ => name.to_string(),
    }
}

fn is_preview_ready(text: &str) -> bool {
    text.chars().count() >= MIN_PREVIEW_CHARS
}

fn tail_thought(thought: &str, max_chars: usize) -> String {
    let sanitized = thought.replace(['*', '`'], "");
    let collapsed = sanitized.split_whitespace().collect::<Vec<_>>().join(" ");
    let char_count = collapsed.chars().count();
    if char_count <= max_chars {
        return collapsed;
    }
    let skip = char_count - max_chars.saturating_sub(3);
    let tail: String = collapsed.chars().skip(skip).collect();
    let clean_tail = tail
        .find(' ')
        .map(|idx| tail[idx + 1..].trim_start())
        .filter(|s| !s.is_empty() && s.chars().count() >= max_chars / 2)
        .unwrap_or(tail.as_str());
    format!("...{clean_tail}")
}

fn strip_bot_mention(
    content: &str,
    bot_user_id: u64,
    mentioned_bot_role_id: Option<u64>,
) -> String {
    let plain = format!("<@{bot_user_id}>");
    let nick = format!("<@!{bot_user_id}>");
    let mut cleaned = content.replace(&plain, "").replace(&nick, "");
    if let Some(role_id) = mentioned_bot_role_id {
        cleaned = cleaned.replace(&format!("<@&{role_id}>"), "");
    }
    cleaned.trim().to_string()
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
            strip_bot_mention("<@12345> hello there", 12345, None),
            "hello there"
        );
        assert_eq!(
            strip_bot_mention("<@!12345> draw a cat", 12345, None),
            "draw a cat"
        );
        assert_eq!(
            strip_bot_mention("<@&99999> am I safe?", 12345, Some(99999)),
            "am I safe?"
        );
    }

    #[test]
    fn truncates_by_character_count() {
        assert_eq!(truncate_chars("hello", 5), "hello");
        assert_eq!(truncate_chars("hello world", 8), "hello...");
        assert_eq!(truncate_chars("🎉🎉🎉🎉🎉", 4), "🎉...");
    }

    #[test]
    fn formats_tool_labels_and_chronological_status_display() {
        assert_eq!(
            format_tool_label("web_search", r#"{"query":"seattle weather"}"#),
            "web_search(\"seattle weather\")"
        );
        assert_eq!(format_tool_label("wordle_stats", "{}"), "wordle_stats");

        let mut state = StatusState::default();
        assert_eq!(state.render(), INITIAL_STATUS_TEXT);

        // First token / short thought should not flash just the emoji and first word.
        state.push_thought("Okay");
        assert_eq!(state.render(), INITIAL_STATUS_TEXT);

        // Once enough thought accumulates, it renders cleanly without stray markdown.
        state.push_thought(", checking *results* and drawing a cat.");
        assert_eq!(
            state.render(),
            "-# 💭 *Okay, checking results and drawing a cat.*"
        );

        // Tool calls appear below the thinking that led to them.
        state.on_tool_call_started("web_search".to_string());
        assert_eq!(
            state.render(),
            "-# 💭 *Okay, checking results and drawing a cat.*\n-# ⏳ web_search..."
        );

        state.on_tool_start("web_search(\"news\")".to_string());
        assert_eq!(
            state.render(),
            "-# 💭 *Okay, checking results and drawing a cat.*\n-# ⏳ web_search(\"news\")..."
        );

        state.on_tool_finish("web_search(\"news\")".to_string());
        state.on_tool_start("generate_image(\"cat\")".to_string());
        assert_eq!(
            state.render(),
            concat!(
                "-# 💭 *Okay, checking results and drawing a cat.*\n",
                "-# ✓ web_search(\"news\")\n",
                "-# ⏳ generate_image(\"cat\")..."
            )
        );

        // Completing the second tool and starting a new round's thought keeps only the last 3 items
        // in chronological order (tool -> tool -> thinking), waiting until the new thought is ready.
        state.on_tool_finish("generate_image(\"cat\")".to_string());
        state.start_round();
        state.push_thought("Nice");
        assert_eq!(
            state.render(),
            concat!(
                "-# 💭 *Okay, checking results and drawing a cat.*\n",
                "-# ✓ web_search(\"news\")\n",
                "-# ✓ generate_image(\"cat\")"
            )
        );

        state.push_thought(", now I have everything needed to reply.");
        assert_eq!(
            state.render(),
            concat!(
                "-# ✓ web_search(\"news\")\n",
                "-# ✓ generate_image(\"cat\")\n",
                "-# 💭 *Nice, now I have everything needed to reply.*"
            )
        );

        // Short draft text does not overwrite the timeline until enough content is streamed.
        state.push_draft("Here");
        assert_eq!(
            state.render(),
            concat!(
                "-# ✓ web_search(\"news\")\n",
                "-# ✓ generate_image(\"cat\")\n",
                "-# 💭 *Nice, now I have everything needed to reply.*"
            )
        );

        state.push_draft(" is the cat picture along with the news!");
        assert_eq!(
            state.render(),
            "Here is the cat picture along with the news!\n\n-# ✓ web_search(\"news\") · ✓ generate_image(\"cat\")"
        );
    }

    #[test]
    fn tail_thought_strips_markdown_cleanly_without_broken_italics() {
        assert_eq!(tail_thought("hello * ", 180), "hello");
        assert_eq!(tail_thought("foo `bar` **baz**", 180), "foo bar baz");

        let long_url = format!("{} ok", "a".repeat(200));
        let tailed = tail_thought(&long_url, 40);
        assert!(tailed.starts_with("..."));
        assert!(tailed.chars().count() >= 30);
    }
}
