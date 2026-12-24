//! User settings, read from `%APPDATA%\winpilot\config.toml`.

use serde::Deserialize;
use std::path::PathBuf;

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Process names winpilot must never read or control, e.g. `["keepass", "mybank.exe"]`.
    pub blocked_apps: Vec<String>,
    /// Pressing a control whose name has a word starting with one of these asks the user first.
    pub confirm_words: Vec<String>,
    /// Ask the user before typing into a password field.
    pub confirm_password_fields: bool,
    /// Append every action to `%LOCALAPPDATA%\winpilot\actions.log`.
    pub log_actions: bool,
    /// Most controls `read_window` lists by default.
    pub max_read_items: usize,
    /// Pause after each typed character, in milliseconds. Some apps (Windows 11 Notepad) drop
    /// characters that arrive faster. Env var `WINPILOT_TYPE_DELAY_MS` overrides it.
    pub type_delay_ms: u64,
    /// Before pressing, typing into or clicking a control, outline it on screen for this many
    /// milliseconds so you can see what winpilot is about to use. 0 turns markers off.
    /// Env var `WINPILOT_MARKER_MS` overrides it.
    pub marker_ms: u64,
    /// Type without bringing the window to the front where the control allows it.
    pub background_typing: bool,
    /// Chromium windows (Chrome, Edge, Electron apps) show no web page while covered. Bring such a
    /// window up for a moment without the keyboard to read it, then put it back.
    pub peek_covered: bool,
    /// Let winpilot see its own process's windows. Off normally, so an agent can't answer
    /// winpilot's own confirm popups. Tests turn it on; it can't be set from the config file.
    #[serde(skip)]
    pub allow_own_windows: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            blocked_apps: Vec::new(),
            confirm_words: ["delete", "pay", "send", "submit"].map(String::from).to_vec(),
            confirm_password_fields: true,
            log_actions: true,
            max_read_items: 400,
            type_delay_ms: 15,
            marker_ms: 350,
            background_typing: true,
            peek_covered: true,
            allow_own_windows: false,
        }
    }
}

impl Config {
    pub fn path() -> Option<PathBuf> {
        std::env::var_os("APPDATA").map(|p| PathBuf::from(p).join("winpilot").join("config.toml"))
    }

    /// Loads the config file, falling back to defaults. The second value is a warning to show.
    pub fn load() -> (Self, Option<String>) {
        let (mut c, warning) = Self::load_file();
        if let Some(ms) = std::env::var("WINPILOT_TYPE_DELAY_MS").ok().and_then(|v| v.parse().ok()) {
            c.type_delay_ms = ms;
        }
        if let Some(ms) = std::env::var("WINPILOT_MARKER_MS").ok().and_then(|v| v.parse().ok()) {
            c.marker_ms = ms;
        }
        (c, warning)
    }

    fn load_file() -> (Self, Option<String>) {
        let Some(path) = Self::path() else { return (Self::default(), None) };
        match std::fs::read_to_string(&path) {
            Err(_) => (Self::default(), None),
            Ok(text) => match toml::from_str(&text) {
                Ok(c) => (c, None),
                Err(e) => (
                    Self::default(),
                    Some(format!("ignoring {}: {e}; using defaults", path.display())),
                ),
            },
        }
    }

    pub fn is_blocked(&self, process: &str) -> bool {
        let p = norm_process(process);
        self.blocked_apps.iter().any(|b| norm_process(b) == p)
    }

    /// The confirm word that `name` triggers, if any.
    pub fn risky_word(&self, name: &str) -> Option<String> {
        let lower = name.to_lowercase();
        for word in lower.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()) {
            for cw in &self.confirm_words {
                let cw = cw.trim().to_lowercase();
                if !cw.is_empty() && word.starts_with(&cw) {
                    return Some(cw);
                }
            }
        }
        None
    }
}

/// Lowercase process name without a trailing `.exe`.
pub(crate) fn norm_process(s: &str) -> String {
    let s = s.trim().to_lowercase();
    match s.strip_suffix(".exe") {
        Some(t) => t.to_string(),
        None => s,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn risky_words_match_word_starts() {
        let c = Config::default();
        assert_eq!(c.risky_word("Delete file").as_deref(), Some("delete"));
        assert_eq!(c.risky_word("Payment").as_deref(), Some("pay"));
        assert_eq!(c.risky_word("Send"), Some("send".into()));
        assert_eq!(c.risky_word("Paste"), None);
        assert_eq!(c.risky_word("Resend"), None);
    }

    #[test]
    fn blocked_ignores_case_and_exe() {
        let c = Config { blocked_apps: vec!["KeePass.exe".into()], ..Config::default() };
        assert!(c.is_blocked("keepass"));
        assert!(c.is_blocked("KEEPASS.EXE"));
        assert!(!c.is_blocked("notepad"));
    }
}
