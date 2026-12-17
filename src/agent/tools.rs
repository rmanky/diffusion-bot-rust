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
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::io::Cursor;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};
use twilight_http::Client as TwilightClient;
use twilight_model::channel::{Attachment as ChannelAttachment, Message};
use twilight_model::id::Id;
use twilight_model::user::User;

use crate::commands::{balance, stats};
use crate::solana::client::SolanaClient;
use crate::solana::storage::WalletDeriver;
use crate::utils::google_ai::{self, GoogleAiError, GOOGLE_API_FREE_KEY, GOOGLE_API_PAID_KEY};

use super::client::ToolDefinition;

const WEB_FETCH_TIMEOUT: Duration = Duration::from_secs(15);
const WEB_FETCH_MAX_BYTES: usize = 2 * 1024 * 1024;
const WEB_FETCH_MAX_CHARS: usize = 12_000;
const SANDBOX_BWRAP_PATH: &str = "/usr/bin/bwrap";
const SANDBOX_DEFAULT_TIMEOUT_MS: u64 = 30_000;
const SANDBOX_MIN_TIMEOUT_MS: u64 = 1_000;
const SANDBOX_MAX_TIMEOUT_MS: u64 = 120_000;
const SANDBOX_MAX_COMMAND_CHARS: usize = 32_000;
const SANDBOX_MAX_OUTPUT_BYTES: usize = 16_000;
const SANDBOX_BWRAP_ARGS: &str = "
    --unshare-all --share-net --unshare-user --disable-userns --die-with-parent
    --new-session --clearenv --cap-drop ALL --ro-bind /usr /usr
    --symlink usr/bin /bin --symlink usr/sbin /sbin --symlink usr/lib /lib --symlink usr/lib64 /lib64
    --ro-bind-try /etc/alternatives /etc/alternatives --ro-bind-try /etc/ssl/certs /etc/ssl/certs
    --ro-bind-try /etc/ssl/openssl.cnf /etc/ssl/openssl.cnf --ro-bind-try /etc/ca-certificates /etc/ca-certificates
    --ro-bind-try /etc/ca-certificates.conf /etc/ca-certificates.conf --ro-bind-try /etc/resolv.conf /etc/resolv.conf
    --ro-bind-try /etc/hosts /etc/hosts --ro-bind-try /etc/nsswitch.conf /etc/nsswitch.conf
    --ro-bind-try /etc/passwd /etc/passwd --ro-bind-try /etc/group /etc/group
    --ro-bind-try /etc/localtime /etc/localtime --ro-bind-try /etc/ld.so.cache /etc/ld.so.cache
    --proc /proc --dev /dev
";
const SANDBOX_BWRAP_TAIL: &str = "
    --remount-ro / --chdir /workspace
    --setenv PATH /usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
    --setenv HOME /workspace --setenv TMPDIR /tmp --setenv LANG C.UTF-8 --setenv TERM dumb
";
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

/// Holds images for the duration of a single message turn only.
#[derive(Default)]
pub struct ImageStore {
    images: HashMap<String, Vec<u8>>,
}

impl ImageStore {
    pub fn save_image(&mut self, bytes: &[u8]) -> String {
        let image_id = format!("img_{}", random_hex(4));
        self.images.insert(image_id.clone(), bytes.to_vec());
        image_id
    }

    pub fn load_image(&self, image_id: &str) -> Result<Vec<u8>> {
        self.images
            .get(image_id)
            .cloned()
            .ok_or_else(|| anyhow!("Image `{image_id}` is no longer available; images only live for the current message"))
    }
}

fn random_hex(num_bytes: usize) -> String {
    use rand::Rng;
    let mut bytes = vec![0u8; num_bytes];
    rand::rng().fill(&mut bytes[..]);
    hex::encode(bytes)
}

pub struct ToolContext<'a> {
    pub invoking_user_id: Option<u64>,
    pub reqwest_client: &'a Client,
    pub twilight_client: &'a TwilightClient,
    pub solana_client: Option<&'a Arc<SolanaClient>>,
    pub wallet_deriver: Option<&'a Arc<WalletDeriver>>,
    pub images: &'a mut ImageStore,
    pub outgoing_attachments: Vec<OutgoingAttachment>,
    pub pending_vision_images: Vec<(String, String)>,
    pub sandbox_workspace: &'a Path,
}

/// Per-reply sandbox workspace shared by all `sandbox_exec` calls in one turn.
pub struct SandboxWorkspace {
    path: PathBuf,
}

impl SandboxWorkspace {
    pub fn create() -> Result<Self> {
        let path = std::env::temp_dir().join(format!("sandbox-{}", random_hex(12)));
        std::fs::create_dir(&path).context("creating sandbox workspace")?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))?;
        Ok(Self { path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

fn make_writable(path: &Path) {
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
    if let Ok(entries) = std::fs::read_dir(path) {
        for entry in entries.flatten() {
            if entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false) {
                make_writable(&entry.path());
            }
        }
    }
}

impl Drop for SandboxWorkspace {
    fn drop(&mut self) {
        make_writable(&self.path);
        if let Err(err) = std::fs::remove_dir_all(&self.path) {
            if self.path.exists() {
                log::warn!(
                    "Failed to remove sandbox workspace {}: {err}",
                    self.path.display()
                );
            }
        }
    }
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
            "sandbox_exec",
            "Run a shell command (bash -c) in an isolated Linux sandbox with external network access. The sandbox has bash, python3, curl, git, jq, yt-dlp, and deno installed, but cannot see the bot's files, environment secrets, or other processes. Its working directory /workspace (also mounted at /tmp) persists across sandbox_exec calls within this reply and is deleted when the reply finishes, so you can download a file in one call and process it in the next. Returns JSON with exit_code, signal, timed_out, stdout, stderr, and truncation flags.",
            json!({
                "type": "object",
                "properties": {
                    "command": {
                        "type": "string",
                        "description": "Shell command to execute in the sandbox."
                    },
                    "timeout_ms": {
                        "type": "integer",
                        "minimum": SANDBOX_MIN_TIMEOUT_MS,
                        "maximum": SANDBOX_MAX_TIMEOUT_MS,
                        "description": "Optional timeout in milliseconds (default 30000, max 120000)."
                    }
                },
                "required": ["command"]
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
        "web_search" => tool_web_search(ctx, raw_args).await,
        "web_fetch" => tool_web_fetch(ctx, raw_args).await,
        "sandbox_exec" => tool_sandbox_exec(ctx, raw_args).await,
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

/// Downloads an image URL, resizes it to at most 1024x1024 PNG, keeps it in the
/// current turn's image store, and returns `(image_id, data_url)`.
pub async fn download_and_store_image(
    http: &Client,
    images: &mut ImageStore,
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

    let image_id = images.save_image(&png_bytes);
    let data_url = format!(
        "data:image/png;base64,{}",
        general_purpose::STANDARD.encode(&png_bytes)
    );
    Ok((image_id, data_url))
}

/// Downloads image attachments into the current turn's image store, returning
/// formatted inline notes and up to `max_inline` base64 data URLs for vision.
pub async fn ingest_attachments(
    attachments: &[ChannelAttachment],
    http: &Client,
    images: &mut ImageStore,
    max_inline: usize,
) -> (Vec<String>, Vec<String>) {
    let mut notes = Vec::new();
    let mut data_urls = Vec::new();

    for att in attachments {
        if is_image_attachment(att.content_type.as_deref(), &att.filename) {
            match download_and_store_image(http, images, &att.url).await {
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
        let bytes = ctx.images.load_image(image_id)?;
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

    let image_id = ctx.images.save_image(&png_bytes);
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

#[derive(Deserialize)]
struct SandboxExecArgs {
    command: String,
    timeout_ms: Option<u64>,
}

async fn tool_sandbox_exec(ctx: &mut ToolContext<'_>, raw_args: &str) -> Result<String> {
    let args: SandboxExecArgs =
        serde_json::from_str(raw_args).context("parsing sandbox_exec arguments")?;
    let command = args.command.trim();
    if command.is_empty() {
        anyhow::bail!("command must not be empty");
    }
    if command.chars().count() > SANDBOX_MAX_COMMAND_CHARS {
        anyhow::bail!("command is too long (max {SANDBOX_MAX_COMMAND_CHARS} characters)");
    }
    let timeout_ms = args
        .timeout_ms
        .unwrap_or(SANDBOX_DEFAULT_TIMEOUT_MS)
        .clamp(SANDBOX_MIN_TIMEOUT_MS, SANDBOX_MAX_TIMEOUT_MS);
    run_sandboxed_command(
        command,
        Duration::from_millis(timeout_ms),
        ctx.sandbox_workspace,
    )
    .await
}

fn sandbox_bwrap_args(workspace: &Path) -> Vec<OsString> {
    let ws = workspace.as_os_str().to_owned();
    let mut args = SANDBOX_BWRAP_ARGS
        .split_whitespace()
        .map(OsString::from)
        .collect::<Vec<_>>();
    for dest in ["/workspace", "/tmp"] {
        args.extend(["--bind".into(), ws.clone(), dest.into()]);
    }
    args.extend(SANDBOX_BWRAP_TAIL.split_whitespace().map(OsString::from));
    args
}

fn set_limit(resource: libc::__rlimit_resource_t, limit: u64) -> std::io::Result<()> {
    let limit = limit as libc::rlim_t;
    let rlimit = libc::rlimit {
        rlim_cur: limit,
        rlim_max: limit,
    };
    if unsafe { libc::setrlimit(resource, &rlimit) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

async fn run_sandboxed_command(
    command: &str,
    timeout: Duration,
    workspace: &Path,
) -> Result<String> {
    let mut cmd = tokio::process::Command::new(SANDBOX_BWRAP_PATH);
    cmd.args(sandbox_bwrap_args(workspace))
        .args(["--", "/bin/bash", "-c", command])
        .current_dir("/")
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    cmd.process_group(0);

    let cpu_limit = timeout.as_secs().saturating_add(5).max(1);
    // SAFETY: only async-signal-safe setrlimit calls run in the pre-exec child.
    unsafe {
        cmd.pre_exec(move || {
            set_limit(libc::RLIMIT_CORE, 0)?;
            set_limit(libc::RLIMIT_FSIZE, 128 << 20)?;
            set_limit(libc::RLIMIT_NOFILE, 512)?;
            set_limit(libc::RLIMIT_CPU, cpu_limit)?;
            Ok(())
        });
    }

    let mut child = cmd.spawn().context("spawning bubblewrap sandbox")?;
    let stdout = child.stdout.take().context("capturing sandbox stdout")?;
    let stderr = child.stderr.take().context("capturing sandbox stderr")?;
    let stdout_task = tokio::spawn(read_limited_output(stdout, SANDBOX_MAX_OUTPUT_BYTES));
    let stderr_task = tokio::spawn(read_limited_output(stderr, SANDBOX_MAX_OUTPUT_BYTES));

    let (status, timed_out) = match tokio::time::timeout(timeout, child.wait()).await {
        Ok(result) => (result.context("waiting for sandboxed command")?, false),
        Err(_) => {
            if let Some(pid) = child.id() {
                // SAFETY: negative pid targets the process group created by process_group(0).
                unsafe {
                    libc::kill(-(pid as i32), libc::SIGKILL);
                }
            }
            let _ = child.start_kill();
            let status = tokio::time::timeout(Duration::from_secs(2), child.wait()).await??;
            (status, true)
        }
    };

    let (stdout, stdout_truncated) = stdout_task.await.unwrap_or_default();
    let (stderr, stderr_truncated) = stderr_task.await.unwrap_or_default();
    Ok(json!({
        "exit_code": status.code(),
        "signal": status.signal(),
        "timed_out": timed_out,
        "stdout": String::from_utf8_lossy(&stdout),
        "stderr": String::from_utf8_lossy(&stderr),
        "stdout_truncated": stdout_truncated,
        "stderr_truncated": stderr_truncated
    })
    .to_string())
}

async fn read_limited_output<R: AsyncRead + Unpin>(mut reader: R, limit: usize) -> (Vec<u8>, bool) {
    let (mut output, mut truncated) = (Vec::new(), false);
    let mut buf = [0u8; 8192];
    while let Ok(n) = reader.read(&mut buf).await {
        if n == 0 {
            break;
        }
        let keep = limit.saturating_sub(output.len()).min(n);
        output.extend_from_slice(&buf[..keep]);
        truncated |= keep < n;
    }
    (output, truncated)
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

    let image_id = Some(ctx.images.save_image(&png));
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
        download_and_store_image(ctx.reqwest_client, ctx.images, &avatar_url).await?;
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

    #[test]
    fn sandbox_bwrap_args_lock_down_host() {
        let workspace = Path::new("/tmp/test-sandbox-workspace");
        let args = sandbox_bwrap_args(workspace);
        let joined = args
            .iter()
            .map(|arg| arg.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" ");
        for flag in [
            "--unshare-all",
            "--share-net",
            "--unshare-user",
            "--disable-userns",
            "--clearenv",
            "--cap-drop ALL",
            "--ro-bind /usr /usr",
            "--remount-ro /",
            "--bind /tmp/test-sandbox-workspace /workspace",
            "--bind /tmp/test-sandbox-workspace /tmp",
            "--chdir /workspace",
        ] {
            assert!(joined.contains(flag), "missing {flag}");
        }
        assert!(!joined.contains("--tmpfs"));
        assert!(!args
            .windows(2)
            .any(|pair| pair[0] == "--ro-bind" && pair[1] == "/"));
    }

    #[test]
    fn sandbox_workspace_cleans_up_on_drop() {
        let workspace = SandboxWorkspace::create().unwrap();
        let path = workspace.path().to_path_buf();
        std::fs::write(path.join("file.txt"), "hello").unwrap();
        let locked = path.join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::write(locked.join("x"), "x").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        drop(workspace);
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn caps_sandbox_output() {
        let (out, truncated) = read_limited_output(Cursor::new(vec![b'x'; 100]), 10).await;
        assert_eq!(out.len(), 10);
        assert!(truncated);

        let (out, truncated) = read_limited_output(Cursor::new(b"hello".to_vec()), 10).await;
        assert_eq!(out, b"hello");
        assert!(!truncated);
    }
}
