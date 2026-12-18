//! winpilot-mcp: an MCP server (stdio) that lets AI agents see and control Windows apps.
//! stdout carries the MCP protocol; logs go to stderr.

use rmcp::{
    ServerHandler, ServiceExt,
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{CallToolResult, ContentBlock, ServerCapabilities, ServerConfig},
    schemars, tool, tool_handler, tool_router,
};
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
    /// false (default): type with the keyboard at the cursor; the window comes to the front.
    #[serde(default)]
    replace: bool,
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
        Self { engine, tool_router: Self::tool_router() }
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
                       Ids are valid until the next read_window of that window. Read again after the UI changes.",
        annotations(read_only_hint = true)
    )]
    async fn read_window(&self, Parameters(a): Parameters<ReadWindowArgs>) -> CallToolResult {
        let e = self.engine.clone();
        call(move || e.read_window(a.window, a.max_items)).await
    }

    #[tool(
        description = "Press a control (button, menu item, checkbox, tab, list item, link) by id or name. \
                       Uses UI Automation without moving the mouse; falls back to a real click. \
                       Controls named Delete/Pay/Send/Submit ask the user first."
    )]
    async fn press(&self, Parameters(a): Parameters<PressArgs>) -> CallToolResult {
        let e = self.engine.clone();
        let t = Target { id: a.id, name: a.name, control_type: a.control_type };
        call(move || e.press(a.window, t)).await
    }

    #[tool(
        description = "Type text into a window, optionally into a specific control. Keyboard typing brings the \
                       window to the front and stops if focus moves or the user presses Esc twice. \
                       replace=true sets a field's whole value directly instead. Password fields ask the user first."
    )]
    async fn type_text(&self, Parameters(a): Parameters<TypeTextArgs>) -> CallToolResult {
        let e = self.engine.clone();
        let t = Target { id: a.id, name: a.name, control_type: a.control_type };
        call(move || e.type_text(a.window, t, a.text, a.replace)).await
    }

    #[tool(description = "Bring a window to the front (restores it if minimized).")]
    async fn focus_window(&self, Parameters(a): Parameters<FocusWindowArgs>) -> CallToolResult {
        let e = self.engine.clone();
        call(move || e.focus_window(a.window)).await
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for WinPilot {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build()).with_instructions(
            "winpilot controls Windows apps. Typical flow: list_windows, read_window, then press or type_text \
             using ids from the read. Prefer ids and press over clicks. Read the window again after it changes. \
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
