use anyhow::{anyhow, bail, Context, Result};
use base64::{engine::general_purpose, Engine as _};
use jiff::Timestamp;
use once_cell::sync::Lazy;
use regex::Regex;
use reqwest::Client;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::json;
use std::collections::HashSet;
use std::ffi::OsString;
use std::fs;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};
use twilight_http::Client as TwilightClient;
use twilight_model::channel::Message;
use twilight_model::id::Id;
use twilight_model::user::User;

use crate::commands::{balance, stats};
use crate::solana::client::SolanaClient;
use crate::solana::storage::WalletDeriver;
use crate::utils::google_ai::{self, GoogleAiError, GOOGLE_API_FREE_KEY, GOOGLE_API_PAID_KEY};

use super::client::ToolDefinition;
use super::workspace::{
    decode_to_png_bytes, download_bytes_limited, format_byte_size, prepare_visual_for_vision,
    random_hex, read_workspace_file, sanitize_filename, ReadFileOutcome, SandboxWorkspace,
    DEFAULT_READ_TEXT_LINES, MAX_IMAGE_DIM, MAX_READ_TEXT_LINES,
};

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
const MAX_REFERENCE_IMAGES: usize = 6;
const MAX_AVATAR_DOWNLOAD_BYTES: usize = 10 * 1024 * 1024;
const MAX_OUTGOING_ATTACHMENTS: usize = 10;
const MAX_OUTGOING_ATTACHMENT_BYTES: u64 = 10 * 1024 * 1024;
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
    pub invoking_user_id: Option<u64>,
    pub reqwest_client: &'a Client,
    pub twilight_client: &'a TwilightClient,
    pub solana_client: Option<&'a Arc<SolanaClient>>,
    pub wallet_deriver: Option<&'a Arc<WalletDeriver>>,
    pub outgoing_attachments: Vec<OutgoingAttachment>,
    pub pending_vision_images: Vec<(String, String)>,
    pub workspace: &'a SandboxWorkspace,
}

pub fn tool_definitions() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition::function(
            "read_file",
            "Read a file from `/workspace` without invoking the shell sandbox. Supports UTF-8 text files (with optional line pagination), static images (loaded directly into vision), and animated GIFs (automatically rendered as a multi-frame contact sheet into vision, with optional frame range zoom). For unsupported binary types, returns file metadata.",
            json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Path to the file inside `/workspace` (e.g. `attachments/meme.gif`, `/workspace/notes.txt`, `chart.png`)."
                    },
                    "offset": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional 1-based starting line number for text files (default 1)."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_READ_TEXT_LINES,
                        "description": format!("Optional maximum number of lines to return for text files (default {DEFAULT_READ_TEXT_LINES}, max {MAX_READ_TEXT_LINES}).")
                    },
                    "start_frame": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Optional 0-based start frame index when inspecting an animated GIF."
                    },
                    "end_frame": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Optional 0-based inclusive end frame index when inspecting an animated GIF."
                    }
                },
                "required": ["path"]
            }),
        ),
        ToolDefinition::function(
            "attach_file",
            "Attach a file from `/workspace` (up to 10 MB) to your Discord reply, such as a chart, edited image, script output, or downloaded file.",
            json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Path to the file inside `/workspace` to attach."
                    },
                    "filename": {
                        "type": "string",
                        "description": "Optional override for the filename shown in Discord."
                    }
                },
                "required": ["path"]
            }),
        ),
        ToolDefinition::function(
            "generate_image",
            "Generate a new image from a text prompt, or edit/remix up to 6 existing images referenced by their `/workspace` file paths (e.g. from user attachments, avatars, or previously generated images). The generated image is saved in `/workspace/generated/` and automatically attached to your Discord reply.",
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
                    "reference_image_paths": {
                        "type": "array",
                        "items": { "type": "string" },
                        "maxItems": MAX_REFERENCE_IMAGES,
                        "description": "Optional list of up to 6 image paths inside `/workspace` (e.g. [\"/workspace/attachments/photo.png\"]) to use as input for image editing or remixing."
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
            "Run a shell command (bash -c) in an isolated Linux sandbox with external network access. The sandbox has bash, python3, curl, git, jq, yt-dlp, and deno installed, but cannot see the bot's files, environment secrets, or other processes. Its working directory `/workspace` (also mounted at `/tmp`) holds downloaded user attachments in `/workspace/attachments/` and persists across tool calls during this reply, then is cleaned up afterward. Returns JSON with exit_code, signal, timed_out, stdout, stderr, and truncation flags.",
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
            "Fetch a Discord user's profile avatar into `/workspace/avatars/` so you can visually inspect it and/or pass its path to `generate_image`.",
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
        "read_file" => tool_read_file(ctx, raw_args),
        "attach_file" => tool_attach_file(ctx, raw_args),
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
struct ReadFileArgs {
    path: String,
    offset: Option<usize>,
    limit: Option<usize>,
    start_frame: Option<usize>,
    end_frame: Option<usize>,
}

fn tool_read_file(ctx: &mut ToolContext<'_>, raw_args: &str) -> Result<String> {
    let args: ReadFileArgs =
        serde_json::from_str(raw_args).context("parsing read_file arguments")?;

    match read_workspace_file(
        ctx.workspace,
        &args.path,
        args.offset,
        args.limit,
        args.start_frame,
        args.end_frame,
    )? {
        ReadFileOutcome::Image {
            display_path,
            mime_type,
            width,
            height,
            size_bytes,
            data_url,
        } => {
            ctx.pending_vision_images
                .push((display_path.clone(), data_url));
            Ok(json!({
                "type": "image",
                "status": "loaded_for_vision",
                "path": display_path,
                "mime_type": mime_type,
                "width": width,
                "height": height,
                "size_bytes": size_bytes
            })
            .to_string())
        }
        ReadFileOutcome::AnimatedGif {
            display_path,
            total_frames,
            sampled_frames,
            cols,
            rows,
            size_bytes,
            data_url,
        } => {
            let label = format!(
                "{display_path} ({cols}x{rows} contact sheet of frames {:?} out of {total_frames}, left-to-right, top-to-bottom)",
                sampled_frames
            );
            ctx.pending_vision_images.push((label, data_url));
            Ok(json!({
                "type": "animated_gif",
                "status": "loaded_for_vision",
                "path": display_path,
                "total_frames": total_frames,
                "sampled_frames": sampled_frames,
                "layout": format!("{cols}x{rows} left-to-right, top-to-bottom"),
                "size_bytes": size_bytes
            })
            .to_string())
        }
        ReadFileOutcome::Text {
            display_path,
            start_line,
            end_line,
            total_lines,
            truncated,
            size_bytes,
            content,
        } => Ok(json!({
            "type": "text",
            "path": display_path,
            "start_line": start_line,
            "end_line": end_line,
            "total_lines": total_lines,
            "truncated": truncated,
            "size_bytes": size_bytes,
            "content": content
        })
        .to_string()),
        ReadFileOutcome::Binary {
            display_path,
            mime_type,
            size_bytes,
        } => Ok(json!({
            "type": "binary",
            "path": display_path,
            "mime_type": mime_type,
            "size_bytes": size_bytes,
            "note": "Binary file format is not directly readable by read_file; use sandbox_exec to inspect it if needed."
        })
        .to_string()),
    }
}

#[derive(Deserialize)]
struct AttachFileArgs {
    path: String,
    filename: Option<String>,
}

fn tool_attach_file(ctx: &mut ToolContext<'_>, raw_args: &str) -> Result<String> {
    let args: AttachFileArgs =
        serde_json::from_str(raw_args).context("parsing attach_file arguments")?;

    if ctx.outgoing_attachments.len() >= MAX_OUTGOING_ATTACHMENTS {
        bail!("Cannot attach more than {MAX_OUTGOING_ATTACHMENTS} files per Discord reply");
    }

    let (host_path, display_path) = ctx.workspace.resolve_existing_file(&args.path)?;
    let size_bytes = fs::metadata(&host_path)
        .context("reading file metadata")?
        .len();
    if size_bytes > MAX_OUTGOING_ATTACHMENT_BYTES {
        bail!(
            "File `{display_path}` is too large ({}) to attach to Discord (max {})",
            format_byte_size(size_bytes),
            format_byte_size(MAX_OUTGOING_ATTACHMENT_BYTES)
        );
    }

    let bytes = fs::read(&host_path).context("reading file to attach")?;
    let default_name = host_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("attachment");
    let filename = sanitize_filename(args.filename.as_deref().unwrap_or(default_name));

    ctx.outgoing_attachments.push(OutgoingAttachment {
        filename: filename.clone(),
        bytes,
    });

    Ok(json!({
        "status": "attached",
        "path": display_path,
        "filename": filename,
        "size_bytes": size_bytes
    })
    .to_string())
}

#[derive(Deserialize)]
struct GenerateImageArgs {
    prompt: String,
    aspect_ratio: Option<String>,
    #[serde(default)]
    reference_image_paths: Vec<String>,
}

async fn tool_generate_image(ctx: &mut ToolContext<'_>, raw_args: &str) -> Result<String> {
    let args: GenerateImageArgs =
        serde_json::from_str(raw_args).context("parsing generate_image arguments")?;

    let mut parts = Vec::new();
    for raw_path in args.reference_image_paths.iter().take(MAX_REFERENCE_IMAGES) {
        let (host_path, _) = ctx.workspace.resolve_existing_file(raw_path)?;
        let raw_bytes = fs::read(&host_path)
            .with_context(|| format!("reading reference image `{raw_path}`"))?;
        let png_bytes = decode_to_png_bytes(&raw_bytes, MAX_IMAGE_DIM)
            .with_context(|| format!("decoding reference image `{raw_path}`"))?;
        let encoded = general_purpose::STANDARD.encode(&png_bytes);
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

    let preferred_name = format!("gen_{}.png", random_hex(4));
    let (host_path, display_path) =
        ctx.workspace
            .save_file("generated", &preferred_name, &png_bytes)?;
    let filename = host_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(&preferred_name)
        .to_string();

    ctx.outgoing_attachments.push(OutgoingAttachment {
        filename: filename.clone(),
        bytes: png_bytes,
    });

    Ok(json!({
        "status": "generated_and_attached",
        "path": display_path,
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
        bail!("URL must start with http:// or https://");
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
        bail!("HTTP error {status} fetching {url}");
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
        bail!("command must not be empty");
    }
    if command.chars().count() > SANDBOX_MAX_COMMAND_CHARS {
        bail!("command is too long (max {SANDBOX_MAX_COMMAND_CHARS} characters)");
    }
    let timeout_ms = args
        .timeout_ms
        .unwrap_or(SANDBOX_DEFAULT_TIMEOUT_MS)
        .clamp(SANDBOX_MIN_TIMEOUT_MS, SANDBOX_MAX_TIMEOUT_MS);
    run_sandboxed_command(
        command,
        Duration::from_millis(timeout_ms),
        ctx.workspace.path(),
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

    let (_, display_path) = ctx
        .workspace
        .save_file("", "wordle-score-grid.png", &png)?;
    ctx.outgoing_attachments.push(OutgoingAttachment {
        filename: "wordle-score-grid.png".to_string(),
        bytes: png,
    });

    let resolved_description = replace_mentions_with_names(ctx.twilight_client, &description).await;
    Ok(format!(
        "Wordle leaderboard (score grid image attached and saved at {display_path}):\n{resolved_description}"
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

    let raw_bytes =
        download_bytes_limited(ctx.reqwest_client, &avatar_url, MAX_AVATAR_DOWNLOAD_BYTES).await?;
    let png_bytes = decode_to_png_bytes(&raw_bytes, MAX_IMAGE_DIM)?;
    let visual = prepare_visual_for_vision(&png_bytes, None, None)?;

    let display_name = stats::display_name_for_id(target_user_id)
        .map(str::to_string)
        .unwrap_or_else(|| author_label(&user).to_string());

    let preferred_name = format!("{display_name}.png");
    let (_, display_path) = ctx
        .workspace
        .save_file("avatars", &preferred_name, &png_bytes)?;

    ctx.pending_vision_images.push((
        format!("Avatar of {display_name} ({display_path})"),
        visual.data_url().to_string(),
    ));

    Ok(json!({
        "status": "loaded_for_vision",
        "user_id": target_user_id.to_string(),
        "name": display_name,
        "path": display_path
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

    fn test_ctx<'a>(
        reqwest_client: &'a Client,
        twilight_client: &'a TwilightClient,
        workspace: &'a SandboxWorkspace,
    ) -> ToolContext<'a> {
        ToolContext {
            invoking_user_id: None,
            reqwest_client,
            twilight_client,
            solana_client: None,
            wallet_deriver: None,
            outgoing_attachments: Vec::new(),
            pending_vision_images: Vec::new(),
            workspace,
        }
    }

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

    #[tokio::test]
    async fn caps_sandbox_output() {
        let (out, truncated) = read_limited_output(std::io::Cursor::new(vec![b'x'; 100]), 10).await;
        assert_eq!(out.len(), 10);
        assert!(truncated);

        let (out, truncated) = read_limited_output(std::io::Cursor::new(b"hello".to_vec()), 10).await;
        assert_eq!(out, b"hello");
        assert!(!truncated);
    }

    #[tokio::test]
    async fn read_file_and_attach_file_work_against_workspace() {
        let reqwest_client = Client::new();
        let twilight_client = TwilightClient::new("dummy".to_string());
        let workspace = SandboxWorkspace::create().unwrap();
        let mut ctx = test_ctx(&reqwest_client, &twilight_client, &workspace);

        workspace
            .save_file("attachments", "hello.txt", b"first\nsecond\nthird")
            .unwrap();

        let out = tool_read_file(
            &mut ctx,
            r#"{"path":"attachments/hello.txt","offset":2,"limit":2}"#,
        )
        .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["type"], "text");
        assert_eq!(parsed["content"], "second\nthird");
        assert_eq!(parsed["truncated"], false);

        // Create a tiny PNG and verify read_file loads it into pending_vision_images
        let mut png_bytes = Vec::new();
        image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            4,
            4,
            image::Rgba([0, 128, 255, 255]),
        ))
        .write_to(&mut std::io::Cursor::new(&mut png_bytes), image::ImageFormat::Png)
        .unwrap();
        workspace.save_file("", "plot.png", &png_bytes).unwrap();

        let img_out = tool_read_file(&mut ctx, r#"{"path":"/workspace/plot.png"}"#).unwrap();
        let img_parsed: serde_json::Value = serde_json::from_str(&img_out).unwrap();
        assert_eq!(img_parsed["type"], "image");
        assert_eq!(img_parsed["status"], "loaded_for_vision");
        assert_eq!(ctx.pending_vision_images.len(), 1);

        // Attach the plot to Discord
        let att_out =
            tool_attach_file(&mut ctx, r#"{"path":"plot.png","filename":"my_chart.png"}"#).unwrap();
        let att_parsed: serde_json::Value = serde_json::from_str(&att_out).unwrap();
        assert_eq!(att_parsed["status"], "attached");
        assert_eq!(att_parsed["filename"], "my_chart.png");
        assert_eq!(ctx.outgoing_attachments.len(), 1);
        assert_eq!(ctx.outgoing_attachments[0].filename, "my_chart.png");
        assert_eq!(ctx.outgoing_attachments[0].bytes, png_bytes);

        // Escapes and missing files fail cleanly
        assert!(tool_read_file(&mut ctx, r#"{"path":"/etc/passwd"}"#).is_err());
        assert!(tool_attach_file(&mut ctx, r#"{"path":"../Cargo.toml"}"#).is_err());
        assert!(tool_attach_file(&mut ctx, r#"{"path":"missing.png"}"#).is_err());
    }
}
