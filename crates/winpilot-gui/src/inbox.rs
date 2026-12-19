//! What the user says while a task is running, waiting for the planner to pick it up.

use std::sync::{Arc, Mutex};
use winpilot_core::Control;

pub struct Inbox {
    messages: Mutex<Vec<String>>,
    control: Arc<Control>,
}

impl Inbox {
    pub fn new(control: Arc<Control>) -> Self {
        Self { messages: Mutex::new(Vec::new()), control }
    }

    /// Adds a message and makes the current action end early.
    pub fn push(&self, text: String) {
        let mut m = self.messages.lock().unwrap();
        m.push(text);
        self.control.interrupt();
    }

    pub fn is_empty(&self) -> bool {
        self.messages.lock().unwrap().is_empty()
    }

    /// Everything said since the last call, and lets actions run again.
    pub fn take(&self) -> Option<String> {
        let mut m = self.messages.lock().unwrap();
        self.control.resume();
        if m.is_empty() { None } else { Some(std::mem::take(&mut *m).join("\n")) }
    }

    /// Forgets waiting messages and makes the current action end early (the Stop button).
    pub fn stop(&self) {
        let mut m = self.messages.lock().unwrap();
        m.clear();
        self.control.interrupt();
    }
}

/// Whether the whole message just means "stop", so it can act at once without asking the model.
pub fn means_stop(text: &str) -> bool {
    let t = text.trim().trim_matches(|c: char| c.is_ascii_punctuation() || c == '।').trim().to_lowercase();
    matches!(t.as_str(), "stop" | "stop it" | "stop now" | "cancel" | "cancel it" | "থামো" | "থামুন" | "থাম")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interrupts_until_taken() {
        let c = Arc::new(Control::default());
        let i = Inbox::new(c.clone());
        assert_eq!(i.take(), None);
        i.push("make it blue".into());
        i.push("and bigger".into());
        assert!(c.is_interrupted() && !i.is_empty());
        assert_eq!(i.take().as_deref(), Some("make it blue\nand bigger"));
        assert!(!c.is_interrupted() && i.is_empty());
        i.push("x".into());
        i.stop();
        assert!(c.is_interrupted() && i.is_empty());
    }

    #[test]
    fn only_bare_stop_words_stop() {
        for t in ["Stop.", " stop it! ", "Cancel", "থামো।"] {
            assert!(means_stop(t), "{t}");
        }
        for t in ["stop the music", "cancel my meeting", "don't stop", ""] {
            assert!(!means_stop(t), "{t}");
        }
    }
}
