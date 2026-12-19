//! What the planner remembers between tasks, so "now make it blue" works. Kept in RAM only.

use serde_json::{Value, json};
use std::time::{Duration, Instant};

/// A pause longer than this starts a fresh conversation.
const IDLE_LIMIT: Duration = Duration::from_secs(30 * 60);
const MAX_TASKS: usize = 8;
/// Total size of the remembered messages, as JSON bytes (Bangla text counts about three per letter).
const MAX_BYTES: usize = 48_000;
/// Longest tool output kept from a finished task.
const MAX_OUTPUT_CHARS: usize = 2_000;

/// How a task ended, as far as remembering it goes.
pub enum Outcome<'a> {
    Finished(&'a str),
    /// Stopped, declined or out of steps.
    Stopped(&'a str),
    /// The model API failed; its messages may be what it rejected, so only a summary is kept.
    ApiFailed,
}

#[derive(Default)]
pub struct Memory {
    /// One list of chat messages per task, each ending in a plain assistant reply.
    tasks: Vec<Vec<Value>>,
    /// The API and model the messages came from: some carry fields other models reject.
    source: String,
    last_used: Option<Instant>,
}

impl Memory {
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// Messages from earlier tasks to send ahead of a new one.
    pub fn recall(&mut self, source: &str, now: Instant) -> Vec<Value> {
        let idle = self.last_used.is_some_and(|t| now.saturating_duration_since(t) > IDLE_LIMIT);
        if idle || self.source != source {
            self.clear();
            self.source = source.to_string();
        }
        self.tasks.concat()
    }

    /// Stores a task's messages: the user's request first, then everything that followed.
    pub fn remember(&mut self, mut task: Vec<Value>, outcome: Outcome, now: Instant) {
        self.last_used = Some(now);
        if task.len() < 2 && !matches!(outcome, Outcome::Finished(_)) {
            return; // nothing happened
        }
        let reply = match outcome {
            Outcome::Finished(answer) => answer.to_string(),
            Outcome::Stopped(why) => format!("I stopped before finishing: {why}"),
            Outcome::ApiFailed => {
                task.truncate(1);
                "I did some of this, but a connection problem stopped me before I finished.".to_string()
            }
        };
        answer_open_calls(&mut task);
        for m in &mut task {
            shrink(m);
        }
        task.push(json!({ "role": "assistant", "content": reply }));
        if size(&task) > MAX_BYTES {
            task = vec![task.swap_remove(0), json!({ "role": "assistant", "content": reply })];
        }
        self.tasks.push(task);
        while self.tasks.len() > 1 && (self.tasks.len() > MAX_TASKS || self.tasks.iter().map(|t| size(t)).sum::<usize>() > MAX_BYTES) {
            self.tasks.remove(0);
        }
    }
}

fn size(messages: &[Value]) -> usize {
    messages.iter().map(|m| m.to_string().len()).sum()
}

/// Chat APIs reject a tool call without a result, which is what stopping midway leaves behind.
fn answer_open_calls(task: &mut Vec<Value>) {
    let Some(i) = task.iter().rposition(|m| m["role"] == "assistant") else { return };
    let calls = task[i]["tool_calls"].as_array().cloned().unwrap_or_default();
    for call in calls {
        if !task[i + 1..].iter().any(|m| m["role"] == "tool" && m["tool_call_id"] == call["id"]) {
            task.push(json!({ "role": "tool", "tool_call_id": call["id"], "content": "Not run: the task was stopped." }));
        }
    }
}

/// Drops screenshots and cuts long tool output: the screen will have changed by the next task.
fn shrink(m: &mut Value) {
    if m["role"] == "user" && m["content"].is_array() {
        m["content"] = json!("[older screenshot removed]");
    } else if m["role"] == "tool"
        && let Some((cut, _)) = m["content"].as_str().and_then(|s| s.char_indices().nth(MAX_OUTPUT_CHARS))
    {
        let short = format!("{}… [older output trimmed]", &m["content"].as_str().unwrap_or("")[..cut]);
        m["content"] = json!(short);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(t: &str) -> Value {
        json!({ "role": "user", "content": t })
    }
    fn calls(ids: &[&str]) -> Value {
        let c: Vec<Value> = ids.iter().map(|id| json!({ "id": id, "type": "function", "function": { "name": "press", "arguments": "{}" } })).collect();
        json!({ "role": "assistant", "content": null, "tool_calls": c })
    }
    fn tool(id: &str, text: &str) -> Value {
        json!({ "role": "tool", "tool_call_id": id, "content": text })
    }

    #[test]
    fn recalls_until_idle_cleared_or_model_changes() {
        let t = Instant::now();
        let fill = || {
            let mut m = Memory::default();
            assert!(m.recall("a", t).is_empty());
            m.remember(vec![user("one")], Outcome::Finished("ok"), t);
            m
        };
        assert_eq!(fill().recall("a", t + IDLE_LIMIT), vec![user("one"), json!({ "role": "assistant", "content": "ok" })]);
        assert!(fill().recall("a", t + IDLE_LIMIT + Duration::from_secs(1)).is_empty());
        assert!(fill().recall("b", t).is_empty());
        let mut m = fill();
        m.clear();
        assert!(m.recall("a", t).is_empty());
    }

    #[test]
    fn stopped_task_gets_a_result_for_every_call() {
        let t = Instant::now();
        let mut m = Memory::default();
        m.recall("a", t);
        m.remember(vec![user("x"), calls(&["1", "2", "3"]), tool("1", "done")], Outcome::Stopped("stopped"), t);
        let got = m.recall("a", t);
        let ids: Vec<&str> = got.iter().filter_map(|m| m["tool_call_id"].as_str()).collect();
        assert_eq!(ids, ["1", "2", "3"]);
        assert_eq!(got.last().unwrap()["content"], "I stopped before finishing: stopped");
    }

    #[test]
    fn failures_keep_a_summary_or_nothing() {
        let t = Instant::now();
        let mut m = Memory::default();
        m.recall("a", t);
        m.remember(vec![user("never sent")], Outcome::ApiFailed, t);
        assert!(m.recall("a", t).is_empty());
        m.remember(vec![user("half done"), calls(&["1"]), tool("1", "ok")], Outcome::ApiFailed, t);
        assert_eq!(m.recall("a", t).len(), 2);
    }

    #[test]
    fn stays_small() {
        let t = Instant::now();
        let mut m = Memory::default();
        m.recall("a", t);
        // Multi-byte text, to check the cut lands between characters.
        m.remember(
            vec![user("a"), calls(&["1"]), tool("1", &"ক".repeat(5000)), json!({ "role": "user", "content": [{ "type": "image_url" }] })],
            Outcome::Finished("ok"),
            t,
        );
        let got = m.recall("a", t);
        assert!(got[2]["content"].as_str().unwrap().chars().count() < MAX_OUTPUT_CHARS + 40);
        assert_eq!(got[3]["content"], "[older screenshot removed]");
        for i in 0..20 {
            m.remember(vec![user(&format!("task {i}"))], Outcome::Finished("ok"), t);
        }
        let got = m.recall("a", t);
        assert_eq!(got.len(), MAX_TASKS * 2);
        assert_eq!(got[got.len() - 2], user("task 19"));
        // One huge task shrinks to the request and the reply.
        let mut big = vec![user("big")];
        for i in 0..100 {
            let id = i.to_string();
            big.extend([calls(&[&id]), tool(&id, &"x".repeat(1500))]);
        }
        m.remember(big, Outcome::Finished("did it"), t);
        let got = m.recall("a", t);
        assert_eq!(got[got.len() - 2..], [user("big"), json!({ "role": "assistant", "content": "did it" })]);
        assert!(size(&got) <= MAX_BYTES);
    }
}
