//! Append-only action log at `%LOCALAPPDATA%\winpilot\actions.log` (one JSON object per line).

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::sync::{Mutex, OnceLock};

static FILE: OnceLock<Mutex<Option<File>>> = OnceLock::new();

fn open() -> Option<File> {
    let dir = std::path::PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("winpilot");
    std::fs::create_dir_all(&dir).ok()?;
    OpenOptions::new().create(true).append(true).open(dir.join("actions.log")).ok()
}

pub fn action(enabled: bool, action: &str, detail: serde_json::Value) {
    if !enabled {
        return;
    }
    let line = serde_json::json!({ "t_ms": crate::stop::now_ms(), "action": action, "detail": detail });
    let cell = FILE.get_or_init(|| Mutex::new(open()));
    if let Ok(mut guard) = cell.lock()
        && let Some(f) = guard.as_mut()
    {
        let _ = writeln!(f, "{line}");
    }
}
