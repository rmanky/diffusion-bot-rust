use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose, Engine as _};
use image::codecs::gif::GifDecoder;
use image::imageops::overlay;
use image::{AnimationDecoder, DynamicImage, GenericImageView, ImageFormat, Rgba, RgbaImage};
use reqwest::Client;
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{Cursor, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;
use twilight_model::channel::Attachment as ChannelAttachment;

pub const MAX_ATTACHMENT_DOWNLOAD_BYTES: usize = 25 * 1024 * 1024;
pub const MAX_IMAGE_DIM: u32 = 1024;
pub const MAX_READ_IMAGE_BYTES: u64 = 25 * 1024 * 1024;
pub const MAX_READ_TEXT_FILE_BYTES: u64 = 2 * 1024 * 1024;
pub const MAX_READ_TEXT_OUTPUT_BYTES: usize = 16_000;
pub const DEFAULT_READ_TEXT_LINES: usize = 200;
pub const MAX_READ_TEXT_LINES: usize = 500;

const MAX_GIF_SCAN_FRAMES: usize = 600;
const MAX_CONTACT_SHEET_FRAMES: usize = 6;
const CONTACT_SHEET_CELL_MAX_DIM: u32 = 400;
const CONTACT_SHEET_GUTTER: u32 = 4;
const CONTACT_SHEET_BG: Rgba<u8> = Rgba([24, 24, 28, 255]);

/// Per-reply workspace shared by native file tools (`read_file`, `attach_file`, etc.)
/// and all `sandbox_exec` calls in one turn (mounted at `/workspace` and `/tmp`).
pub struct SandboxWorkspace {
    path: PathBuf,
}

impl SandboxWorkspace {
    pub fn create() -> Result<Self> {
        let path = std::env::temp_dir().join(format!("sandbox-{}", random_hex(12)));
        fs::create_dir(&path).context("creating sandbox workspace")?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
        Ok(Self { path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Formats a host path inside this workspace as `/workspace/...`.
    pub fn display_path(&self, host_path: &Path) -> String {
        let root = fs::canonicalize(&self.path).unwrap_or_else(|_| self.path.clone());
        let rel = host_path
            .strip_prefix(&root)
            .or_else(|_| host_path.strip_prefix(&self.path))
            .unwrap_or(host_path);
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        if rel_str.is_empty() {
            "/workspace".to_string()
        } else {
            format!("/workspace/{rel_str}")
        }
    }

    /// Resolves a user/model-supplied workspace path to an existing regular file
    /// strictly inside this workspace (blocking `..` traversal and symlink escapes).
    pub fn resolve_existing_file(&self, raw: &str) -> Result<(PathBuf, String)> {
        let rel = normalize_workspace_relative_path(raw)?;
        let canonical_root =
            fs::canonicalize(&self.path).context("canonicalizing sandbox workspace root")?;
        let candidate = canonical_root.join(&rel);
        let canonical = fs::canonicalize(&candidate)
            .with_context(|| format!("file not found in workspace: `{raw}`"))?;

        if !canonical.starts_with(&canonical_root) {
            bail!("Path `{raw}` points outside /workspace");
        }
        let meta = fs::metadata(&canonical)
            .with_context(|| format!("reading metadata for `{raw}`"))?;
        if !meta.is_file() {
            bail!("Path `{raw}` is not a regular file");
        }

        let display = self.display_path(&canonical);
        Ok((canonical, display))
    }

    /// Saves bytes into `<workspace>/<subdir>/<unique_sanitized_name>`.
    pub fn save_file(
        &self,
        subdir: &str,
        preferred_name: &str,
        bytes: &[u8],
    ) -> Result<(PathBuf, String)> {
        let dir = if subdir.is_empty() {
            self.path.clone()
        } else {
            let d = self.path.join(subdir);
            fs::create_dir_all(&d)
                .with_context(|| format!("creating workspace directory `{subdir}`"))?;
            d
        };

        let safe_name = sanitize_filename(preferred_name);
        let host_path = unique_path_in_dir(&dir, &safe_name);
        fs::write(&host_path, bytes)
            .with_context(|| format!("writing workspace file `{safe_name}`"))?;
        let display = self.display_path(&host_path);
        Ok((host_path, display))
    }
}

fn make_writable(path: &Path) {
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
    if let Ok(entries) = fs::read_dir(path) {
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
        if let Err(err) = fs::remove_dir_all(&self.path) {
            if self.path.exists() {
                log::warn!(
                    "Failed to remove sandbox workspace {}: {err}",
                    self.path.display()
                );
            }
        }
    }
}

pub fn random_hex(num_bytes: usize) -> String {
    use rand::Rng;
    let mut bytes = vec![0u8; num_bytes];
    rand::rng().fill(&mut bytes[..]);
    hex::encode(bytes)
}

pub fn sanitize_filename(raw: &str) -> String {
    let base = Path::new(raw)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("file");

    let mut cleaned = String::with_capacity(base.len());
    for ch in base.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_') {
            cleaned.push(ch);
        } else if !cleaned.ends_with('_') {
            cleaned.push('_');
        }
    }

    let trimmed = cleaned.trim_matches(|c| c == '.' || c == '_');
    if trimmed.is_empty() {
        "file".to_string()
    } else {
        trimmed.chars().take(100).collect()
    }
}

fn unique_path_in_dir(dir: &Path, filename: &str) -> PathBuf {
    let first = dir.join(filename);
    if !first.exists() {
        return first;
    }

    let (stem, ext) = match filename.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() && !e.is_empty() => (s, Some(e)),
        _ => (filename, None),
    };

    for idx in 2..=10_000 {
        let candidate_name = match ext {
            Some(e) => format!("{stem}_{idx}.{e}"),
            None => format!("{stem}_{idx}"),
        };
        let candidate = dir.join(candidate_name);
        if !candidate.exists() {
            return candidate;
        }
    }

    dir.join(format!("{stem}_{}", random_hex(4)))
}

fn normalize_workspace_relative_path(raw: &str) -> Result<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("Path must not be empty");
    }

    let stripped = if let Some(rest) = trimmed.strip_prefix("/workspace/") {
        rest
    } else if trimmed == "/workspace" {
        bail!("Path `/workspace` is a directory, not a file");
    } else if let Some(rest) = trimmed.strip_prefix("/tmp/") {
        rest
    } else if trimmed == "/tmp" {
        bail!("Path `/tmp` is a directory, not a file");
    } else if trimmed.starts_with('/') {
        bail!("Path `{trimmed}` must be relative or inside /workspace");
    } else {
        trimmed
    };

    let mut rel = PathBuf::new();
    for component in Path::new(stripped).components() {
        match component {
            Component::Normal(part) => rel.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!("Path `{trimmed}` cannot escape /workspace");
            }
        }
    }

    if rel.as_os_str().is_empty() {
        bail!("Path `{trimmed}` does not refer to a file");
    }

    Ok(rel)
}

#[derive(Debug, Clone)]
pub enum PreparedVisual {
    StaticImage {
        data_url: String,
        width: u32,
        height: u32,
    },
    AnimatedGifSheet {
        data_url: String,
        total_frames: usize,
        sampled_frames: Vec<usize>,
        cols: usize,
        rows: usize,
    },
}

impl PreparedVisual {
    pub fn data_url(&self) -> &str {
        match self {
            Self::StaticImage { data_url, .. } | Self::AnimatedGifSheet { data_url, .. } => {
                data_url
            }
        }
    }
}

/// Decodes image bytes into a PNG data URL suitable for vision.
/// Multi-frame animated GIFs are automatically sampled into a contact-sheet grid.
pub fn prepare_visual_for_vision(
    bytes: &[u8],
    start_frame: Option<usize>,
    end_frame: Option<usize>,
) -> Result<PreparedVisual> {
    let format = image::guess_format(bytes).context("detecting image format")?;

    if format == ImageFormat::Gif {
        if let Some(sheet) = try_render_gif_contact_sheet(bytes, start_frame, end_frame)? {
            return Ok(sheet);
        }
    }

    let decoded = image::load_from_memory(bytes).context("decoding image")?;
    let (width, height) = decoded.dimensions();
    let data_url = encode_image_png_data_url(&decoded, MAX_IMAGE_DIM)?;
    Ok(PreparedVisual::StaticImage {
        data_url,
        width,
        height,
    })
}

/// Decodes any supported image file into resized PNG bytes (used for image-gen references).
pub fn decode_to_png_bytes(bytes: &[u8], max_dim: u32) -> Result<Vec<u8>> {
    let decoded = image::load_from_memory(bytes).context("decoding image")?;
    let resized = decoded.thumbnail(max_dim, max_dim);
    let mut png_buf = Cursor::new(Vec::new());
    resized
        .write_to(&mut png_buf, ImageFormat::Png)
        .context("encoding PNG")?;
    Ok(png_buf.into_inner())
}

fn encode_image_png_data_url(img: &DynamicImage, max_dim: u32) -> Result<String> {
    let resized = img.thumbnail(max_dim, max_dim);
    let mut png_buf = Cursor::new(Vec::new());
    resized
        .write_to(&mut png_buf, ImageFormat::Png)
        .context("encoding PNG")?;
    Ok(format!(
        "data:image/png;base64,{}",
        general_purpose::STANDARD.encode(png_buf.into_inner())
    ))
}

fn encode_rgba_png_data_url(img: &RgbaImage) -> Result<String> {
    let mut png_buf = Cursor::new(Vec::new());
    DynamicImage::ImageRgba8(img.clone())
        .write_to(&mut png_buf, ImageFormat::Png)
        .context("encoding contact sheet PNG")?;
    Ok(format!(
        "data:image/png;base64,{}",
        general_purpose::STANDARD.encode(png_buf.into_inner())
    ))
}

/// Two-pass GIF frame sampler: pass 1 counts frames in O(1) memory, pass 2 keeps
/// only the sampled keyframes thumbnailed to cell size and stitches them into a grid.
fn try_render_gif_contact_sheet(
    bytes: &[u8],
    start_frame: Option<usize>,
    end_frame: Option<usize>,
) -> Result<Option<PreparedVisual>> {
    let mut total_frames = 0usize;
    {
        let decoder = GifDecoder::new(Cursor::new(bytes)).context("opening GIF decoder")?;
        for frame_res in decoder.into_frames() {
            frame_res.context("decoding GIF frame")?;
            total_frames += 1;
            if total_frames >= MAX_GIF_SCAN_FRAMES {
                break;
            }
        }
    }

    if total_frames <= 1 {
        return Ok(None);
    }

    let range_start = start_frame.unwrap_or(0).min(total_frames - 1);
    let range_end = end_frame
        .unwrap_or(total_frames - 1)
        .clamp(range_start, total_frames - 1);

    let sampled_indices = select_sample_indices(range_start, range_end, MAX_CONTACT_SHEET_FRAMES);
    let target_set: BTreeSet<usize> = sampled_indices.iter().copied().collect();
    let max_needed = *sampled_indices.last().unwrap_or(&0);
    let cell_limit = if sampled_indices.len() == 1 {
        MAX_IMAGE_DIM
    } else {
        CONTACT_SHEET_CELL_MAX_DIM
    };

    let mut thumbs: Vec<RgbaImage> = Vec::with_capacity(sampled_indices.len());
    {
        let decoder = GifDecoder::new(Cursor::new(bytes)).context("re-opening GIF decoder")?;
        for (idx, frame_res) in decoder.into_frames().enumerate() {
            let frame = frame_res.context("decoding sampled GIF frame")?;
            if target_set.contains(&idx) {
                let rgba = frame.into_buffer();
                let thumb = DynamicImage::ImageRgba8(rgba)
                    .thumbnail(cell_limit, cell_limit)
                    .to_rgba8();
                thumbs.push(thumb);
            }
            if idx >= max_needed {
                break;
            }
        }
    }

    if thumbs.is_empty() {
        return Ok(None);
    }

    if thumbs.len() == 1 {
        let img = DynamicImage::ImageRgba8(thumbs.remove(0));
        let (width, height) = img.dimensions();
        let data_url = encode_image_png_data_url(&img, MAX_IMAGE_DIM)?;
        return Ok(Some(PreparedVisual::StaticImage {
            data_url,
            width,
            height,
        }));
    }

    let (cols, rows) = contact_sheet_grid(thumbs.len());
    let cell_w = thumbs.iter().map(|t| t.width()).max().unwrap_or(1);
    let cell_h = thumbs.iter().map(|t| t.height()).max().unwrap_or(1);

    let sheet_w = cols as u32 * cell_w + (cols as u32 + 1) * CONTACT_SHEET_GUTTER;
    let sheet_h = rows as u32 * cell_h + (rows as u32 + 1) * CONTACT_SHEET_GUTTER;

    let mut canvas = RgbaImage::from_pixel(sheet_w, sheet_h, CONTACT_SHEET_BG);
    for (slot, thumb) in thumbs.iter().enumerate() {
        let col = (slot % cols) as u32;
        let row = (slot / cols) as u32;
        let cell_x = CONTACT_SHEET_GUTTER + col * (cell_w + CONTACT_SHEET_GUTTER);
        let cell_y = CONTACT_SHEET_GUTTER + row * (cell_h + CONTACT_SHEET_GUTTER);
        let offset_x = cell_x + (cell_w.saturating_sub(thumb.width())) / 2;
        let offset_y = cell_y + (cell_h.saturating_sub(thumb.height())) / 2;
        overlay(&mut canvas, thumb, i64::from(offset_x), i64::from(offset_y));
    }

    let data_url = encode_rgba_png_data_url(&canvas)?;
    Ok(Some(PreparedVisual::AnimatedGifSheet {
        data_url,
        total_frames,
        sampled_frames: sampled_indices,
        cols,
        rows,
    }))
}

fn select_sample_indices(start: usize, end: usize, max_count: usize) -> Vec<usize> {
    let span = end - start + 1;
    if span <= max_count {
        return (start..=end).collect();
    }
    if max_count <= 1 {
        return vec![start];
    }

    let mut out = Vec::with_capacity(max_count);
    for i in 0..max_count {
        let pos = start + (i * (end - start) + (max_count - 1) / 2) / (max_count - 1);
        if out.last().copied() != Some(pos) {
            out.push(pos);
        }
    }
    out
}

fn contact_sheet_grid(count: usize) -> (usize, usize) {
    match count {
        0 | 1 => (1, 1),
        2 => (2, 1),
        3 | 4 => (2, 2),
        _ => (3, 2),
    }
}

#[derive(Debug)]
pub enum ReadFileOutcome {
    Image {
        display_path: String,
        mime_type: String,
        width: u32,
        height: u32,
        size_bytes: u64,
        data_url: String,
    },
    AnimatedGif {
        display_path: String,
        total_frames: usize,
        sampled_frames: Vec<usize>,
        cols: usize,
        rows: usize,
        size_bytes: u64,
        data_url: String,
    },
    Text {
        display_path: String,
        start_line: usize,
        end_line: usize,
        total_lines: usize,
        truncated: bool,
        size_bytes: u64,
        content: String,
    },
    Binary {
        display_path: String,
        mime_type: String,
        size_bytes: u64,
    },
}

/// Reads any file inside `/workspace`, dispatching by detected content type
/// (images & animated GIFs -> vision, UTF-8 text -> paginated lines, binary -> metadata).
pub fn read_workspace_file(
    workspace: &SandboxWorkspace,
    raw_path: &str,
    offset: Option<usize>,
    limit: Option<usize>,
    start_frame: Option<usize>,
    end_frame: Option<usize>,
) -> Result<ReadFileOutcome> {
    let (host_path, display_path) = workspace.resolve_existing_file(raw_path)?;
    let size_bytes = fs::metadata(&host_path)
        .context("reading file metadata")?
        .len();

    let header = read_prefix(&host_path, 512)?;
    if let Ok(img_fmt) = image::guess_format(&header) {
        if size_bytes > MAX_READ_IMAGE_BYTES {
            bail!(
                "Image `{display_path}` is too large ({}) to inspect (max {})",
                format_byte_size(size_bytes),
                format_byte_size(MAX_READ_IMAGE_BYTES)
            );
        }
        let bytes = fs::read(&host_path).context("reading image file")?;
        return match prepare_visual_for_vision(&bytes, start_frame, end_frame)? {
            PreparedVisual::StaticImage {
                data_url,
                width,
                height,
            } => Ok(ReadFileOutcome::Image {
                display_path,
                mime_type: image_format_mime(img_fmt).to_string(),
                width,
                height,
                size_bytes,
                data_url,
            }),
            PreparedVisual::AnimatedGifSheet {
                data_url,
                total_frames,
                sampled_frames,
                cols,
                rows,
            } => Ok(ReadFileOutcome::AnimatedGif {
                display_path,
                total_frames,
                sampled_frames,
                cols,
                rows,
                size_bytes,
                data_url,
            }),
        };
    }

    if is_likely_text(&header) && size_bytes <= MAX_READ_TEXT_FILE_BYTES {
        let bytes = fs::read(&host_path).context("reading text file")?;
        if !bytes.contains(&0) {
            if let Ok(text) = String::from_utf8(bytes) {
                return Ok(paginate_text_file(
                    display_path,
                    &text,
                    size_bytes,
                    offset,
                    limit,
                ));
            }
        }
    }

    let mime_type = guess_non_image_mime(&host_path, &header).to_string();
    Ok(ReadFileOutcome::Binary {
        display_path,
        mime_type,
        size_bytes,
    })
}

fn paginate_text_file(
    display_path: String,
    text: &str,
    size_bytes: u64,
    offset: Option<usize>,
    limit: Option<usize>,
) -> ReadFileOutcome {
    let lines: Vec<&str> = text.lines().collect();
    let total_lines = lines.len();
    let start_line = offset.unwrap_or(1).max(1);
    let max_lines = limit
        .unwrap_or(DEFAULT_READ_TEXT_LINES)
        .clamp(1, MAX_READ_TEXT_LINES);

    if total_lines == 0 || start_line > total_lines {
        return ReadFileOutcome::Text {
            display_path,
            start_line,
            end_line: start_line.saturating_sub(1),
            total_lines,
            truncated: false,
            size_bytes,
            content: String::new(),
        };
    }

    let mut content = String::new();
    let mut end_line = start_line - 1;
    let mut truncated = false;

    for (rel_idx, line) in lines
        .iter()
        .skip(start_line - 1)
        .take(max_lines)
        .enumerate()
    {
        let sep_len = usize::from(!content.is_empty());
        if content.len() + sep_len + line.len() > MAX_READ_TEXT_OUTPUT_BYTES {
            if content.is_empty() {
                let take_bytes = floor_char_boundary(line, MAX_READ_TEXT_OUTPUT_BYTES);
                content.push_str(&line[..take_bytes]);
                end_line = start_line + rel_idx;
            }
            truncated = true;
            break;
        }
        if sep_len > 0 {
            content.push('\n');
        }
        content.push_str(line);
        end_line = start_line + rel_idx;
    }

    if end_line < total_lines {
        truncated = true;
    }

    ReadFileOutcome::Text {
        display_path,
        start_line,
        end_line,
        total_lines,
        truncated,
        size_bytes,
        content,
    }
}

fn floor_char_boundary(s: &str, max_bytes: usize) -> usize {
    if max_bytes >= s.len() {
        return s.len();
    }
    let mut idx = max_bytes;
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn read_prefix(path: &Path, max_len: usize) -> Result<Vec<u8>> {
    let mut file = File::open(path).context("opening file")?;
    let mut buf = vec![0u8; max_len];
    let n = file.read(&mut buf).context("reading file header")?;
    buf.truncate(n);
    Ok(buf)
}

fn is_likely_text(sample: &[u8]) -> bool {
    if sample.is_empty() {
        return true;
    }
    if sample.contains(&0) {
        return false;
    }
    match std::str::from_utf8(sample) {
        Ok(_) => true,
        // Allow an incomplete multi-byte UTF-8 sequence at the very end of the 512-byte slice.
        Err(err) => err.error_len().is_none(),
    }
}

fn image_format_mime(fmt: ImageFormat) -> &'static str {
    match fmt {
        ImageFormat::Png => "image/png",
        ImageFormat::Jpeg => "image/jpeg",
        ImageFormat::Gif => "image/gif",
        ImageFormat::WebP => "image/webp",
        ImageFormat::Bmp => "image/bmp",
        ImageFormat::Tiff => "image/tiff",
        _ => "image/unknown",
    }
}

fn guess_non_image_mime(path: &Path, header: &[u8]) -> &'static str {
    if header.starts_with(b"%PDF-") {
        return "application/pdf";
    }
    if header.starts_with(b"PK\x03\x04") {
        return "application/zip";
    }
    if header.len() >= 8 && &header[4..8] == b"ftyp" {
        return "video/mp4";
    }
    if header.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        return "video/webm";
    }
    if header.starts_with(b"OggS") {
        return "audio/ogg";
    }
    if header.starts_with(b"ID3") || (header.len() >= 2 && header[0] == 0xFF && (header[1] & 0xE0) == 0xE0) {
        return "audio/mpeg";
    }
    if header.starts_with(b"RIFF") && header.len() >= 12 && &header[8..12] == b"WAVE" {
        return "audio/wav";
    }

    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("mp4" | "m4v") => "video/mp4",
        Some("webm") => "video/webm",
        Some("mov") => "video/quicktime",
        Some("mp3") => "audio/mpeg",
        Some("wav") => "audio/wav",
        Some("ogg" | "opus") => "audio/ogg",
        Some("pdf") => "application/pdf",
        Some("zip") => "application/zip",
        Some("gz") => "application/gzip",
        _ => "application/octet-stream",
    }
}

pub fn format_byte_size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

pub async fn download_bytes_limited(http: &Client, url: &str, max_bytes: usize) -> Result<Vec<u8>> {
    let mut response = http
        .get(url)
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .context("downloading attachment")?
        .error_for_status()
        .context("attachment download HTTP status")?;

    if let Some(len) = response.content_length() {
        if len as usize > max_bytes {
            bail!(
                "file is too large ({}, max {})",
                format_byte_size(len),
                format_byte_size(max_bytes as u64)
            );
        }
    }

    let mut out = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .context("reading attachment chunk")?
    {
        if out.len() + chunk.len() > max_bytes {
            bail!(
                "file exceeds max download size ({})",
                format_byte_size(max_bytes as u64)
            );
        }
        out.extend_from_slice(&chunk);
    }

    Ok(out)
}

/// Downloads Discord attachments into `/workspace/attachments/`, returning inline notes
/// and up to `max_inline` base64 PNG data URLs (with animated GIFs rendered as contact sheets).
pub async fn ingest_attachments(
    attachments: &[ChannelAttachment],
    http: &Client,
    workspace: &SandboxWorkspace,
    max_inline: usize,
) -> (Vec<String>, Vec<String>) {
    let mut notes = Vec::new();
    let mut data_urls = Vec::new();

    for att in attachments {
        if att.size as usize > MAX_ATTACHMENT_DOWNLOAD_BYTES {
            notes.push(format!(
                "[file {} (not downloaded: {} exceeds {} limit)]",
                att.filename,
                format_byte_size(att.size),
                format_byte_size(MAX_ATTACHMENT_DOWNLOAD_BYTES as u64)
            ));
            continue;
        }

        let bytes = match download_bytes_limited(http, &att.url, MAX_ATTACHMENT_DOWNLOAD_BYTES).await
        {
            Ok(bytes) => bytes,
            Err(err) => {
                log::warn!("Failed to download attachment {}: {err:#}", att.filename);
                notes.push(format!("[file {} (failed to download)]", att.filename));
                continue;
            }
        };

        let saved_path = match workspace.save_file("attachments", &att.filename, &bytes) {
            Ok((_, display_path)) => display_path,
            Err(err) => {
                log::warn!("Failed to save attachment {}: {err:#}", att.filename);
                notes.push(format!("[file {} (failed to save)]", att.filename));
                continue;
            }
        };

        let looks_like_image = image::guess_format(&bytes).is_ok()
            || is_image_attachment(att.content_type.as_deref(), &att.filename);

        if looks_like_image {
            if data_urls.len() < max_inline {
                match prepare_visual_for_vision(&bytes, None, None) {
                    Ok(PreparedVisual::StaticImage { data_url, .. }) => {
                        data_urls.push(data_url);
                        notes.push(format!("[image {saved_path}]"));
                    }
                    Ok(PreparedVisual::AnimatedGifSheet {
                        data_url,
                        total_frames,
                        sampled_frames,
                        cols,
                        rows,
                    }) => {
                        data_urls.push(data_url);
                        notes.push(format!(
                            "[animated gif {saved_path} ({}/{} frames shown as {}x{} contact sheet left-to-right, top-to-bottom)]",
                            sampled_frames.len(),
                            total_frames,
                            cols,
                            rows
                        ));
                    }
                    Err(err) => {
                        log::warn!("Failed to decode image attachment {}: {err:#}", att.filename);
                        notes.push(format!(
                            "[file {saved_path} ({}, {})]",
                            att.content_type.as_deref().unwrap_or("image"),
                            format_byte_size(bytes.len() as u64)
                        ));
                    }
                }
            } else {
                notes.push(format!(
                    "[image {saved_path} (not inlined; use read_file to inspect)]"
                ));
            }
        } else {
            let ct = att
                .content_type
                .as_deref()
                .unwrap_or("application/octet-stream");
            notes.push(format!(
                "[file {saved_path} ({ct}, {})]",
                format_byte_size(bytes.len() as u64)
            ));
        }
    }

    (notes, data_urls)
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

#[cfg(test)]
mod tests {
    use super::*;
    use image::codecs::gif::{GifEncoder, Repeat};
    use image::{Delay, Frame};

    fn make_test_gif(colors: &[Rgba<u8>]) -> Vec<u8> {
        let mut buf = Vec::new();
        {
            let mut encoder = GifEncoder::new(&mut buf);
            encoder.set_repeat(Repeat::Infinite).unwrap();
            for &color in colors {
                let img = RgbaImage::from_pixel(16, 16, color);
                let frame = Frame::from_parts(img, 0, 0, Delay::from_numer_denom_ms(100, 1));
                encoder.encode_frame(frame).unwrap();
            }
        }
        buf
    }

    #[test]
    fn workspace_cleans_up_on_drop() {
        let workspace = SandboxWorkspace::create().unwrap();
        let path = workspace.path().to_path_buf();
        fs::write(path.join("file.txt"), "hello").unwrap();
        let locked = path.join("locked");
        fs::create_dir(&locked).unwrap();
        fs::write(locked.join("x"), "x").unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        drop(workspace);
        assert!(!path.exists());
    }

    #[test]
    fn resolves_workspace_paths_and_blocks_escapes() {
        let ws = SandboxWorkspace::create().unwrap();
        let (saved, display) = ws.save_file("attachments", "hello.txt", b"hi").unwrap();
        assert_eq!(display, "/workspace/attachments/hello.txt");

        let (resolved_rel, _) = ws.resolve_existing_file("attachments/hello.txt").unwrap();
        let (resolved_abs, _) = ws
            .resolve_existing_file("/workspace/attachments/hello.txt")
            .unwrap();
        let (resolved_tmp, _) = ws
            .resolve_existing_file("/tmp/attachments/hello.txt")
            .unwrap();
        assert_eq!(resolved_rel, fs::canonicalize(&saved).unwrap());
        assert_eq!(resolved_abs, resolved_rel);
        assert_eq!(resolved_tmp, resolved_rel);

        assert!(ws.resolve_existing_file("/etc/passwd").is_err());
        assert!(ws.resolve_existing_file("../etc/passwd").is_err());
        assert!(ws.resolve_existing_file("/workspace/../etc/passwd").is_err());

        // Symlink escape attempt
        #[cfg(unix)]
        {
            let link = ws.path().join("escape.txt");
            std::os::unix::fs::symlink("/etc/passwd", &link).unwrap();
            assert!(ws.resolve_existing_file("escape.txt").is_err());
        }
    }

    #[test]
    fn sanitizes_and_deduplicates_saved_filenames() {
        let ws = SandboxWorkspace::create().unwrap();
        let (_, d1) = ws.save_file("attachments", "../../bad name?.png", b"a").unwrap();
        let (_, d2) = ws.save_file("attachments", "../../bad name?.png", b"b").unwrap();
        assert_eq!(d1, "/workspace/attachments/bad_name_.png");
        assert_eq!(d2, "/workspace/attachments/bad_name__2.png");
    }

    #[test]
    fn renders_animated_gif_as_contact_sheet_and_static_gif_as_image() {
        let static_gif = make_test_gif(&[Rgba([255, 0, 0, 255])]);
        let prepared = prepare_visual_for_vision(&static_gif, None, None).unwrap();
        assert!(matches!(prepared, PreparedVisual::StaticImage { .. }));

        let animated_gif = make_test_gif(&[
            Rgba([255, 0, 0, 255]),
            Rgba([0, 255, 0, 255]),
            Rgba([0, 0, 255, 255]),
            Rgba([255, 255, 0, 255]),
            Rgba([255, 0, 255, 255]),
            Rgba([0, 255, 255, 255]),
            Rgba([128, 128, 128, 255]),
            Rgba([255, 255, 255, 255]),
        ]);
        let prepared = prepare_visual_for_vision(&animated_gif, None, None).unwrap();
        match prepared {
            PreparedVisual::AnimatedGifSheet {
                total_frames,
                sampled_frames,
                cols,
                rows,
                data_url,
            } => {
                assert_eq!(total_frames, 8);
                assert_eq!(sampled_frames.len(), 6);
                assert_eq!(sampled_frames[0], 0);
                assert_eq!(*sampled_frames.last().unwrap(), 7);
                assert_eq!((cols, rows), (3, 2));
                assert!(data_url.starts_with("data:image/png;base64,"));
            }
            other => panic!("expected AnimatedGifSheet, got {other:?}"),
        }
    }

    #[test]
    fn read_workspace_file_handles_text_image_gif_and_binary() {
        let ws = SandboxWorkspace::create().unwrap();

        // Text pagination
        let text_body = (1..=10)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        ws.save_file("", "notes.txt", text_body.as_bytes()).unwrap();
        match read_workspace_file(&ws, "notes.txt", Some(3), Some(4), None, None).unwrap() {
            ReadFileOutcome::Text {
                start_line,
                end_line,
                total_lines,
                truncated,
                content,
                ..
            } => {
                assert_eq!(start_line, 3);
                assert_eq!(end_line, 6);
                assert_eq!(total_lines, 10);
                assert!(truncated);
                assert_eq!(content, "line 3\nline 4\nline 5\nline 6");
            }
            other => panic!("expected Text, got {other:?}"),
        }

        // Animated GIF
        let gif = make_test_gif(&[
            Rgba([255, 0, 0, 255]),
            Rgba([0, 255, 0, 255]),
            Rgba([0, 0, 255, 255]),
            Rgba([255, 255, 0, 255]),
        ]);
        ws.save_file("attachments", "anim.gif", &gif).unwrap();
        match read_workspace_file(&ws, "/workspace/attachments/anim.gif", None, None, Some(1), Some(2)).unwrap() {
            ReadFileOutcome::AnimatedGif {
                total_frames,
                sampled_frames,
                cols,
                rows,
                ..
            } => {
                assert_eq!(total_frames, 4);
                assert_eq!(sampled_frames, vec![1, 2]);
                assert_eq!((cols, rows), (2, 1));
            }
            other => panic!("expected AnimatedGif, got {other:?}"),
        }

        // Binary
        ws.save_file("", "blob.bin", &[0x00, 0x01, 0x02, 0xFF]).unwrap();
        match read_workspace_file(&ws, "blob.bin", None, None, None, None).unwrap() {
            ReadFileOutcome::Binary { mime_type, size_bytes, .. } => {
                assert_eq!(mime_type, "application/octet-stream");
                assert_eq!(size_bytes, 4);
            }
            other => panic!("expected Binary, got {other:?}"),
        }
    }

    #[test]
    fn detects_image_attachments() {
        assert!(is_image_attachment(Some("image/png"), "file.bin"));
        assert!(is_image_attachment(None, "photo.WEBP"));
        assert!(!is_image_attachment(Some("text/plain"), "notes.txt"));
    }
}
