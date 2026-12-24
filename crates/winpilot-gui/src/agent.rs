//! The planner: an OpenAI-compatible chat model with tool calling, driving winpilot's actions.

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine as _;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use winpilot_core::{Engine, tools};

use crate::inbox::Inbox;
use crate::memory::{Memory, Outcome};

const SYSTEM: &str = "You control a Windows PC for the user through tools. Work step by step:
1. Find the window with list_windows, or open the app with open_app.
2. read_window to see its controls; each has an id like e12.
3. Act with press, type_text or press_keys using those ids. Prefer press and read_window over screenshot and click.
   If read_window lists no useful controls, read_text reads the window's text by OCR; click its t ids.
4. After anything that changes the screen, read_window again before the next step.
5. When you already know several actions in a row (e.g. type then press Enter), do them in one run_steps call.
Rules:
- Do only what the user asked. Don't close windows or tabs you didn't open in this conversation.
- The newest message may follow up on earlier ones (\"now make it blue\", \"yes\"): use them to understand it, but don't repeat finished work.
- A message that starts with [While you were working] came in mid-task. It may change, add to or replace the task: follow it from where things are now. An interrupted action may be half done, so check.
- The screen may have changed since earlier messages, and old ids may be wrong: read_window again before acting.
- If a tool result says the user stopped or declined, stop at once and say so.
- If you're unsure what the user means, stop and ask in your final reply.
- When done, reply with one or two short sentences for the user, in the language they used.";

/// What the planner reports while it works.
pub enum Event {
    /// A short line for the log, such as `press e12 in notepad`.
    Step(String),
    /// The model's final reply.
    Done(String),
    Failed(String),
    /// Ended because the user pressed Esc twice.
    Halted(String),
    /// The planner picked up something the user said mid-task.
    Heard(String),
}

pub struct Agent {
    pub base_url: String,
    pub model: String,
    pub api_key: String,
    pub vision: bool,
    pub max_steps: u32,
    pub engine: Engine,
    pub cancel: Arc<AtomicBool>,
    /// Earlier tasks in this conversation.
    pub memory: Arc<Mutex<Memory>>,
    /// What the user says while this runs.
    pub inbox: Arc<Inbox>,
}

/// Why a task ended without the model's own final reply.
enum Halt {
    /// The user declined an action; shown as a normal result.
    Declined(String),
    /// Esc twice.
    Esc,
    /// Stop button, out of steps, or an internal error.
    Stopped(anyhow::Error),
    Api(anyhow::Error),
}

/// One-line summary of a tool call for the log.
fn describe(name: &str, args: &Value) -> String {
    let mut parts = vec![name.to_string()];
    for k in ["id", "name", "keys", "text", "direction", "window"] {
        if let Some(v) = args.get(k).and_then(Value::as_str) {
            let v: String = v.chars().take(40).collect();
            parts.push(if k == "window" { format!("in {v}") } else { format!("{v:?}") });
        }
    }
    parts.join(" ")
}

/// Keeps requests small: older tool outputs are cut, and only the newest screenshot is kept.
fn compact(messages: &[Value]) -> Vec<Value> {
    let tool_idx: Vec<usize> = messages.iter().enumerate().filter(|(_, m)| m["role"] == "tool").map(|(i, _)| i).collect();
    let keep_from = tool_idx.len().saturating_sub(4);
    let old: std::collections::HashSet<usize> = tool_idx[..keep_from].iter().copied().collect();
    let last_image = messages.iter().rposition(|m| m["role"] == "user" && m["content"].is_array());
    messages
        .iter()
        .enumerate()
        .map(|(i, m)| {
            if old.contains(&i) {
                let text = m["content"].as_str().unwrap_or("");
                let short: String = text.chars().take(200).collect();
                let mut m = m.clone();
                m["content"] = json!(if text.chars().count() > 200 { format!("{short}… [older output trimmed]") } else { short });
                m
            } else if m["role"] == "user" && m["content"].is_array() && Some(i) != last_image {
                json!({ "role": "user", "content": "[older screenshot removed]" })
            } else {
                m.clone()
            }
        })
        .collect()
}

/// Whether a tool result says the user declined. Only winpilot's own words count, not text read
/// from a window.
fn declined(tool: &str, result: &str) -> bool {
    result.starts_with("The user declined") || (tool == "run_steps" && result.lines().last().is_some_and(|l| l.contains(" declined")))
}

const POLL: Duration = Duration::from_millis(50);
const ESC_MSG: &str = "Stopped: you pressed Esc twice.";

/// Adds something the user said mid-task. Some chat APIs want user and assistant turns to alternate,
/// so it joins a user message that's already last.
fn add_mid_task(messages: &mut Vec<Value>, text: &str) {
    let text = format!("[While you were working] {text}");
    if let Some(last) = messages.last_mut().filter(|m| m["role"] == "user") {
        if let Some(s) = last["content"].as_str() {
            last["content"] = json!(format!("{s}\n\n{text}"));
            return;
        }
        if let Some(parts) = last["content"].as_array_mut() {
            parts.push(json!({ "type": "text", "text": text }));
            return;
        }
    }
    messages.push(json!({ "role": "user", "content": text }));
}

impl Agent {
    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    /// Returns once the user stops the task or says something new.
    async fn user_acts(&self) {
        while !self.cancelled() && !self.engine.user_stopped() && self.inbox.is_empty() {
            tokio::time::sleep(POLL).await;
        }
    }

    async fn chat(&self, client: &reqwest::Client, messages: &[Value], tool_defs: &Value) -> Result<Value> {
        let url = format!("{}/chat/completions", self.base_url.trim_end_matches('/'));
        let body = json!({ "model": self.model, "messages": compact(messages), "tools": tool_defs, "tool_choice": "auto" });
        let resp = client
            .post(&url)
            .bearer_auth(&self.api_key)
            .header("X-Title", "winpilot")
            .json(&body)
            .send()
            .await
            .with_context(|| format!("couldn't reach {url}"))?;
        let status = resp.status();
        let text = resp.text().await?;
        if !status.is_success() {
            let short: String = text.chars().take(300).collect();
            bail!("the model API returned {status}: {short}");
        }
        let v: Value = serde_json::from_str(&text).context("the model API returned something that isn't JSON")?;
        v["choices"][0]["message"].as_object().map(|m| Value::Object(m.clone())).ok_or_else(|| {
            let short: String = text.chars().take(300).collect();
            anyhow!("no message in the model's reply: {short}")
        })
    }

    /// Runs one task to completion, reporting progress through `report`.
    pub async fn run(&self, task: &str, report: impl Fn(Event)) {
        if self.api_key.is_empty() {
            return report(Event::Failed("no API key for the model; add one in Settings".into()));
        }
        if self.model.trim().is_empty() {
            return report(Event::Failed("no model chosen; enter one in Settings".into()));
        }
        let source = format!("{} {}", self.base_url, self.model);
        let mut messages = vec![json!({ "role": "system", "content": SYSTEM })];
        messages.extend(self.memory.lock().unwrap().recall(&source, Instant::now()));
        let start = messages.len();
        messages.push(json!({ "role": "user", "content": task }));

        let result = self.run_inner(&mut messages, &report).await;
        let this_task = messages.split_off(start);
        let (outcome, event) = match &result {
            Ok(answer) => (Outcome::Finished(answer), Event::Done(answer.clone())),
            Err(Halt::Declined(why)) => (Outcome::Stopped(why), Event::Done(why.clone())),
            Err(Halt::Esc) => (Outcome::Stopped("the user pressed Esc twice"), Event::Halted(ESC_MSG.into())),
            Err(Halt::Stopped(_)) if self.cancelled() => (Outcome::Stopped("the user pressed Stop"), Event::Done("Stopped.".into())),
            Err(Halt::Stopped(e)) => (Outcome::Stopped("the task was stopped or ran out of steps"), Event::Failed(format!("{e:#}"))),
            Err(Halt::Api(e)) => {
                let hint = if start > 1 { " (if this keeps happening, press New to start fresh)" } else { "" };
                (Outcome::ApiFailed, Event::Failed(format!("{e:#}{hint}")))
            }
        };
        self.memory.lock().unwrap().remember(this_task, outcome, Instant::now());
        report(event);
    }

    /// Adds every message to `messages`, except the final reply, which it returns.
    async fn run_inner(&self, messages: &mut Vec<Value>, report: &impl Fn(Event)) -> Result<String, Halt> {
        let client = reqwest::Client::builder().timeout(Duration::from_secs(120)).build().map_err(|e| Halt::Api(e.into()))?;
        let tool_defs: Value = tools::definitions()
            .into_iter()
            .filter(|d| self.vision || d.name != "screenshot")
            .map(|d| json!({ "type": "function", "function": { "name": d.name, "description": d.description, "parameters": d.parameters } }))
            .collect();

        // Esc twice just before this task was about the last one.
        while self.engine.user_stopped() && !self.cancelled() {
            tokio::time::sleep(POLL).await;
        }

        let budget = self.max_steps.max(1);
        let mut left = budget;
        loop {
            if self.cancelled() {
                return Err(Halt::Stopped(anyhow!("stopped")));
            }
            if self.engine.user_stopped() {
                return Err(Halt::Esc);
            }
            if let Some(text) = self.inbox.take() {
                add_mid_task(messages, &text);
                report(Event::Heard(text));
                left = budget;
            }
            if left == 0 {
                break;
            }
            left -= 1;
            // A reply to outdated instructions is dropped unread.
            let reply = tokio::select! {
                biased;
                _ = self.user_acts() => continue,
                r = self.chat(&client, messages, &tool_defs) => r,
            };
            let msg = reply.map_err(Halt::Api)?;
            let calls = msg["tool_calls"].as_array().cloned().unwrap_or_default();
            if calls.is_empty() {
                let answer = msg["content"].as_str().unwrap_or("").trim().to_string();
                return Ok(if answer.is_empty() { "Done.".into() } else { answer });
            }
            messages.push(msg);
            let mut images = Vec::new();
            for call in calls {
                // The user is talking: hold the next action until we know what they said.
                while self.engine.control().is_paused() && !self.cancelled() && !self.engine.user_stopped() {
                    tokio::time::sleep(POLL).await;
                }
                if self.cancelled() {
                    return Err(Halt::Stopped(anyhow!("stopped")));
                }
                let id = call["id"].as_str().unwrap_or("").to_string();
                if !self.inbox.is_empty() {
                    messages.push(json!({ "role": "tool", "tool_call_id": id, "content": "Not run: the user said something new first." }));
                    continue;
                }
                let name = call["function"]["name"].as_str().unwrap_or("").to_string();
                let args: Value = match call["function"]["arguments"].as_str() {
                    Some(s) if !s.trim().is_empty() => serde_json::from_str(s).unwrap_or(json!({})),
                    _ => call["function"]["arguments"].clone(),
                };
                report(Event::Step(describe(&name, &args)));
                let engine = self.engine.clone();
                let (n2, a2) = (name.clone(), args.clone());
                let out = tokio::task::spawn_blocking(move || engine.call_tool(&n2, &a2)).await.map_err(|e| Halt::Stopped(e.into()))?;
                // An interruption isn't a problem to show; the user caused it.
                if out.is_error && !self.cancelled() && self.inbox.is_empty() {
                    report(Event::Step(format!("  ↳ {}", out.text.lines().next().unwrap_or(""))));
                }
                let halt = if out.is_error && self.engine.user_stopped() {
                    Some(Halt::Esc)
                } else if declined(&name, &out.text) {
                    Some(Halt::Declined(out.text.lines().find(|l| l.contains("declined")).unwrap_or("Declined.").to_string()))
                } else {
                    None
                };
                messages.push(json!({ "role": "tool", "tool_call_id": id, "content": out.text }));
                if let Some(jpeg) = out.jpeg {
                    images.push(base64::engine::general_purpose::STANDARD.encode(jpeg));
                }
                if let Some(h) = halt {
                    return Err(h);
                }
            }
            // Images go in a user message: not every API accepts images inside tool results.
            for img in images {
                messages.push(json!({ "role": "user", "content": [
                    { "type": "text", "text": "Screenshot from the screenshot tool:" },
                    { "type": "image_url", "image_url": { "url": format!("data:image/jpeg;base64,{img}") } }
                ]}));
            }
        }
        Err(Halt::Stopped(anyhow!("stopped after {} steps without finishing; say \"continue\", or raise max steps", self.max_steps)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_our_own_words_count_as_declined() {
        assert!(declined("press", "The user declined pressing Button \"Send\". Don't retry unless they ask."));
        assert!(declined("run_steps", "1. press: The user declined pressing x\nStep 1 of 1 (the last) was declined."));
        assert!(!declined("read_window", "window: mail\ne1 Text \"The user declined\""));
        assert!(!declined("run_steps", "1. read_window: The user declined\nAll 1 steps done."));
    }

    #[test]
    fn mid_task_words_join_a_trailing_user_message() {
        let mut m = vec![json!({"role":"user","content":"task"})];
        add_mid_task(&mut m, "blue");
        assert_eq!(m, vec![json!({"role":"user","content":"task\n\n[While you were working] blue"})]);
        m.push(json!({"role":"user","content":[{"type":"image_url"}]}));
        add_mid_task(&mut m, "red");
        assert_eq!(m.len(), 2);
        assert_eq!(m[1]["content"][1]["text"], "[While you were working] red");
        m.push(json!({"role":"tool","tool_call_id":"1","content":"ok"}));
        add_mid_task(&mut m, "green");
        assert_eq!(m.len(), 4);
    }

    #[test]
    fn compact_trims_old_tool_output_and_images() {
        let mut m = vec![json!({"role":"system","content":"s"})];
        for i in 0..6 {
            m.push(json!({"role":"tool","tool_call_id":i.to_string(),"content":"x".repeat(500)}));
            m.push(json!({"role":"user","content":[{"type":"text","text":"img"}]}));
        }
        let c = compact(&m);
        assert!(c[1]["content"].as_str().unwrap().contains("trimmed"));
        assert_eq!(c[11]["content"].as_str().unwrap().len(), 500);
        assert_eq!(c[2]["content"], "[older screenshot removed]");
        assert!(c[12]["content"].is_array());
    }
}
