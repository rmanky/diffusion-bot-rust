pub mod client;
pub mod tools;
pub mod workspace;

use anyhow::Result;
use async_trait::async_trait;
use jiff::Timestamp;
use reqwest::Client as ReqwestClient;
use serde_json::Value;
use std::collections::HashMap;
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
use self::tools::{
    author_label, execute_tool, format_message_line, format_user_directory, tool_definitions,
    OutgoingAttachment, ToolContext,
};
use self::workspace::{ingest_attachments, SandboxWorkspace};

const MAX_TOOL_CALLS: usize = 16;
const MAX_POST_LIMIT_ROUNDS: usize = 2;
const TOOL_LIMIT_ERROR: &str = r#"{"error":"Maximum tool call limit reached for this reply. Do not call any more tools; answer the user now using the information you already have."}"#;
const MAX_INLINE_IMAGES: usize = 4;
const DISCORD_CHUNK_LIMIT: usize = 1950;
const INITIAL_STATUS_TEXT: &str = "-# Thinking...";
const MAX_STATUS_LINES: usize = 3;
const MAX_THOUGHT_CHARS: usize = 180;
const MIN_PREVIEW_CHARS: usize = 24;
const STREAM_EDIT_INTERVAL: Duration = Duration::from_millis(1200);
const TOOL_EDIT_INTERVAL: Duration = Duration::from_millis(400);

pub struct AgentRuntime {
    client: OpenCodeClient,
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
        log::info!("Agent runtime initialized with model `{}`", client.model());
        Ok(Self {
            client,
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

        match self
            .process_discord_message(message, mentioned_bot_role_id, services, status_msg_id)
            .await
        {
            Ok(result) => {
                if let Err(err) = finalize_discord_message(
                    services.twilight_client,
                    channel_id,
                    status_msg_id,
                    &result.text,
                    result.attachments,
                )
                .await
                {
                    log::error!("Failed to send agent reply to Discord: {err:#}");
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

    async fn process_discord_message(
        &self,
        trigger: &Message,
        mentioned_bot_role_id: Option<u64>,
        services: &AgentServices<'_>,
        status_msg_id: Option<Id<MessageMarker>>,
    ) -> Result<AgentTurnResult> {
        let workspace = SandboxWorkspace::create()?;
        let mut image_data_urls: Vec<String> = Vec::new();
        let mut sections: Vec<String> = Vec::new();

        let referenced = trigger.referenced_message.as_deref();
        let participant_users = referenced
            .into_iter()
            .chain(std::iter::once(trigger))
            .map(|m| (m.author.id.get(), author_label(&m.author)));
        if let Some(dir) = format_user_directory(participant_users) {
            sections.push(dir);
        }

        if let Some(referenced) = referenced {
            let (ref_notes, ref_imgs) = ingest_attachments(
                &referenced.attachments,
                services.reqwest_client,
                &workspace,
                MAX_INLINE_IMAGES,
            )
            .await;
            image_data_urls.extend(ref_imgs);
            sections.push(format!(
                "[Replying to]\n{}",
                format_message_line(referenced, &referenced.content, &ref_notes)
            ));
        }

        let remaining_image_slots = MAX_INLINE_IMAGES.saturating_sub(image_data_urls.len());
        let (trigger_notes, trigger_images) = ingest_attachments(
            &trigger.attachments,
            services.reqwest_client,
            &workspace,
            remaining_image_slots,
        )
        .await;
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

        self.run_turn_loop(user_msg, trigger, services, status_msg_id, &workspace)
            .await
    }

    async fn run_turn_loop(
        &self,
        user_msg: ChatMessage,
        trigger: &Message,
        services: &AgentServices<'_>,
        status_msg_id: Option<Id<MessageMarker>>,
        workspace: &SandboxWorkspace,
    ) -> Result<AgentTurnResult> {
        let channel_id = trigger.channel_id;
        let request_id = format!("msg-{}", trigger.id.get());
        let tools = tool_definitions();
        let mut tool_ctx = ToolContext {
            invoking_user_id: Some(trigger.author.id.get()),
            reqwest_client: services.reqwest_client,
            twilight_client: services.twilight_client,
            solana_client: services.solana_client,
            wallet_deriver: services.wallet_deriver,
            outgoing_attachments: Vec::new(),
            pending_vision_images: Vec::new(),
            workspace,
        };

        let mut live_messages = vec![
            ChatMessage::system(system_prompt(services.bot_user_id)),
            user_msg,
        ];
        let mut progress = LiveProgress::new(services.twilight_client, channel_id, status_msg_id);
        let mut tool_calls_executed: usize = 0;
        let mut post_limit_rounds: usize = 0;
        let mut round: usize = 0;
        let mut final_reply = None;

        loop {
            round += 1;
            progress.state.start_round();
            let reply = self
                .client
                .chat_completion_streaming(&request_id, &live_messages, &tools, &mut progress)
                .await?;

            let calls = reply.tool_calls.clone().unwrap_or_default();
            if calls.is_empty() {
                final_reply = Some(reply);
                break;
            }

            let tool_names: Vec<&str> = calls.iter().map(|c| c.function.name.as_str()).collect();
            log::info!(
                "Agent round {} executing {} tool call(s) [{}] in channel {} ({}/{} used)",
                round,
                calls.len(),
                tool_names.join(", "),
                channel_id.get(),
                tool_calls_executed,
                MAX_TOOL_CALLS
            );

            live_messages.push(reply);

            let mut hit_limit_this_round = false;
            for call in calls {
                let tool_name = call.function.name.clone();
                let output = if tool_calls_executed >= MAX_TOOL_CALLS {
                    hit_limit_this_round = true;
                    TOOL_LIMIT_ERROR.to_string()
                } else {
                    tool_calls_executed += 1;
                    let label = format_tool_label(&tool_name, &call.function.arguments);
                    progress.on_tool_start(label.clone()).await;
                    let out =
                        execute_tool(&mut tool_ctx, &tool_name, &call.function.arguments).await;
                    progress.on_tool_finish(label).await;
                    out
                };

                live_messages.push(ChatMessage::tool_result(call.id, tool_name, output));
            }

            if !tool_ctx.pending_vision_images.is_empty() {
                let (labels, data_urls): (Vec<String>, Vec<String>) =
                    tool_ctx.pending_vision_images.drain(..).unzip();
                live_messages.push(ChatMessage::user_multimodal(
                    format!(
                        "[Tool images attached for inspection: {}]",
                        labels.join(", ")
                    ),
                    data_urls,
                ));
            }

            if hit_limit_this_round {
                post_limit_rounds += 1;
                log::warn!(
                    "Agent hit tool call limit ({MAX_TOOL_CALLS}) in channel {} (post-limit round {}/{})",
                    channel_id.get(),
                    post_limit_rounds,
                    MAX_POST_LIMIT_ROUNDS
                );
                if post_limit_rounds > MAX_POST_LIMIT_ROUNDS {
                    break;
                }
            }
        }

        let text = match final_reply {
            Some(reply) => reply.text_content().trim().to_string(),
            None => "I hit my tool-call limit before I could finish. Feel free to ask a follow-up and I'll pick up from there.".to_string(),
        };

        Ok(AgentTurnResult {
            text,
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
- Available tools: `read_file` (read text files, view static images, or inspect animated GIFs as multi-frame contact sheets from `/workspace`; use this to inspect images/GIFs and feel free to use it for text files instead of shelling out), \
`attach_file` (attach any file from `/workspace`, up to 10 MB, to your Discord reply), \
`generate_image` (create or edit images using `reference_image_paths` in `/workspace`), \
`get_user_avatar` (fetch a user's Discord avatar into `/workspace/avatars/` for vision or `generate_image`), \
`web_search` (current events/facts), `web_fetch` (read shared URLs), \
`sandbox_exec` (run shell commands in an isolated Linux sandbox with internet access; bash, python3, curl, git, jq, yt-dlp, and deno are available; its `/workspace` and `/tmp` persist across tool calls during this reply and are cleaned up afterward; the bot's files/secrets are not visible), \
`wordle_stats` (Wordle leaderboard + score grid), and `check_balances` (Solana token balances).\n\
- User attachments are automatically saved in `/workspace/attachments/` (static images and animated GIF contact sheets are also shown inline when possible).\n\
- Images from `generate_image` and `wordle_stats` attach automatically (use `attach_file` for any other file you create in `/workspace`); keep your reply brief and don't narrate image prompts or add fake attachment text.\n\
- You only receive the message that mentioned you and, if it was a reply, the message it replied to. You have no chat history or memory between messages.\n\
- Messages use `[MM-DD HH:MM] Name: text` (Pacific time) with a `Users: Name=ID` header (IDs are only for tool arguments)."
    )
}

async fn finalize_discord_message(
    twilight_client: &TwilightClient,
    channel_id: Id<ChannelMarker>,
    status_msg_id: Option<Id<MessageMarker>>,
    text: &str,
    attachments: Vec<OutgoingAttachment>,
) -> Result<()> {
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
        if let Some(msg_id) = status_msg_id {
            twilight_client
                .update_message(channel_id, msg_id)
                .content(Some(""))
                .attachments(&http_attachments)
                .await?;
        } else {
            twilight_client
                .create_message(channel_id)
                .attachments(&http_attachments)
                .await?;
        }
        return Ok(());
    }

    for (idx, chunk) in chunks.iter().enumerate() {
        if idx == 0 {
            if let Some(msg_id) = status_msg_id {
                let mut req = twilight_client
                    .update_message(channel_id, msg_id)
                    .content(Some(chunk));
                if !http_attachments.is_empty() {
                    req = req.attachments(&http_attachments);
                }
                req.await?;
            } else {
                let mut req = twilight_client.create_message(channel_id).content(chunk);
                if !http_attachments.is_empty() {
                    req = req.attachments(&http_attachments);
                }
                req.await?;
            }
        } else {
            twilight_client
                .create_message(channel_id)
                .content(chunk)
                .await?;
        }
    }

    Ok(())
}

fn format_tool_label(name: &str, raw_args: &str) -> String {
    let parsed: Option<Value> = serde_json::from_str(raw_args).ok();
    let detail = parsed.as_ref().and_then(|v| {
        ["prompt", "query", "url", "path", "command", "user_id", "scope"]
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
        assert_eq!(
            format_tool_label("read_file", r#"{"path":"attachments/meme.gif"}"#),
            "read_file(\"attachments/meme.gif\")"
        );
        assert_eq!(
            format_tool_label("attach_file", r#"{"path":"chart.png"}"#),
            "attach_file(\"chart.png\")"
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
