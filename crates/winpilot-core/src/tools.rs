//! Tool definitions (name, description, JSON schema) and a dispatcher, for agents that call
//! tools by name with JSON arguments, such as an OpenAI-style function-calling planner.

use crate::engine::{Engine, Target};
use anyhow::{Result, anyhow};
use serde_json::{Value, json};

pub struct ToolDef {
    pub name: &'static str,
    pub description: &'static str,
    pub parameters: Value,
}

/// The result of one tool call.
pub struct ToolOutput {
    pub text: String,
    /// A JPEG screenshot, for tools that take one.
    pub jpeg: Option<Vec<u8>>,
    pub is_error: bool,
}

fn window() -> Value {
    json!({ "type": "string", "description": "Window: a handle like 0x1A2B from list_windows, a process name (notepad), or title text." })
}

fn target_props() -> Value {
    json!({
        "id": { "type": "string", "description": "Control id from the last read_window of this window, like e12. Preferred." },
        "name": { "type": "string", "description": "Control name, when you have no id. Exact match first, then partial." },
        "control_type": { "type": "string", "description": "Narrows a name search, like Button, Edit, MenuItem, TabItem, ListItem." }
    })
}

fn object(mut props: Value, extra: Value, required: &[&str]) -> Value {
    if let (Some(p), Some(e)) = (props.as_object_mut(), extra.as_object()) {
        for (k, v) in e {
            p.insert(k.clone(), v.clone());
        }
    }
    json!({ "type": "object", "properties": props, "required": required })
}

pub fn definitions() -> Vec<ToolDef> {
    vec![
        ToolDef {
            name: "list_windows",
            description: "List open windows (front-most first): handle, process, title, position or [minimized].",
            parameters: object(json!({ "filter": { "type": "string", "description": "Only windows whose title or process contains this." } }), json!({}), &[]),
        },
        ToolDef {
            name: "read_window",
            description: "Read a window's controls as an indented text outline with ids like e12 for press/type_text/click. \
                          Ids last until the next read_window of that window. Read again after the UI changes.",
            parameters: object(json!({ "window": window(), "max_items": { "type": "integer", "description": "Most controls to list (default 400)." } }), json!({}), &["window"]),
        },
        ToolDef {
            name: "press",
            description: "Press a button, menu item, checkbox, tab, list item or link by id or name, without moving the mouse.",
            parameters: object(json!({ "window": window() }), target_props(), &["window"]),
        },
        ToolDef {
            name: "type_text",
            description: "Type text into a window, optionally into a control first (id/name). \\n is Enter. \
                          replace=true sets a field's whole value instead of typing.",
            parameters: object(
                json!({ "window": window(), "text": { "type": "string" }, "replace": { "type": "boolean" } }),
                target_props(),
                &["window", "text"],
            ),
        },
        ToolDef {
            name: "press_keys",
            description: "Press keys or shortcuts in sequence: enter, esc, tab, arrows, f5, ctrl+s, alt+f4, ctrl+a delete.",
            parameters: object(
                json!({ "window": window(), "keys": { "type": "string" }, "repeat": { "type": "integer", "description": "Repeat count, default 1." } }),
                json!({}),
                &["window", "keys"],
            ),
        },
        ToolDef {
            name: "click",
            description: "Real mouse click on a control (id/name) or at x,y pixels of the window's latest screenshot. \
                          Prefer press; use click for canvases, custom-drawn apps and right-click menus.",
            parameters: object(
                json!({
                    "window": window(),
                    "x": { "type": "number" }, "y": { "type": "number" },
                    "button": { "type": "string", "enum": ["left", "right", "middle"] },
                    "double": { "type": "boolean" }
                }),
                target_props(),
                &["window"],
            ),
        },
        ToolDef {
            name: "scroll",
            description: "Scroll a list, page or document. Omit id/name to scroll the window's main area.",
            parameters: object(
                json!({
                    "window": window(),
                    "direction": { "type": "string", "enum": ["up", "down", "left", "right"] },
                    "amount": { "type": "integer", "description": "Steps, default 3." }
                }),
                target_props(),
                &["window", "direction"],
            ),
        },
        ToolDef {
            name: "open_app",
            description: "Open an app by Start-menu name (Calculator, Paint, Microsoft Edge) or program (notepad.exe).",
            parameters: object(json!({ "name": { "type": "string" } }), json!({}), &["name"]),
        },
        ToolDef {
            name: "close_window",
            description: "Close a window like its X button. Only close windows you opened for this task.",
            parameters: object(json!({ "window": window() }), json!({}), &["window"]),
        },
        ToolDef {
            name: "focus_window",
            description: "Bring a window to the front.",
            parameters: object(json!({ "window": window() }), json!({}), &["window"]),
        },
        ToolDef {
            name: "screenshot",
            description: "Screenshot one window. Use only when read_window shows too little (images, canvases, custom-drawn apps).",
            parameters: object(json!({ "window": window(), "max_side": { "type": "integer" } }), json!({}), &["window"]),
        },
    ]
}

fn s(args: &Value, key: &str) -> Result<String> {
    args.get(key).and_then(Value::as_str).map(str::to_string).ok_or_else(|| anyhow!("missing \"{key}\""))
}

fn opt_s(args: &Value, key: &str) -> Option<String> {
    args.get(key).and_then(Value::as_str).map(str::to_string).filter(|v| !v.is_empty())
}

fn opt_u(args: &Value, key: &str) -> Option<u64> {
    args.get(key).and_then(|v| v.as_u64().or_else(|| v.as_f64().map(|f| f.max(0.0) as u64)))
}

fn target(args: &Value) -> Target {
    Target { id: opt_s(args, "id"), name: opt_s(args, "name"), control_type: opt_s(args, "control_type") }
}

impl Engine {
    /// Runs a tool by name with JSON arguments. Never panics on bad input; errors come back as text.
    pub fn call_tool(&self, name: &str, args: &Value) -> ToolOutput {
        let text = |r: Result<String>| match r {
            Ok(t) => ToolOutput { text: t, jpeg: None, is_error: false },
            Err(e) => ToolOutput { text: format!("{e:#}"), jpeg: None, is_error: true },
        };
        match name {
            "list_windows" => text(self.list_windows(opt_s(args, "filter"))),
            "read_window" => text(s(args, "window").and_then(|w| self.read_window(w, opt_u(args, "max_items").map(|v| v as usize)))),
            "press" => text(s(args, "window").and_then(|w| self.press(w, target(args)))),
            "type_text" => text(s(args, "window").and_then(|w| {
                let replace = args.get("replace").and_then(Value::as_bool).unwrap_or(false);
                self.type_text(w, target(args), s(args, "text")?, replace)
            })),
            "press_keys" => text(s(args, "window").and_then(|w| {
                self.press_keys(w, s(args, "keys")?, opt_u(args, "repeat").unwrap_or(1) as u32)
            })),
            "click" => text(s(args, "window").and_then(|w| {
                let point = args.get("x").and_then(Value::as_f64).zip(args.get("y").and_then(Value::as_f64));
                let double = args.get("double").and_then(Value::as_bool).unwrap_or(false);
                self.click(w, target(args), point, opt_s(args, "button"), double)
            })),
            "scroll" => text(s(args, "window").and_then(|w| {
                self.scroll(w, target(args), s(args, "direction")?, opt_u(args, "amount").unwrap_or(3) as u32)
            })),
            "open_app" => text(s(args, "name").and_then(|n| self.open_app(n))),
            "close_window" => text(s(args, "window").and_then(|w| self.close_window(w))),
            "focus_window" => text(s(args, "window").and_then(|w| self.focus_window(w))),
            "screenshot" => match s(args, "window").and_then(|w| self.screenshot(w, opt_u(args, "max_side").map(|v| v as u32))) {
                Ok(shot) => ToolOutput { text: shot.text, jpeg: Some(shot.jpeg), is_error: false },
                Err(e) => ToolOutput { text: format!("{e:#}"), jpeg: None, is_error: true },
            },
            other => ToolOutput { text: format!("unknown tool \"{other}\""), jpeg: None, is_error: true },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn definitions_are_valid_objects_with_unique_names() {
        let defs = definitions();
        let mut names: Vec<_> = defs.iter().map(|d| d.name).collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), defs.len());
        assert_eq!(defs.len(), 11);
        for d in &defs {
            assert_eq!(d.parameters["type"], "object", "{}", d.name);
            for r in d.parameters["required"].as_array().unwrap() {
                assert!(d.parameters["properties"].get(r.as_str().unwrap()).is_some(), "{} requires undefined {r}", d.name);
            }
        }
    }
}
