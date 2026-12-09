use anyhow::{anyhow, Context, Result};
use base64::{engine::general_purpose, Engine as _};
use image::ImageFormat;
use jiff::Timestamp;
use once_cell::sync::Lazy;
use regex::Regex;
use reqwest::Client;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::json;
use std::collections::HashSet;
use std::io::Cursor;
use std::sync::Arc;
use std::time::Duration;
use twilight_http::Client as TwilightClient;
use twilight_model::channel::{Attachment as ChannelAttachment, Message};
use twilight_model::id::marker::ChannelMarker;
use twilight_model::id::Id;
use twilight_model::user::User;

use crate::commands::{balance, stats};
use crate::solana::client::SolanaClient;
use crate::solana::storage::WalletDeriver;
use crate::utils::google_ai::{self, GoogleAiError, GOOGLE_API_FREE_KEY, GOOGLE_API_PAID_KEY};

use super::client::ToolDefinition;
use super::session::SessionStore;

const WEB_FETCH_TIMEOUT: Duration = Duration::from_secs(15);
const WEB_FETCH_MAX_BYTES: usize = 2 * 1024 * 1024;
const WEB_FETCH_MAX_CHARS: usize = 12_000;
const MAX_IMAGE_DIM: u32 = 1024;
const MAX_REFERENCE_IMAGES: usize = 6;
const IMAGE_GEN_MODEL: &str = "gemini-nano-banana-3";

static SCRIPT_STYLE_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?is)<(script|style|noscript|svg)[^>]*>.*?</(script|style|noscript|svg)>").unwrap()
});
static TAG_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?s)<[^>]+>").unwrap());
static WHITESPACE_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"[ \t\r\f\v]+").unwrap());
static MULTI_NEWLINE_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"\n{3,}").unwrap());
static MENTION_ID_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"<@(\d+)>").unwrap());

#[derive(Debug, Clone)]
pub struct OutgoingAttachment {
    pub filename: String,
    pub bytes: Vec<u8>,
}

pub struct ToolContext<'a> {
    pub channel_id: Id<ChannelMarker>,
    pub invoking_user_id: Option<u64>,
    pub reqwest_client: &'a Client,
    pub twilight_client: &'a TwilightClient,
    pub solana_client: Option<&'a Arc<SolanaClient>>,
    pub wallet_deriver: Option<&'a Arc<WalletDeriver>>,
    pub store: &'a SessionStore,
    pub outgoing_attachments: Vec<OutgoingAttachment>,
    pub pending_vision_images: Vec<(String, String)>,
}

pub fn tool_definitions() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition::function(
            "generate_image",
            "Generate a new image from a text prompt, or edit/remix up to 6 existing images referenced by their image_id (from user attachments, avatars, or previously generated images). The generated image is automatically attached to your Discord reply.",
            json!({
                "type": "object",
                "properties": {
                    "prompt": {
                        "type": "string",
                        "description": "Detailed description of the image to generate or the edits to apply."
                    },
                    "aspect_ratio": {
                        "type": "string",
                        "enum": ["1:1", "16:9", "9:16", "4:3", "3:4", "3:2", "2:3", "4:5", "5:4", "21:9", "4:1", "1:4", "8:1", "1:8"],
                        "description": "Optional aspect ratio for the generated image. Omit to auto-infer or preserve the input image's ratio."
                    },
                    "reference_image_ids": {
                        "type": "array",
                        "items": { "type": "string" },
                        "maxItems": MAX_REFERENCE_IMAGES,
                        "description": "Optional list of up to 6 image_ids (e.g. [\"img_1a2b3c4d\"]) to use as input for image editing or remixing."
                    }
                },
                "required": ["prompt"]
            }),
        ),
        ToolDefinition::function(
            "fetch_discord_history",
            "Fetch older messages from the current Discord channel to look further back in conversation history.",
            json!({
                "type": "object",
                "properties": {
                    "before_message_id": {
                        "type": "string",
                        "description": "Optional Discord message ID to fetch messages older than. Omit to fetch the most recent messages."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 50,
                        "description": "Number of messages to fetch (default 20, max 50)."
                    }
                }
            }),
        ),
        ToolDefinition::function(
            "web_search",
            "Search the live web using Google Search for current events, facts, docs, prices, sports scores, etc.",
            json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Search query."
                    }
                },
                "required": ["query"]
            }),
        ),
        ToolDefinition::function(
            "web_fetch",
            "Fetch a web page (http/https URL) and return its readable text content.",
            json!({
                "type": "object",
                "properties": {
                    "url": {
                        "type": "string",
                        "description": "Full http:// or https:// URL to fetch."
                    }
                },
                "required": ["url"]
            }),
        ),
        ToolDefinition::function(
            "wordle_stats",
            "Compute the server's Wordle leaderboard and attach the rendered Wordle score grid image to your reply.",
            json!({
                "type": "object",
                "properties": {
                    "from": {
                        "type": "string",
                        "description": "Optional start date (YYYY-MM-DD)."
                    },
                    "to": {
                        "type": "string",
                        "description": "Optional end date (YYYY-MM-DD)."
                    }
                }
            }),
        ),
        ToolDefinition::function(
            "check_balances",
            "Check Solana token balances for a Discord user or all known users (read-only).",
            json!({
                "type": "object",
                "properties": {
                    "scope": {
                        "type": "string",
                        "enum": ["self", "all"],
                        "description": "Pass \"all\" to check everyone's balances, or \"self\" for the invoking user."
                    },
                    "user_id": {
                        "type": "string",
                        "description": "Optional specific Discord user ID or known username to check."
                    }
                }
            }),
        ),
        ToolDefinition::function(
            "get_user_avatar",
            "Fetch a Discord user's profile avatar so you can visually inspect it and/or pass its returned image_id to generate_image.",
            json!({
                "type": "object",
                "properties": {
                    "user_id": {
                        "type": "string",
                        "description": "Optional Discord user ID (from the Users header) or known username. Defaults to the invoking user."
                    }
                }
            }),
        ),
    ]
}

pub async fn execute_tool(ctx: &mut ToolContext<'_>, name: &str, raw_args: &str) -> String {
    let result = match name {
        "generate_image" => tool_generate_image(ctx, raw_args).await,
        "fetch_discord_history" => tool_fetch_discord_history(ctx, raw_args).await,
        "web_search" => tool_web_search(ctx, raw_args).await,
        "web_fetch" => tool_web_fetch(ctx, raw_args).await,
        "wordle_stats" => tool_wordle_stats(ctx, raw_args).await,
        "check_balances" => tool_check_balances(ctx, raw_args).await,
        "get_user_avatar" => tool_get_user_avatar(ctx, raw_args).await,
        other => Err(anyhow!("Unknown tool `{other}`")),
    };

    match result {
        Ok(output) => output,
        Err(err) => {
            log::warn!("Tool `{name}` failed: {err:#}");
            json!({ "error": format!("{err:#}") }).to_string()
        }
    }
}

/// Downloads an image URL, resizes it to at most 1024x1024 PNG, saves it into
/// `SessionStore`, and returns `(image_id, data_url)` for vision + future edits.
pub async fn download_and_store_image(
    http: &Client,
    store: &SessionStore,
    url: &str,
) -> Result<(String, String)> {
    let bytes = http
        .get(url)
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .context("downloading attachment")?
        .error_for_status()
        .context("attachment download HTTP status")?
        .bytes()
        .await
        .context("reading attachment bytes")?;

    let decoded = image::load_from_memory(&bytes).context("decoding image attachment")?;
    let resized = decoded.thumbnail(MAX_IMAGE_DIM, MAX_IMAGE_DIM);
    let mut png_buf = Cursor::new(Vec::new());
    resized
        .write_to(&mut png_buf, ImageFormat::Png)
        .context("encoding PNG")?;
    let png_bytes = png_buf.into_inner();

    let image_id = store.save_image(&png_bytes)?;
    let data_url = format!(
        "data:image/png;base64,{}",
        general_purpose::STANDARD.encode(&png_bytes)
    );
    Ok((image_id, data_url))
}

/// Downloads image attachments into `SessionStore`, returning formatted inline notes
/// and up to `max_inline` base64 data URLs for multimodal model input.
pub async fn ingest_attachments(
    attachments: &[ChannelAttachment],
    http: &Client,
    store: &SessionStore,
    max_inline: usize,
) -> (Vec<String>, Vec<String>) {
    let mut notes = Vec::new();
    let mut data_urls = Vec::new();

    for att in attachments {
        if is_image_attachment(att.content_type.as_deref(), &att.filename) {
            match download_and_store_image(http, store, &att.url).await {
                Ok((img_id, data_url)) => {
                    notes.push(format!("[image id={img_id} file={}]", att.filename));
                    if data_urls.len() < max_inline {
                        data_urls.push(data_url);
                    }
                }
                Err(err) => {
                    log::warn!(
                        "Failed to download image attachment {}: {err:#}",
                        att.filename
                    );
                    notes.push(format!(
                        "[image file={} (failed to download)]",
                        att.filename
                    ));
                }
            }
        } else {
            notes.push(format!("[attachment {}]", att.filename));
        }
    }

    (notes, data_urls)
}

pub fn author_label(user: &User) -> &str {
    user.global_name
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&user.name)
}

pub fn format_timestamp_pacific(unix_secs: i64) -> String {
    Timestamp::from_second(unix_secs)
        .map(|ts| match ts.in_tz("America/Los_Angeles") {
            Ok(zoned) => zoned.strftime("%m-%d %H:%M").to_string(),
            Err(_) => ts.strftime("%m-%d %H:%M").to_string(),
        })
        .unwrap_or_else(|_| "??-?? ??:??".to_string())
}

pub fn format_message_line(msg: &Message, body: &str, attachment_notes: &[String]) -> String {
    let ts = format_timestamp_pacific(msg.timestamp.as_secs());
    let author = author_label(&msg.author);
    let suffix = if attachment_notes.is_empty() {
        String::new()
    } else if body.trim().is_empty() {
        attachment_notes.join(" ")
    } else {
        format!(" {}", attachment_notes.join(" "))
    };
    format!("[{ts}] {author}: {body}{suffix}")
}

pub fn format_user_directory<'a>(
    users: impl IntoIterator<Item = (u64, &'a str)>,
) -> Option<String> {
    let mut seen = HashSet::new();
    let mut pairs = Vec::new();
    for (id, name) in users {
        if seen.insert(id) {
            pairs.push(format!("{name}={id}"));
        }
    }
    (!pairs.is_empty()).then(|| format!("Users: {}", pairs.join(", ")))
}

fn parse_args_or_default<T: DeserializeOwned + Default>(raw_args: &str, tool: &str) -> Result<T> {
    if raw_args.trim().is_empty() {
        Ok(T::default())
    } else {
        serde_json::from_str(raw_args).with_context(|| format!("parsing {tool} arguments"))
    }
}

#[derive(Deserialize)]
struct GenerateImageArgs {
    prompt: String,
    aspect_ratio: Option<String>,
    #[serde(default)]
    reference_image_ids: Vec<String>,
}

async fn tool_generate_image(ctx: &mut ToolContext<'_>, raw_args: &str) -> Result<String> {
    let args: GenerateImageArgs =
        serde_json::from_str(raw_args).context("parsing generate_image arguments")?;

    let mut parts = Vec::new();
    for image_id in args.reference_image_ids.iter().take(MAX_REFERENCE_IMAGES) {
        let bytes = ctx.store.load_image(image_id)?;
        let encoded = general_purpose::STANDARD.encode(&bytes);
        parts.push(json!({
            "inline_data": {
                "mime_type": "image/png",
                "data": encoded
            }
        }));
    }
    parts.push(json!({ "text": args.prompt }));

    let model = IMAGE_GEN_MODEL;

    let (png_bytes, tier_used) = google_ai::generate_image(
        ctx.reqwest_client,
        model,
        parts,
        args.aspect_ratio.as_deref(),
        &[GOOGLE_API_PAID_KEY, GOOGLE_API_FREE_KEY],
    )
    .await
    .map_err(|e: GoogleAiError| anyhow!(e.message))?;

    let image_id = ctx.store.save_image(&png_bytes)?;
    let filename = format!("{image_id}.png");
    ctx.outgoing_attachments.push(OutgoingAttachment {
        filename: filename.clone(),
        bytes: png_bytes,
    });

    Ok(json!({
        "status": "generated_and_attached",
        "image_id": image_id,
        "filename": filename,
        "model": model,
        "tier": tier_used
    })
    .to_string())
}

#[derive(Deserialize, Default)]
struct FetchHistoryArgs {
    before_message_id: Option<String>,
    limit: Option<u16>,
}

async fn tool_fetch_discord_history(ctx: &mut ToolContext<'_>, raw_args: &str) -> Result<String> {
    let args: FetchHistoryArgs = parse_args_or_default(raw_args, "fetch_discord_history")?;
    let limit = args.limit.unwrap_or(20).clamp(1, 50);

    let mut messages = if let Some(before_str) = args.before_message_id.as_deref() {
        let before_id = before_str
            .trim()
            .parse::<u64>()
            .context("before_message_id must be a numeric Discord ID")?;
        ctx.twilight_client
            .channel_messages(ctx.channel_id)
            .before(Id::new(before_id))
            .limit(limit)
            .await?
            .model()
            .await?
    } else {
        ctx.twilight_client
            .channel_messages(ctx.channel_id)
            .limit(limit)
            .await?
            .model()
            .await?
    };

    messages.sort_by_key(|m| m.id.get());

    if messages.is_empty() {
        return Ok("No older messages found.".to_string());
    }

    let oldest_id = messages[0].id.get();
    let mut out = vec![format!("[History | oldest_id={oldest_id}]")];
    if let Some(dir) = format_user_directory(
        messages
            .iter()
            .map(|m| (m.author.id.get(), author_label(&m.author))),
    ) {
        out.push(dir);
    }

    for msg in &messages {
        let (notes, _) =
            ingest_attachments(&msg.attachments, ctx.reqwest_client, ctx.store, 0).await;
        out.push(format_message_line(msg, &msg.content, &notes));
    }

    Ok(out.join("\n"))
}

#[derive(Deserialize)]
struct WebSearchArgs {
    query: String,
}

async fn tool_web_search(ctx: &mut ToolContext<'_>, raw_args: &str) -> Result<String> {
    let args: WebSearchArgs =
        serde_json::from_str(raw_args).context("parsing web_search arguments")?;
    let (summary, sources) = google_ai::search_web(
        ctx.reqwest_client,
        &args.query,
        &[GOOGLE_API_FREE_KEY, GOOGLE_API_PAID_KEY],
    )
    .await
    .map_err(|e: GoogleAiError| anyhow!(e.message))?;

    Ok(json!({
        "summary": summary,
        "sources": sources
    })
    .to_string())
}

#[derive(Deserialize)]
struct WebFetchArgs {
    url: String,
}

async fn tool_web_fetch(ctx: &mut ToolContext<'_>, raw_args: &str) -> Result<String> {
    let args: WebFetchArgs =
        serde_json::from_str(raw_args).context("parsing web_fetch arguments")?;
    let url = args.url.trim();
    if !url.starts_with("http://") && !url.starts_with("https://") {
        anyhow::bail!("URL must start with http:// or https://");
    }

    let response = ctx
        .reqwest_client
        .get(url)
        .timeout(WEB_FETCH_TIMEOUT)
        .header(
            reqwest::header::USER_AGENT,
            "Mozilla/5.0 (compatible; diffusion-bot-rust/1.0)",
        )
        .send()
        .await
        .context("fetching URL")?;

    let status = response.status();
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();

    if !status.is_success() {
        anyhow::bail!("HTTP error {status} fetching {url}");
    }

    let bytes = response.bytes().await.context("reading response body")?;
    let slice = &bytes[..bytes.len().min(WEB_FETCH_MAX_BYTES)];
    let raw_text = String::from_utf8_lossy(slice);
    let cleaned = if content_type.contains("html") || raw_text.contains("<html") {
        strip_html(&raw_text)
    } else {
        raw_text.into_owned()
    };

    Ok(cleaned.chars().take(WEB_FETCH_MAX_CHARS).collect())
}

#[derive(Deserialize, Default)]
struct WordleStatsArgs {
    from: Option<String>,
    to: Option<String>,
}

async fn tool_wordle_stats(ctx: &mut ToolContext<'_>, raw_args: &str) -> Result<String> {
    let args: WordleStatsArgs = parse_args_or_default(raw_args, "wordle_stats")?;
    let (description, png) = stats::compute_stats(
        ctx.twilight_client,
        args.from.as_deref(),
        args.to.as_deref(),
    )
    .await?;

    let image_id = ctx.store.save_image(&png).ok();
    ctx.outgoing_attachments.push(OutgoingAttachment {
        filename: "wordle-score-grid.png".to_string(),
        bytes: png,
    });

    let resolved_description = replace_mentions_with_names(ctx.twilight_client, &description).await;
    let img_note = match image_id {
        Some(id) => format!(" (score grid image attached as image_id={id})"),
        None => " (score grid image attached)".to_string(),
    };

    Ok(format!(
        "Wordle leaderboard{img_note}:\n{resolved_description}"
    ))
}

#[derive(Deserialize, Default)]
struct CheckBalancesArgs {
    scope: Option<String>,
    user_id: Option<String>,
}

async fn tool_check_balances(ctx: &mut ToolContext<'_>, raw_args: &str) -> Result<String> {
    let args: CheckBalancesArgs = parse_args_or_default(raw_args, "check_balances")?;

    let solana_client = ctx
        .solana_client
        .ok_or_else(|| anyhow!("Solana is not configured"))?;
    let wallet_deriver = ctx
        .wallet_deriver
        .ok_or_else(|| anyhow!("Wallet system is not configured"))?;

    if args.scope.as_deref() == Some("all") {
        let mut lines = Vec::new();
        let treasury_pubkey = solana_client.fee_payer_pubkey();
        let treasury_bal = solana_client
            .get_token_balance(&treasury_pubkey)
            .await
            .unwrap_or(0);
        lines.push(format!(
            "Bot treasury: {} tokens",
            balance::format_balance(treasury_bal)
        ));
        for (discord_id, pubkey) in wallet_deriver.get_all_cached().await {
            let bal = solana_client.get_token_balance(&pubkey).await.unwrap_or(0);
            let name = resolve_user_name(ctx.twilight_client, discord_id).await;
            lines.push(format!("{name}: {} tokens", balance::format_balance(bal)));
        }
        return Ok(lines.join("\n"));
    }

    let target_user_id = resolve_target_user_id(args.user_id.as_deref(), ctx.invoking_user_id)?;

    let pubkey = wallet_deriver.get_pubkey(target_user_id).await;
    let bal = solana_client.get_token_balance(&pubkey).await.unwrap_or(0);
    let name = resolve_user_name(ctx.twilight_client, target_user_id).await;
    Ok(format!(
        "{name} has {} tokens (wallet: {pubkey})",
        balance::format_balance(bal)
    ))
}

#[derive(Deserialize, Default)]
struct GetUserAvatarArgs {
    user_id: Option<String>,
}

async fn tool_get_user_avatar(ctx: &mut ToolContext<'_>, raw_args: &str) -> Result<String> {
    let args: GetUserAvatarArgs = parse_args_or_default(raw_args, "get_user_avatar")?;
    let target_user_id = resolve_target_user_id(args.user_id.as_deref(), ctx.invoking_user_id)?;

    let user = ctx
        .twilight_client
        .user(Id::new(target_user_id))
        .await
        .context("fetching Discord user")?
        .model()
        .await
        .context("decoding Discord user")?;

    let avatar_url = match user.avatar {
        Some(hash) => {
            format!("https://cdn.discordapp.com/avatars/{target_user_id}/{hash}.png?size=512")
        }
        None => {
            let index = (target_user_id >> 22) % 6;
            format!("https://cdn.discordapp.com/embed/avatars/{index}.png")
        }
    };

    let (image_id, data_url) =
        download_and_store_image(ctx.reqwest_client, ctx.store, &avatar_url).await?;
    let display_name = stats::display_name_for_id(target_user_id)
        .map(str::to_string)
        .unwrap_or_else(|| author_label(&user).to_string());

    ctx.pending_vision_images.push((
        format!("Avatar of {display_name} (image_id={image_id})"),
        data_url,
    ));

    Ok(json!({
        "status": "loaded_for_vision",
        "user_id": target_user_id.to_string(),
        "name": display_name,
        "image_id": image_id
    })
    .to_string())
}

fn resolve_target_user_id(raw: Option<&str>, default_user_id: Option<u64>) -> Result<u64> {
    match raw {
        Some(raw) => {
            let trimmed = raw
                .trim()
                .trim_start_matches("<@")
                .trim_start_matches('!')
                .trim_end_matches('>');
            if let Ok(id) = trimmed.parse::<u64>() {
                return Ok(id);
            }
            stats::id_for_name(trimmed).ok_or_else(|| anyhow!("Could not resolve user_id `{raw}`"))
        }
        None => default_user_id.ok_or_else(|| anyhow!("Could not identify invoking user")),
    }
}

async fn resolve_user_name(twilight_client: &TwilightClient, user_id: u64) -> String {
    if let Some(name) = stats::display_name_for_id(user_id) {
        return name.to_string();
    }
    if let Ok(resp) = twilight_client.user(Id::new(user_id)).await {
        if let Ok(user) = resp.model().await {
            return author_label(&user).to_string();
        }
    }
    user_id.to_string()
}

async fn replace_mentions_with_names(twilight_client: &TwilightClient, text: &str) -> String {
    let mut ids: Vec<u64> = MENTION_ID_RE
        .captures_iter(text)
        .filter_map(|cap| cap.get(1)?.as_str().parse::<u64>().ok())
        .collect();
    ids.sort_unstable();
    ids.dedup();

    let mut out = text.to_string();
    for id in ids {
        let name = resolve_user_name(twilight_client, id).await;
        out = out.replace(&format!("<@{id}>"), &name);
    }
    out
}

pub fn is_image_attachment(content_type: Option<&str>, filename: &str) -> bool {
    if content_type.is_some_and(|ct| ct.starts_with("image/")) {
        return true;
    }
    let lower = filename.to_ascii_lowercase();
    [".png", ".jpg", ".jpeg", ".webp", ".gif"]
        .iter()
        .any(|ext| lower.ends_with(ext))
}

fn strip_html(html: &str) -> String {
    let no_scripts = SCRIPT_STYLE_RE.replace_all(html, " ");
    let no_tags = TAG_RE.replace_all(&no_scripts, "\n");
    let decoded = no_tags
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&nbsp;", " ");
    let collapsed_spaces = WHITESPACE_RE.replace_all(&decoded, " ");
    let trimmed_lines: String = collapsed_spaces
        .lines()
        .map(str::trim)
        .collect::<Vec<_>>()
        .join("\n");
    MULTI_NEWLINE_RE
        .replace_all(&trimmed_lines, "\n\n")
        .trim()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_html_cleanly() {
        let html = "<html><head><style>body{color:red}</style><script>alert(1)</script></head><body><h1>Hello &amp; Welcome</h1><p>Test   text</p></body></html>";
        let text = strip_html(html);
        assert!(text.contains("Hello & Welcome"));
        assert!(text.contains("Test text"));
        assert!(!text.contains("alert"));
        assert!(!text.contains("color:red"));
    }

    #[test]
    fn detects_image_attachments() {
        assert!(is_image_attachment(Some("image/png"), "file.bin"));
        assert!(is_image_attachment(None, "photo.WEBP"));
        assert!(!is_image_attachment(Some("text/plain"), "notes.txt"));
    }

    #[test]
    fn formats_user_directory_and_timestamps() {
        let dir = format_user_directory([(1, "Alice"), (2, "Bob"), (1, "Alice")]);
        assert_eq!(dir.as_deref(), Some("Users: Alice=1, Bob=2"));
        assert_eq!(format_user_directory([]), None);
        assert_eq!(format_timestamp_pacific(1_700_000_000), "11-14 14:13");
    }
}
