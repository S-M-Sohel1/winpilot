//! GUI settings in `%APPDATA%\winpilot\gui.toml`. API keys are not stored here (see secrets.rs).

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// OpenAI-compatible chat API, e.g. https://openrouter.ai/api/v1
    pub llm_base_url: String,
    /// Model name at that API, as the provider spells it. Must support tool calling.
    pub llm_model: String,
    /// The model accepts images, so screenshots are sent to it.
    pub vision: bool,
    /// OpenAI-compatible speech-to-text API, e.g. https://api.groq.com/openai/v1
    pub stt_base_url: String,
    pub stt_model: String,
    /// Hold this key to talk: "right ctrl", "right alt", "f8" ...
    pub hotkey: String,
    /// Most tool calls per task.
    pub max_steps: u32,
    /// Swap the bar for a small status bubble while a task runs.
    pub bubble: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            llm_base_url: "https://openrouter.ai/api/v1".into(),
            llm_model: String::new(),
            vision: true,
            stt_base_url: "https://api.groq.com/openai/v1".into(),
            stt_model: "whisper-large-v3-turbo".into(),
            hotkey: "right ctrl".into(),
            max_steps: 25,
            bubble: true,
        }
    }
}

fn path() -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(|p| PathBuf::from(p).join("winpilot").join("gui.toml"))
}

impl Settings {
    pub fn load() -> Self {
        path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|t| toml::from_str(&t).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) -> Result<()> {
        let p = path().context("no APPDATA folder")?;
        if let Some(dir) = p.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&p, toml::to_string_pretty(self)?).with_context(|| format!("writing {}", p.display()))
    }
}
