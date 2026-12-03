use anyhow::{anyhow, Context, Result};
use jiff::Timestamp;
use rand::Rng;
use serde::{Deserialize, Serialize};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use super::client::ChatMessage;

pub const DEFAULT_DATA_DIR: &str = "data/agent";
pub const MAX_STORED_MESSAGES: usize = 60;
const MAX_CACHED_IMAGES: usize = 25;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChannelSession {
    pub channel_id: u64,
    pub session_id: String,
    pub last_seen_message_id: Option<u64>,
    pub updated_at_unix: i64,
    pub messages: Vec<ChatMessage>,
}

impl ChannelSession {
    pub fn new(channel_id: u64) -> Self {
        Self {
            channel_id,
            session_id: format!("ch-{channel_id}-{}", random_hex(6)),
            last_seen_message_id: None,
            updated_at_unix: now_unix(),
            messages: Vec::new(),
        }
    }

    pub fn is_stale(&self, max_idle_secs: i64) -> bool {
        self.last_seen_message_id.is_some() && (now_unix() - self.updated_at_unix) > max_idle_secs
    }

    pub fn touch(&mut self) {
        self.updated_at_unix = now_unix();
    }

    /// Prunes oldest messages while ensuring the retained history always starts
    /// on a `user` turn so tool responses are never orphaned.
    pub fn prune(&mut self, max_messages: usize) {
        if self.messages.len() <= max_messages {
            return;
        }
        let target_start = self.messages.len() - max_messages;
        if let Some(offset) = self.messages[target_start..]
            .iter()
            .position(|m| m.role == "user")
        {
            self.messages.drain(0..(target_start + offset));
        } else if let Some(first_user) = self.messages.iter().rposition(|m| m.role == "user") {
            self.messages.drain(0..first_user);
        } else {
            self.messages.clear();
        }
    }
}

#[derive(Debug, Clone)]
pub struct SessionStore {
    data_dir: PathBuf,
}

impl SessionStore {
    pub fn from_env() -> Result<Self> {
        let dir = env::var("AGENT_DATA_DIR")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_DATA_DIR.to_string());
        Self::new(PathBuf::from(dir))
    }

    pub fn new(data_dir: PathBuf) -> Result<Self> {
        let store = Self { data_dir };
        fs::create_dir_all(store.sessions_dir())
            .with_context(|| format!("creating sessions dir {:?}", store.sessions_dir()))?;
        fs::create_dir_all(store.images_dir())
            .with_context(|| format!("creating images dir {:?}", store.images_dir()))?;
        Ok(store)
    }

    fn sessions_dir(&self) -> PathBuf {
        self.data_dir.join("sessions")
    }

    fn images_dir(&self) -> PathBuf {
        self.data_dir.join("images")
    }

    fn session_path(&self, channel_id: u64) -> PathBuf {
        self.sessions_dir().join(format!("{channel_id}.json"))
    }

    pub fn load_session(&self, channel_id: u64) -> ChannelSession {
        let path = self.session_path(channel_id);
        match fs::read_to_string(&path) {
            Ok(raw) => match serde_json::from_str::<ChannelSession>(&raw) {
                Ok(session) => session,
                Err(err) => {
                    log::warn!(
                        "Corrupt session file {:?}, starting fresh session: {err}",
                        path
                    );
                    ChannelSession::new(channel_id)
                }
            },
            Err(_) => ChannelSession::new(channel_id),
        }
    }

    pub fn save_session(&self, session: &ChannelSession) -> Result<()> {
        fs::create_dir_all(self.sessions_dir())?;
        let path = self.session_path(session.channel_id);
        let tmp_path = path.with_extension("json.tmp");
        let serialized = serde_json::to_vec_pretty(session)?;
        fs::write(&tmp_path, serialized)
            .with_context(|| format!("writing temp session file {:?}", tmp_path))?;
        fs::rename(&tmp_path, &path)
            .with_context(|| format!("renaming {:?} to {:?}", tmp_path, path))?;
        Ok(())
    }

    pub fn reset_session(&self, channel_id: u64) -> Result<bool> {
        let path = self.session_path(channel_id);
        if path.exists() {
            fs::remove_file(&path)?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub fn save_image(&self, bytes: &[u8]) -> Result<String> {
        fs::create_dir_all(self.images_dir())?;
        let image_id = format!("img_{}", random_hex(4));
        let path = self.image_path(&image_id)?;
        fs::write(&path, bytes).with_context(|| format!("saving image {:?}", path))?;
        self.prune_old_images();
        Ok(image_id)
    }

    pub fn load_image(&self, image_id: &str) -> Result<Vec<u8>> {
        let path = self.image_path(image_id)?;
        fs::read(&path).with_context(|| format!("loading cached image `{image_id}`"))
    }

    fn image_path(&self, image_id: &str) -> Result<PathBuf> {
        if image_id.is_empty()
            || !image_id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            return Err(anyhow!("Invalid image_id `{image_id}`"));
        }
        Ok(self.images_dir().join(format!("{image_id}.png")))
    }

    fn prune_old_images(&self) {
        let Ok(entries) = fs::read_dir(self.images_dir()) else {
            return;
        };
        let mut files: Vec<(PathBuf, std::time::SystemTime)> = entries
            .flatten()
            .filter_map(|entry| {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("png") {
                    return None;
                }
                let modified = entry.metadata().ok()?.modified().ok()?;
                Some((path, modified))
            })
            .collect();

        if files.len() <= MAX_CACHED_IMAGES {
            return;
        }

        files.sort_by_key(|(_, modified)| *modified);
        let to_remove = files.len() - MAX_CACHED_IMAGES;
        for (path, _) in files.into_iter().take(to_remove) {
            let _ = remove_if_exists(&path);
        }
    }
}

fn remove_if_exists(path: &Path) -> std::io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

fn now_unix() -> i64 {
    Timestamp::now().as_second()
}

fn random_hex(num_bytes: usize) -> String {
    let mut bytes = vec![0u8; num_bytes];
    rand::rng().fill(&mut bytes[..]);
    hex::encode(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::client::{ToolCall, ToolCallFunction};

    #[test]
    fn prunes_at_user_message_boundary() {
        let mut session = ChannelSession::new(42);
        session.messages = vec![
            ChatMessage::user_text("u1"),
            ChatMessage {
                role: "assistant".to_string(),
                content: None,
                reasoning_content: None,
                tool_calls: Some(vec![ToolCall {
                    id: "c1".to_string(),
                    kind: "function".to_string(),
                    function: ToolCallFunction {
                        name: "foo".to_string(),
                        arguments: "{}".to_string(),
                    },
                }]),
                tool_call_id: None,
                name: None,
            },
            ChatMessage::tool_result("c1", "foo", "bar"),
            ChatMessage {
                role: "assistant".to_string(),
                content: Some(crate::agent::client::MessageContent::Text("a1".to_string())),
                reasoning_content: None,
                tool_calls: None,
                tool_call_id: None,
                name: None,
            },
            ChatMessage::user_text("u2"),
            ChatMessage {
                role: "assistant".to_string(),
                content: Some(crate::agent::client::MessageContent::Text("a2".to_string())),
                reasoning_content: None,
                tool_calls: None,
                tool_call_id: None,
                name: None,
            },
        ];

        session.prune(4);
        assert_eq!(session.messages.len(), 2);
        assert_eq!(session.messages[0].role, "user");
        assert_eq!(session.messages[0].text_content(), "u2");
    }

    #[test]
    fn roundtrips_session_and_images() {
        let dir = std::env::temp_dir().join(format!("diffusion_bot_test_{}", random_hex(6)));
        let store = SessionStore::new(dir.clone()).unwrap();

        let mut session = store.load_session(12345);
        session.last_seen_message_id = Some(999);
        session.messages.push(ChatMessage::user_text("hello"));
        store.save_session(&session).unwrap();

        let reloaded = store.load_session(12345);
        assert_eq!(reloaded.last_seen_message_id, Some(999));
        assert_eq!(reloaded.messages.len(), 1);

        let img_id = store.save_image(b"fake-png-bytes").unwrap();
        assert_eq!(store.load_image(&img_id).unwrap(), b"fake-png-bytes");
        assert!(store.load_image("../etc/passwd").is_err());

        assert!(store.reset_session(12345).unwrap());
        assert!(!store.reset_session(12345).unwrap());

        let _ = fs::remove_dir_all(&dir);
    }
}
