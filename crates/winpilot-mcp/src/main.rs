//! winpilot-mcp: an MCP server (stdio) that lets AI agents see and control Windows apps.
//! stdout carries the MCP protocol; logs go to stderr.

use rmcp::{
    ServerHandler, ServiceExt,
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig},
    schemars, tool, tool_handler, tool_router,
};
use base64::Engine as _;
use serde::Deserialize;
use winpilot_core::{Config, Engine, Target};

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct ListWindowsArgs {
    /// Only windows whose title or process name contains this text.
    filter: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct ReadWindowArgs {
    /// Window to read: a handle like 0x1A2B from list_windows, a process name (notepad), or title text.
    window: String,
    /// Most controls to list (default 400).
    max_items: Option<usize>,
    /// Also list controls scrolled out of view (marked [off screen]), such as fields further down a web page.
    #[serde(default)]
    offscreen: bool,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct ReadTextArgs {
    /// Window to read: a handle like 0x1A2B from list_windows, a process name (notepad), or title text.
    window: String,
    /// Most phrases to list (default 400).
    max_items: Option<usize>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct PressArgs {
    /// Window: a handle like 0x1A2B, a process name, or title text.
    window: String,
    /// Control id from the last read_window of this window, like e12. Preferred over name.
    id: Option<String>,
    /// Control name, when you have no id. Exact match first, then partial.
    name: Option<String>,
    /// Narrows a name search to one control type, like Button, MenuItem, TabItem, ListItem.
    control_type: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct TypeTextArgs {
    /// Window: a handle like 0x1A2B, a process name, or title text.
    window: String,
    /// Text to type. \n presses Enter, \t presses Tab.
    text: String,
    /// Control to type into (id from read_window, like e5). Omit to type where the focus already is.
    id: Option<String>,
    /// Control name to type into, when you have no id.
    name: Option<String>,
    /// Narrows a name search to one control type, like Edit or Document.
    control_type: Option<String>,
    /// true: replace the control's whole value directly, without the keyboard (needs id or name).
    /// false (default): type at the cursor.
    #[serde(default)]
    replace: bool,
    /// true: always press real keys in the front window. Try it if the app didn't react to text
    /// typed in the background.
    #[serde(default)]
    real_keys: bool,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct PressKeysArgs {
    /// Window to send keys to (it comes to the front): handle, process name, or title text.
    window: String,
    /// Keys or shortcuts, separated by spaces or commas: "enter", "ctrl+s", "ctrl+a delete",
    /// "alt+f4", "shift+tab", "f5", "down down enter". Use type_text for ordinary text.
    keys: String,
    /// Repeat the whole sequence this many times (default 1, max 50).
    repeat: Option<u32>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct ClickArgs {
    /// Window: a handle like 0x1A2B, a process name, or title text.
    window: String,
    /// Control id from read_window (like e12). Prefer press for buttons; click is for things press can't do.
    id: Option<String>,
    /// Control name, when you have no id.
    name: Option<String>,
    /// Narrows a name search to one control type.
    control_type: Option<String>,
    /// Text on screen to click, found by OCR (exact phrase first, then partial). Or pass a t id from read_text as id.
    text: Option<String>,
    /// X in pixels of this window's latest screenshot (use with y instead of id/name).
    x: Option<f64>,
    /// Y in pixels of this window's latest screenshot.
    y: Option<f64>,
    /// left (default), right, or middle.
    button: Option<String>,
    /// Double-click.
    #[serde(default)]
    double: bool,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct ScrollArgs {
    /// Window: a handle like 0x1A2B, a process name, or title text.
    window: String,
    /// up, down, left or right.
    direction: Option<String>,
    /// Steps to scroll (default 3, max 50).
    amount: Option<u32>,
    /// Jump instead of stepping: "top", "bottom", a percentage like "50", or "view" to bring the
    /// control given by id or name into view (works for controls read_window didn't list because
    /// they're off screen).
    to: Option<String>,
    /// Control to scroll, or to bring into view with to="view" (id from read_window). Omit to
    /// scroll the window's main scrollable area.
    id: Option<String>,
    /// Control name to scroll, when you have no id.
    name: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct OpenAppArgs {
    /// App name as in the Start menu ("Calculator", "Paint", "Microsoft Edge"), or a program like "notepad.exe".
    name: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct ScreenshotArgs {
    /// Window: a handle like 0x1A2B, a process name, or title text.
    window: String,
    /// Longest side of the image in pixels (default 1280, 200-2560). Smaller is cheaper.
    max_side: Option<u32>,
    /// Also save the full-size picture: a full path ending in .png or .jpg, or a folder (a name is
    /// made up). Never overwrites an existing file.
    save_to: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct DragArgs {
    /// Window to drag in: a handle like 0x1A2B, a process name, or title text.
    window: String,
    /// Control to drag, by id from read_window.
    from_id: Option<String>,
    /// Control to drag, by name.
    from_name: Option<String>,
    /// Start X in pixels of this window's latest screenshot (with from_y).
    from_x: Option<f64>,
    /// Start Y in pixels of this window's latest screenshot.
    from_y: Option<f64>,
    /// Control to drop on, by id (in to_window if given).
    to_id: Option<String>,
    /// Control to drop on, by name.
    to_name: Option<String>,
    /// Drop X in pixels of the latest screenshot of the drop window (with to_y).
    to_x: Option<f64>,
    /// Drop Y in pixels of the latest screenshot of the drop window.
    to_y: Option<f64>,
    /// Another window to drop into; both points must be visible on screen.
    to_window: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct DrawArgs {
    /// Window to draw in: a handle like 0x1A2B, a process name, or title text.
    window: String,
    /// One stroke as [[x, y], [x, y], ...] in pixels of this window's latest screenshot, at least 2
    /// points. Repeat the first point at the end to close a shape.
    points: Option<Vec<[f64; 2]>>,
    /// Several strokes drawn in order, each either [[x, y], ...] or a shape: {"circle": [cx, cy, r]},
    /// {"ellipse": [cx, cy, rx, ry]}, {"arc": [cx, cy, r, from, to]} (degrees, 0 = right, 90 = up), or
    /// {"curve": [[x, y], ...]} (a smooth line through the points; add "closed": true to join the
    /// ends). At most 200 strokes.
    strokes: Option<Vec<serde_json::Value>>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct ClipboardArgs {
    /// "read" or "write".
    action: String,
    /// For write: text to copy.
    text: Option<String>,
    /// For write: full paths of files to copy, as Explorer does; pasting then attaches or copies them.
    #[serde(default)]
    files: Vec<String>,
    /// For write: full path of a .png or .jpg to copy as a picture.
    image: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct FocusWindowArgs {
    /// Window: a handle like 0x1A2B, a process name, or title text.
    window: String,
}

#[derive(Clone)]
struct WinPilot {
    engine: Engine,
    tool_router: ToolRouter<Self>,
}

/// Runs a blocking engine call off the async runtime and turns it into a tool result.
async fn call(f: impl FnOnce() -> anyhow::Result<String> + Send + 'static) -> CallToolResult {
    match tokio::task::spawn_blocking(f).await {
        Ok(Ok(text)) => CallToolResult::success(vec![ContentBlock::text(text)]),
        Ok(Err(e)) => CallToolResult::error(vec![ContentBlock::text(format!("{e:#}"))]),
        Err(e) => CallToolResult::error(vec![ContentBlock::text(format!("internal error: {e}"))]),
    }
}

#[tool_router]
impl WinPilot {
    fn new(engine: Engine) -> Self {
        Self { engine, tool_router: Self::tool_router() + Self::steps_router() }
    }

    #[tool(
        description = "List open windows (front-most first): handle, process, title, position or [minimized]. Start here.",
        annotations(read_only_hint = true)
    )]
    async fn list_windows(&self, Parameters(a): Parameters<ListWindowsArgs>) -> CallToolResult {
        let e = self.engine.clone();
        call(move || e.list_windows(a.filter)).await
    }

    #[tool(
        description = "Read a window's controls as text: an indented outline of buttons, menus, fields, \
                       lists and their values, each with an id like e12 to use with press and type_text. \
                       Ids are valid until the next read_window of that window. Read again after the UI changes. \
                       Off-screen controls are left out unless offscreen=true; the result says which lists and panes scroll.",
        annotations(read_only_hint = true)
    )]
    async fn read_window(&self, Parameters(a): Parameters<ReadWindowArgs>) -> CallToolResult {
        let e = self.engine.clone();
        call(move || e.read_window(a.window, a.max_items, a.offscreen)).await
    }

    #[tool(
        description = "Read the text shown in a window with Windows' built-in OCR, as phrases with ids like t3 \
                       that click accepts (click id=\"t3\"). For apps whose controls read_window can't see: \
                       custom-drawn apps, games, remote desktops, pictures. Works on covered windows. OCR can \
                       misread; prefer read_window when it lists controls.",
        annotations(read_only_hint = true)
    )]
    async fn read_text(&self, Parameters(a): Parameters<ReadTextArgs>) -> CallToolResult {
        let e = self.engine.clone();
        call(move || e.read_text(a.window, a.max_items)).await
    }

    #[tool(
        description = "Press a control (button, menu item, checkbox, tab, list item, link) by id or name. \
                       Uses UI Automation without moving the mouse; falls back to a real click. \
                       Controls named Delete/Pay/Send/Submit ask the user first."
    )]
    async fn press(&self, Parameters(a): Parameters<PressArgs>) -> CallToolResult {
        let e = self.engine.clone();
        let t = Target { id: a.id, name: a.name, control_type: a.control_type, text: None };
        call(move || e.press(a.window, t)).await
    }

    #[tool(
        description = "Type text into a window, optionally into a specific control. Naming a control lets it happen in the \
                       background where the app allows; otherwise real keys are used, which brings the window to the \
                       front and stops if focus moves or the user presses Esc twice. \
                       replace=true sets a field's whole value directly instead. Password fields ask the user first."
    )]
    async fn type_text(&self, Parameters(a): Parameters<TypeTextArgs>) -> CallToolResult {
        let e = self.engine.clone();
        let t = Target { id: a.id, name: a.name, control_type: a.control_type, text: None };
        call(move || e.type_text(a.window, t, a.text, a.replace, a.real_keys)).await
    }

    #[tool(description = "Bring a window to the front (restores it if minimized).")]
    async fn focus_window(&self, Parameters(a): Parameters<FocusWindowArgs>) -> CallToolResult {
        let e = self.engine.clone();
        call(move || e.focus_window(a.window)).await
    }

    #[tool(
        description = "Press keys or shortcuts in a window: enter, esc, tab, arrows, f1-f24, ctrl+s, alt+f4, \
                       ctrl+shift+n and so on, in sequence. The window comes to the front first. Outside text \
                       fields, keys matching a confirm word (like delete) ask the user first."
    )]
    async fn press_keys(&self, Parameters(a): Parameters<PressKeysArgs>) -> CallToolResult {
        let e = self.engine.clone();
        call(move || e.press_keys(a.window, a.keys, a.repeat.unwrap_or(1))).await
    }

    #[tool(
        description = "Click with the real mouse: a control by id/name, text found by OCR (text, or a t id from \
                       read_text), or x,y in pixels of the window's latest screenshot. Supports right and double clicks. Moves the pointer briefly, then puts it back. \
                       Prefer press for buttons and menus; use click for canvases, custom-drawn apps and context menus."
    )]
    async fn click(&self, Parameters(a): Parameters<ClickArgs>) -> CallToolResult {
        let e = self.engine.clone();
        let t = Target { id: a.id, name: a.name, control_type: a.control_type, text: a.text };
        let point = a.x.zip(a.y);
        call(move || e.click(a.window, t, point, a.button, a.double)).await
    }

    #[tool(
        description = "Drag with the real mouse from a control (from_id/from_name) or point (from_x, from_y in \
                       screenshot pixels) to another control or point, e.g. to move a calendar event, a file, a \
                       slider or a card. to_window drops into another window; both points must be visible. Moves \
                       the pointer, then puts it back."
    )]
    async fn drag(&self, Parameters(a): Parameters<DragArgs>) -> CallToolResult {
        let e = self.engine.clone();
        let from = Target { id: a.from_id, name: a.from_name, control_type: None, text: None };
        let to = Target { id: a.to_id, name: a.to_name, control_type: None, text: None };
        call(move || e.drag(a.window, from, a.from_x.zip(a.from_y), to, a.to_x.zip(a.to_y), a.to_window)).await
    }

    #[tool(
        description = "Draw with the real mouse: each stroke holds the left button down along its points, e.g. \
                       lines, curves and shapes on a canvas, or a signature. Points are pixels of the window's latest \
                       screenshot. Give one stroke as points, or many in strokes (faster: one call), where a stroke \
                       can also be a circle, ellipse, arc or smooth curve. The app's own pen or brush decides how it \
                       looks. Moves the pointer, then puts it back."
    )]
    async fn draw(&self, Parameters(a): Parameters<DrawArgs>) -> CallToolResult {
        let e = self.engine.clone();
        let points = a.points.map(|p| serde_json::json!(p));
        let strokes = match winpilot_core::tools::draw_strokes(points.as_ref(), a.strokes.as_deref()) {
            Ok(s) => s,
            Err(err) => return CallToolResult::error(vec![ContentBlock::text(err.to_string())]),
        };
        call(move || e.draw(a.window, strokes)).await
    }

    #[tool(
        description = "Read the clipboard (its text, a picture's size, or the copied files), or write to it: text, \
                       files (pasting then attaches or copies them, e.g. into a chat or email) or a picture from a \
                       .png/.jpg file. Paste with press_keys ctrl+v. Writing replaces what the user had copied. \
                       Content apps mark private, like passwords, isn't read."
    )]
    async fn clipboard(&self, Parameters(a): Parameters<ClipboardArgs>) -> CallToolResult {
        let e = self.engine.clone();
        call(move || e.clipboard(a.action, a.text, a.files, a.image)).await
    }

    #[tool(
        description = "Scroll a list, page or document up/down/left/right by steps, or jump with to: top, bottom, \
                       a percentage, or view (brings a control into view by id or name). Uses UI Automation \
                       scrolling when available, otherwise the mouse wheel, and says when nothing moved. \
                       Read the window again afterwards."
    )]
    async fn scroll(&self, Parameters(a): Parameters<ScrollArgs>) -> CallToolResult {
        let e = self.engine.clone();
        let t = Target { id: a.id, name: a.name, control_type: None, text: None };
        call(move || e.scroll(a.window, t, a.direction, a.amount.unwrap_or(3), a.to)).await
    }

    #[tool(
        description = "Open an app by its Start-menu name (Calculator, Paint, Microsoft Edge, Settings) or a program \
                       like notepad.exe. Returns the new window when one appears."
    )]
    async fn open_app(&self, Parameters(a): Parameters<OpenAppArgs>) -> CallToolResult {
        let e = self.engine.clone();
        call(move || e.open_app(a.name)).await
    }

    #[tool(description = "Close a window, like clicking its X. The app may ask to save; read_window shows that dialog.")]
    async fn close_window(&self, Parameters(a): Parameters<FocusWindowArgs>) -> CallToolResult {
        let e = self.engine.clone();
        call(move || e.close_window(a.window)).await
    }

    #[tool(
        description = "Screenshot one window as a JPEG (works even if it's partly covered). Use when read_window \
                       shows too little, e.g. custom-drawn apps, images, canvases. Costs more tokens than read_window. \
                       save_to also saves the full-size picture to a file, e.g. to attach it somewhere.",
        annotations(read_only_hint = true)
    )]
    async fn screenshot(&self, Parameters(a): Parameters<ScreenshotArgs>) -> CallToolResult {
        let e = self.engine.clone();
        match tokio::task::spawn_blocking(move || e.screenshot(a.window, a.max_side, a.save_to)).await {
            Ok(Ok(shot)) => CallToolResult::success(vec![
                ContentBlock::image(base64::engine::general_purpose::STANDARD.encode(&shot.jpeg), "image/jpeg"),
                ContentBlock::text(shot.text),
            ]),
            Ok(Err(err)) => CallToolResult::error(vec![ContentBlock::text(format!("{err:#}"))]),
            Err(err) => CallToolResult::error(vec![ContentBlock::text(format!("internal error: {err}"))]),
        }
    }
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct Step {
    /// press, type_text, press_keys, click, drag, draw, scroll, open_app, focus_window, close_window, clipboard, list_windows,
    /// read_window, read_text, or wait.
    tool: String,
    /// The same arguments that tool takes; for wait, {"ms": 500}.
    #[serde(default)]
    args: Option<serde_json::Map<String, serde_json::Value>>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct RunStepsArgs {
    /// Actions to run in order (at most 25).
    steps: Vec<Step>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct WaitForArgs {
    /// Window handle (0x1A2B), process name or title text. For condition "window", the window to wait for.
    window: String,
    /// changes, appears, disappears, enabled, text, window or window_closed.
    condition: String,
    /// Control id from the last read_window (appears/disappears/enabled, or the area to watch for changes).
    id: Option<String>,
    /// Control name (appears/disappears/enabled, or the area to watch for changes).
    name: Option<String>,
    /// Narrows a name, like Button, Edit, ListItem.
    control_type: Option<String>,
    /// For condition "text": text to wait for (case-insensitive).
    text: Option<String>,
    /// Give up after this long; default 10000, max 300000.
    timeout_ms: Option<u64>,
    /// For "changes": compare with the window as it is now, not with the last read_window.
    from_now: Option<bool>,
}

#[tool_router(router = steps_router)]
impl WinPilot {
    #[tool(description = "Wait until something happens in a window instead of reading it again and again. \
        condition: changes (anything in the window changes; returns only new and removed controls, with fresh ids), \
        appears / disappears / enabled (a control by name or id), text (text shows up anywhere), \
        window (a window matching `window` opens), window_closed. Checks 4 times a second; timeout_ms defaults \
        to 10000 (max 300000). A timeout is an error.",
        annotations(read_only_hint = true))]
    async fn wait_for(&self, Parameters(a): Parameters<WaitForArgs>) -> CallToolResult {
        let e = self.engine.clone();
        let args = serde_json::to_value(serde_json::json!({
            "condition": a.condition, "id": a.id, "name": a.name, "control_type": a.control_type,
            "text": a.text, "from_now": a.from_now,
        }))
        .unwrap_or_default();
        call(move || {
            let cond = winpilot_core::tools::wait_condition(&args)?;
            e.wait_for(a.window, cond, a.timeout_ms)
        })
        .await
    }

    #[tool(
        description = "Run several actions in one call, in order, to save round trips: e.g. open_app, wait, \
                       type_text, press_keys. Each step is {\"tool\": name, \"args\": {...}} with that tool's args; \
                       wait takes {\"ms\": 500}. Between steps the pointer stays where the last click left it, \
                       so a menu or colour palette that opens on hover stays open for the next click (it goes back \
                       at the end). Stops at the first step that fails, is declined by the user, or \
                       is stopped with Esc twice. A read_window step makes new ids, so put it last."
    )]
    async fn run_steps(&self, Parameters(a): Parameters<RunStepsArgs>) -> CallToolResult {
        let e = self.engine.clone();
        let steps: Vec<serde_json::Value> = a
            .steps
            .into_iter()
            .map(|s| serde_json::json!({ "tool": s.tool, "args": s.args.unwrap_or_default() }))
            .collect();
        let args = serde_json::json!({ "steps": steps });
        match tokio::task::spawn_blocking(move || e.run_steps(&args)).await {
            Ok(out) if out.is_error => CallToolResult::error(vec![ContentBlock::text(out.text)]),
            Ok(out) => CallToolResult::success(vec![ContentBlock::text(out.text)]),
            Err(err) => CallToolResult::error(vec![ContentBlock::text(format!("internal error: {err}"))]),
        }
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for WinPilot {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("winpilot", env!("CARGO_PKG_VERSION")))
            .with_instructions(
            "winpilot controls Windows apps. Typical flow: list_windows (or open_app), read_window, then press, \
             type_text or press_keys using ids from the read; use run_steps to do several actions in one call. Prefer read_window and press. When the controls \
             can't be read, read_text reads the window's text by OCR (click its t ids), or use screenshot and click with x,y. Read the window again after it changes. \
             If a result says the user stopped or declined, stop and ask the user.",
        )
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("WINPILOT_LOG").unwrap_or_else(|_| "info".into()),
        )
        .init();
    let (config, warning) = Config::load();
    if let Some(w) = warning {
        tracing::warn!("{w}");
    }
    let engine = Engine::start(config)?;
    let service = WinPilot::new(engine).serve(rmcp::transport::stdio()).await?;
    service.waiting().await?;
    Ok(())
}
