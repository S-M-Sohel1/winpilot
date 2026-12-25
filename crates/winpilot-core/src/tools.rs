//! Tool definitions (name, description, JSON schema) and a dispatcher, for agents that call
//! tools by name with JSON arguments, such as an OpenAI-style function-calling planner.

use crate::engine::{Engine, Target, WaitFor};
use crate::stop;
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

/// Most steps one `run_steps` call may hold.
pub const MAX_STEPS: usize = 25;
/// Longest single `wait` step.
const MAX_WAIT_MS: u64 = 10_000;
/// Tools a step may use: actions and reads, not screenshots or nested runs.
const STEP_TOOLS: &[&str] = &[
    "list_windows", "read_window", "read_text", "press", "type_text", "press_keys", "click", "drag", "draw", "scroll",
    "open_app", "close_window", "focus_window", "clipboard", "wait", "wait_for",
];

pub const WAIT_FOR_DESCRIPTION: &str = "Wait until something happens in a window instead of reading it again and again. \
    condition: changes (anything in the window changes; returns only the new and removed controls, with fresh ids), \
    appears / disappears / enabled (a control, by name or id), text (text shows up anywhere), \
    window (a window matching `window` opens), window_closed. Checks 4 times a second; \
    timeout_ms defaults to 10000 (max 300000). A timeout is an error.";

/// Parses wait_for's arguments into a condition.
pub fn wait_condition(args: &Value) -> Result<WaitFor> {
    let cond = args.get("condition").and_then(Value::as_str).unwrap_or("changes");
    Ok(match cond {
        "changes" => WaitFor::Changes {
            scope: target(args),
            from_now: args.get("from_now").and_then(Value::as_bool).unwrap_or(false),
        },
        "appears" => WaitFor::Appears(target(args)),
        "disappears" => WaitFor::Disappears(target(args)),
        "enabled" => WaitFor::Enabled(target(args)),
        "text" => WaitFor::Text(s(args, "text")?),
        "window" => WaitFor::Window,
        "window_closed" => WaitFor::WindowClosed,
        other => anyhow::bail!(
            "unknown condition \"{other}\"; use changes, appears, disappears, enabled, text, window or window_closed"
        ),
    })
}

/// JSON schema for run_steps, shared by every caller.
pub fn run_steps_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "steps": {
                "type": "array",
                "maxItems": MAX_STEPS,
                "description": "Actions to run in order. Each is {\"tool\": name, \"args\": {...}} with the same args as that tool. \
                                Tools: press, type_text, press_keys, click, drag, draw, scroll, open_app, focus_window, close_window, clipboard, \
                                list_windows, read_window, read_text, and wait ({\"ms\": 500}).",
                "items": {
                    "type": "object",
                    "properties": {
                        "tool": { "type": "string", "enum": STEP_TOOLS },
                        "args": { "type": "object" }
                    },
                    "required": ["tool"]
                }
            }
        },
        "required": ["steps"]
    })
}

pub const RUN_STEPS_DESCRIPTION: &str = "Run several actions in one call, in order, to save round trips: e.g. open_app, \
    wait, type_text, press_keys. Between steps the pointer stays where the last click left it, so a menu or palette \
    that opens on hover stays open for the next click; it goes back at the end. Stops at the first step that fails, is declined by the user, or is stopped with \
    Esc twice; later steps don't run. Ids from the last read_window stay valid, but a read_window step makes new ids, \
    so put it last. Returns one line per step that ran.";

pub const DRAW_DESCRIPTION: &str = "Draw with the real mouse: each stroke holds the left button down along its \
    points, e.g. lines, curves and shapes on a canvas, or a signature. Points are x,y pixels of the window's latest \
    screenshot. Give one stroke as points, or many in strokes (faster: one call, one check), where a stroke can also \
    be a shape: circle, ellipse, arc or a smooth curve through a few points. The app's own pen or brush decides how \
    it looks.";

pub const STROKES_DESCRIPTION: &str = "Strokes drawn in order, each either [[x, y], ...] or a shape: \
    {\"circle\": [cx, cy, r]}, {\"ellipse\": [cx, cy, rx, ry]}, {\"arc\": [cx, cy, r, from, to]} (degrees, 0 = right, \
    90 = up), or {\"curve\": [[x, y], ...]} (a smooth line through the points; add \"closed\": true to join the ends). \
    At most 200 strokes.";

/// The strokes of a draw call, from `points` (one stroke) and/or `strokes`.
pub fn draw_strokes(points: Option<&Value>, strokes: Option<&[Value]>) -> Result<Vec<Vec<(f64, f64)>>> {
    let mut out = Vec::new();
    if let Some(p) = points.filter(|p| !p.is_null()) {
        out.push(crate::shapes::expand(p)?);
    }
    for (i, s) in strokes.unwrap_or_default().iter().enumerate() {
        out.push(crate::shapes::expand(s).map_err(|e| anyhow!("stroke {}: {e}", i + 1))?);
    }
    if out.is_empty() {
        return Err(anyhow!("give points ([[x, y], ...]) or strokes"));
    }
    Ok(out)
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
            parameters: object(
                json!({
                    "window": window(),
                    "max_items": { "type": "integer", "description": "Most controls to list (default 400)." },
                    "offscreen": { "type": "boolean", "description": "Also list controls scrolled out of view, such as fields further down a web page." }
                }),
                json!({}),
                &["window"],
            ),
        },
        ToolDef {
            name: "read_text",
            description: "Read the text shown in a window with Windows' OCR, as phrases with ids like t3 that click accepts. \
                          For apps whose controls read_window can't see (custom-drawn apps, games, remote desktops, \
                          pictures). Works on covered windows. OCR can misread; prefer read_window when it lists controls.",
            parameters: object(
                json!({ "window": window(), "max_items": { "type": "integer", "description": "Most phrases to list (default 400)." } }),
                json!({}),
                &["window"],
            ),
        },
        ToolDef {
            name: "press",
            description: "Press a button, menu item, checkbox, tab, list item or link by id or name, without moving the mouse.",
            parameters: object(json!({ "window": window() }), target_props(), &["window"]),
        },
        ToolDef {
            name: "type_text",
            description: "Type text into a window, optionally into a control first (id/name). \\n is Enter. Naming a control \
                          lets it happen in the background where the app allows, without bringing the window to the front. \
                          replace=true sets a field's whole value instead of typing. real_keys=true always uses the \
                          keyboard: try it if the app didn't react to background text.",
            parameters: object(
                json!({ "window": window(), "text": { "type": "string" }, "replace": { "type": "boolean" }, "real_keys": { "type": "boolean" } }),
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
            description: "Real mouse click on a control (id/name), on text read by OCR (a t id from read_text, or text \
                          to find), or at x,y pixels of the window's latest screenshot. Prefer press; use click for \
                          canvases, custom-drawn apps and right-click menus.",
            parameters: object(
                json!({
                    "window": window(),
                    "text": { "type": "string", "description": "Text on screen to click, found by OCR: exact phrase first, then partial." },
                    "x": { "type": "number" }, "y": { "type": "number" },
                    "button": { "type": "string", "enum": ["left", "right", "middle"] },
                    "double": { "type": "boolean" }
                }),
                target_props(),
                &["window"],
            ),
        },
        ToolDef {
            name: "drag",
            description: "Drag with the real mouse from a control or point to another control or point, e.g. to move a \
                          calendar event, a file or a slider. Points are x,y pixels of the window's latest screenshot. \
                          to_window drops into another window (both points must be visible).",
            parameters: object(
                json!({
                    "window": window(),
                    "from_id": { "type": "string" }, "from_name": { "type": "string" },
                    "from_x": { "type": "number" }, "from_y": { "type": "number" },
                    "to_id": { "type": "string" }, "to_name": { "type": "string" },
                    "to_x": { "type": "number" }, "to_y": { "type": "number" },
                    "to_window": { "type": "string", "description": "Window to drop into, if not the same one; to_id/to_name/to_x/to_y refer to it." }
                }),
                json!({}),
                &["window"],
            ),
        },
        ToolDef {
            name: "draw",
            description: DRAW_DESCRIPTION,
            parameters: object(
                json!({
                    "window": window(),
                    "points": {
                        "type": "array",
                        "description": "One stroke: [[x, y], [x, y], ...], at least 2 points.",
                        "items": { "type": "array", "items": { "type": "number" }, "minItems": 2, "maxItems": 2 }
                    },
                    "strokes": {
                        "type": "array",
                        "description": STROKES_DESCRIPTION,
                        "items": {}
                    }
                }),
                json!({}),
                &["window"],
            ),
        },
        ToolDef {
            name: "clipboard",
            description: "Read the clipboard (text, a picture's size, or copied files), or write text, files (pasted as \
                          attachments or copies) or a picture from a file to it. Then paste with press_keys ctrl+v. \
                          Writing replaces what the user had copied.",
            parameters: object(
                json!({
                    "action": { "type": "string", "enum": ["read", "write"] },
                    "text": { "type": "string" },
                    "files": { "type": "array", "items": { "type": "string" }, "description": "Full paths." },
                    "image": { "type": "string", "description": "Full path of a .png or .jpg to copy as a picture." }
                }),
                json!({}),
                &["action"],
            ),
        },
        ToolDef {
            name: "scroll",
            description: "Scroll a list, page or document by steps in a direction, or jump with to: top, bottom, a \
                          percentage, or view (brings the control given by id or name into view, even if read_window \
                          didn't list it). Omit id/name to scroll the window's main area.",
            parameters: object(
                json!({
                    "window": window(),
                    "direction": { "type": "string", "enum": ["up", "down", "left", "right"] },
                    "amount": { "type": "integer", "description": "Steps, default 3." },
                    "to": { "type": "string", "description": "top, bottom, a percentage like 50, or view. Use instead of direction." }
                }),
                target_props(),
                &["window"],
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
            name: "wait_for",
            description: WAIT_FOR_DESCRIPTION,
            parameters: object(
                json!({
                    "window": window(),
                    "condition": { "type": "string", "enum": ["changes", "appears", "disappears", "enabled", "text", "window", "window_closed"] },
                    "text": { "type": "string", "description": "For condition text." },
                    "timeout_ms": { "type": "integer" },
                    "from_now": { "type": "boolean", "description": "For changes: compare with the window as it is now, not with the last read_window." }
                }),
                target_props(),
                &["window", "condition"],
            ),
        },
        ToolDef { name: "run_steps", description: RUN_STEPS_DESCRIPTION, parameters: run_steps_schema() },
        ToolDef {
            name: "screenshot",
            description: "Screenshot one window. Use only when read_window shows too little (images, canvases, custom-drawn apps).",
            parameters: object(
                json!({
                    "window": window(),
                    "max_side": { "type": "integer" },
                    "save_to": { "type": "string", "description": "Also save the full-size picture: a full .png/.jpg path or a folder. Never overwrites." }
                }),
                json!({}),
                &["window"],
            ),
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
    // Not `text`: type_text and wait_for use it for something else. Only click reads it as a target.
    Target { id: opt_s(args, "id"), name: opt_s(args, "name"), control_type: opt_s(args, "control_type"), text: None }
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
            "read_window" => text(s(args, "window").and_then(|w| {
                let offscreen = args.get("offscreen").and_then(Value::as_bool).unwrap_or(false);
                self.read_window(w, opt_u(args, "max_items").map(|v| v as usize), offscreen)
            })),
            "read_text" => text(s(args, "window").and_then(|w| self.read_text(w, opt_u(args, "max_items").map(|v| v as usize)))),
            "press" => text(s(args, "window").and_then(|w| self.press(w, target(args)))),
            "type_text" => text(s(args, "window").and_then(|w| {
                let replace = args.get("replace").and_then(Value::as_bool).unwrap_or(false);
                let real_keys = args.get("real_keys").and_then(Value::as_bool).unwrap_or(false);
                self.type_text(w, target(args), s(args, "text")?, replace, real_keys)
            })),
            "press_keys" => text(s(args, "window").and_then(|w| {
                self.press_keys(w, s(args, "keys")?, opt_u(args, "repeat").unwrap_or(1) as u32)
            })),
            "click" => text(s(args, "window").and_then(|w| {
                let point = args.get("x").and_then(Value::as_f64).zip(args.get("y").and_then(Value::as_f64));
                let double = args.get("double").and_then(Value::as_bool).unwrap_or(false);
                let t = Target { text: opt_s(args, "text"), ..target(args) };
                self.click(w, t, point, opt_s(args, "button"), double)
            })),
            "scroll" => text(s(args, "window").and_then(|w| {
                self.scroll(w, target(args), opt_s(args, "direction"), opt_u(args, "amount").unwrap_or(3) as u32, opt_s(args, "to"))
            })),
            "open_app" => text(s(args, "name").and_then(|n| self.open_app(n))),
            "close_window" => text(s(args, "window").and_then(|w| self.close_window(w))),
            "focus_window" => text(s(args, "window").and_then(|w| self.focus_window(w))),
            "drag" => text(s(args, "window").and_then(|w| {
                let t = |p: &str| Target { id: opt_s(args, &format!("{p}_id")), name: opt_s(args, &format!("{p}_name")), control_type: None, text: None };
                let pt = |p: &str| {
                    args.get(format!("{p}_x")).and_then(Value::as_f64).zip(args.get(format!("{p}_y")).and_then(Value::as_f64))
                };
                self.drag(w, t("from"), pt("from"), t("to"), pt("to"), opt_s(args, "to_window"))
            })),
            "draw" => text(s(args, "window").and_then(|w| {
                let strokes = draw_strokes(args.get("points"), args.get("strokes").and_then(Value::as_array).map(Vec::as_slice))?;
                self.draw(w, strokes)
            })),
            "clipboard" => text(s(args, "action").and_then(|a| {
                let files = args
                    .get("files")
                    .and_then(Value::as_array)
                    .map(|v| v.iter().filter_map(Value::as_str).map(str::to_string).collect())
                    .unwrap_or_default();
                let txt = args.get("text").and_then(Value::as_str).map(str::to_string);
                self.clipboard(a, txt, files, opt_s(args, "image"))
            })),
            "screenshot" => match s(args, "window").and_then(|w| self.screenshot(w, opt_u(args, "max_side").map(|v| v as u32), opt_s(args, "save_to"))) {
                Ok(shot) => ToolOutput { text: shot.text, jpeg: Some(shot.jpeg), is_error: false },
                Err(e) => ToolOutput { text: format!("{e:#}"), jpeg: None, is_error: true },
            },
            "run_steps" => self.run_steps(args),
            "wait_for" => text(s(args, "window").and_then(|w| {
                let cond = wait_condition(args)?;
                self.wait_for(w, cond, opt_u(args, "timeout_ms"))
            })),
            "wait" => {
                let ms = opt_u(args, "ms").unwrap_or(500).min(MAX_WAIT_MS);
                let end = std::time::Instant::now() + std::time::Duration::from_millis(ms);
                while std::time::Instant::now() < end && !stop::is_stopped() && !self.control.is_interrupted() {
                    let left = end.saturating_duration_since(std::time::Instant::now());
                    std::thread::sleep(left.min(std::time::Duration::from_millis(50)));
                }
                text(Ok(format!("waited {ms} ms")))
            }
            other => ToolOutput { text: format!("unknown tool \"{other}\""), jpeg: None, is_error: true },
        }
    }

    /// Runs `args.steps` in order and stops at the first failure, decline or stop.
    pub fn run_steps(&self, args: &Value) -> ToolOutput {
        let fail = |t: String| ToolOutput { text: t, jpeg: None, is_error: true };
        let Some(steps) = args.get("steps").and_then(Value::as_array) else {
            return fail("missing \"steps\": give a list of {\"tool\": ..., \"args\": {...}}".into());
        };
        if steps.is_empty() {
            return fail("\"steps\" is empty".into());
        }
        if steps.len() > MAX_STEPS {
            return fail(format!("too many steps ({}); at most {MAX_STEPS} per call", steps.len()));
        }
        // Check every step before running any, so a typo doesn't leave a task half done.
        for (i, step) in steps.iter().enumerate() {
            let name = step.get("tool").and_then(Value::as_str).unwrap_or("");
            if !STEP_TOOLS.contains(&name) {
                return fail(format!(
                    "step {}: \"{name}\" can't be used in run_steps (allowed: {}); nothing was run",
                    i + 1,
                    STEP_TOOLS.join(", ")
                ));
            }
            if step.get("args").is_some_and(|a| !a.is_object()) {
                return fail(format!("step {}: \"args\" must be an object; nothing was run", i + 1));
            }
        }
        let total = steps.len();
        let mut lines = Vec::with_capacity(total);
        // Mouse steps leave the pointer where they end until the last step, so hover menus stay open.
        let _hold = crate::input::hold_pointer();
        for (i, step) in steps.iter().enumerate() {
            let name = step["tool"].as_str().unwrap_or("");
            let empty = json!({});
            let step_args = step.get("args").unwrap_or(&empty);
            while self.control.is_paused() && !stop::is_stopped() && !self.control.is_interrupted() {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            if self.control.is_interrupted() {
                lines.push(format!("{}. {name}: not run, nor anything after it. Interrupted: the user said something new.", i + 1));
                return fail(lines.join("\n"));
            }
            if stop::is_stopped() {
                lines.push(format!("{}. {name}: not run. {}", i + 1, stop::STOPPED_MSG));
                return fail(lines.join("\n"));
            }
            let out = self.call_tool(name, step_args);
            let first = out.text.trim_end();
            lines.push(format!("{}. {name}: {first}", i + 1));
            let declined = out.text.starts_with("The user declined");
            if out.is_error || declined {
                let why = if declined { "the user declined it" } else { "it failed" };
                let rest = total - i - 1;
                if rest > 0 {
                    lines.push(format!("Stopped at step {} of {total} because {why}; the {rest} step(s) after it didn't run.", i + 1));
                } else {
                    lines.push(format!("Step {} of {total} (the last) {}.", i + 1, if declined { "was declined" } else { "failed" }));
                }
                return ToolOutput { text: lines.join("\n"), jpeg: None, is_error: out.is_error };
            }
        }
        lines.push(format!("All {total} steps done."));
        ToolOutput { text: lines.join("\n"), jpeg: None, is_error: false }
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
        assert_eq!(defs.len(), 17);
        for d in &defs {
            assert_eq!(d.parameters["type"], "object", "{}", d.name);
            for r in d.parameters["required"].as_array().unwrap() {
                assert!(d.parameters["properties"].get(r.as_str().unwrap()).is_some(), "{} requires undefined {r}", d.name);
            }
        }
    }
}
