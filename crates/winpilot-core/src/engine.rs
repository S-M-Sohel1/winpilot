//! The engine: one COM thread that owns UI Automation and runs every action in order.

use crate::config::Config;
use crate::uia::{self, Pressed};
use crate::win::{self, WindowInfo};
use crate::{input, log, stop};
use anyhow::{Context as _, Result, anyhow, bail};
use serde_json::json;
use std::fmt::Write as _;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx};
use windows::Win32::UI::Accessibility::{CUIAutomation, IUIAutomation, IUIAutomationElement, IUIAutomationTreeWalker};
use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext};
use windows::Win32::UI::WindowsAndMessaging::{
    GetWindowThreadProcessId, IDYES, MB_DEFBUTTON2, MB_ICONWARNING, MB_SETFOREGROUND, MB_SYSTEMMODAL, MB_TOPMOST, MB_YESNO, MessageBoxW,
};
use windows::core::HSTRING;

/// Which control to act on: an `id` from the last `read_window` of that window, or a `name`
/// (exact match preferred, then partial), optionally narrowed by control type.
#[derive(Debug, Clone, Default)]
pub struct Target {
    pub id: Option<String>,
    pub name: Option<String>,
    pub control_type: Option<String>,
}

impl Target {
    fn is_empty(&self) -> bool {
        self.id.is_none() && self.name.is_none()
    }
}

type Job = Box<dyn FnOnce(&mut Ctx) + Send>;

/// Handle to the engine thread. Cheap to clone; methods block until the action finishes.
#[derive(Clone)]
pub struct Engine {
    tx: mpsc::Sender<Job>,
}

impl Engine {
    pub fn start(config: Config) -> Result<Self> {
        unsafe {
            // Physical pixels everywhere, so element rectangles match the mouse.
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        }
        stop::start_hook();
        let (tx, rx) = mpsc::channel::<Job>();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<()>>();
        std::thread::Builder::new().name("winpilot-uia".into()).spawn(move || {
            let ctx = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok() }
                .context("COM init failed")
                .and_then(|_| Ctx::new(config));
            match ctx {
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                }
                Ok(mut c) => {
                    let _ = ready_tx.send(Ok(()));
                    for job in rx {
                        if catch_unwind(AssertUnwindSafe(|| job(&mut c))).is_err() {
                            tracing::error!("an action panicked; engine continues");
                        }
                    }
                }
            }
        })?;
        ready_rx.recv().map_err(|_| anyhow!("engine thread died during start"))??;
        Ok(Self { tx })
    }

    fn run<R: Send + 'static>(&self, f: impl FnOnce(&mut Ctx) -> Result<R> + Send + 'static) -> Result<R> {
        let (rtx, rrx) = mpsc::channel();
        self.tx
            .send(Box::new(move |c| {
                let _ = rtx.send(f(c));
            }))
            .map_err(|_| anyhow!("engine stopped"))?;
        rrx.recv().map_err(|_| anyhow!("the action crashed; try again"))?
    }

    /// Open windows, one per line, front-most first. `filter` matches title or process.
    pub fn list_windows(&self, filter: Option<String>) -> Result<String> {
        self.run(move |c| c.list_windows(filter.as_deref()))
    }

    /// The window's controls as an indented outline with ids like `e12`.
    pub fn read_window(&self, window: String, max_items: Option<usize>) -> Result<String> {
        self.run(move |c| c.read_window(&window, max_items))
    }

    /// Presses a button, menu item, checkbox, tab, list item and so on.
    pub fn press(&self, window: String, target: Target) -> Result<String> {
        self.run(move |c| c.press(&window, &target))
    }

    /// Types text into the window, optionally into a specific control first.
    pub fn type_text(&self, window: String, target: Target, text: String, replace: bool) -> Result<String> {
        self.run(move |c| c.type_text(&window, &target, &text, replace))
    }

    /// Brings a window to the front.
    pub fn focus_window(&self, window: String) -> Result<String> {
        self.run(move |c| c.focus_window(&window))
    }
}

pub struct Ctx {
    auto: IUIAutomation,
    walker: IUIAutomationTreeWalker,
    config: Config,
    cache_hwnd: isize,
    cache: Vec<IUIAutomationElement>,
}

const MAX_WALK: usize = 5000;

impl Ctx {
    fn new(config: Config) -> Result<Self> {
        let auto: IUIAutomation = unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)? };
        let walker = unsafe { auto.ControlViewWalker()? };
        Ok(Self { auto, walker, config, cache_hwnd: 0, cache: Vec::new() })
    }

    fn log(&self, action: &str, detail: serde_json::Value) {
        log::action(self.config.log_actions, action, detail);
    }

    /// Resolves a window and refuses blocked ones.
    fn window(&self, spec: &str) -> Result<WindowInfo> {
        let w = win::resolve(spec)?;
        if self.config.is_blocked(&w.process) {
            bail!("{} is on the user's block list; winpilot will not read or control it", w.process);
        }
        Ok(w)
    }

    fn check_not_stopped(&self) -> Result<()> {
        if stop::is_stopped() {
            bail!(stop::STOPPED_MSG);
        }
        Ok(())
    }

    fn confirm(&self, message: &str) -> bool {
        let r = unsafe {
            MessageBoxW(
                None,
                &HSTRING::from(message),
                &HSTRING::from("winpilot: allow this action?"),
                MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2 | MB_TOPMOST | MB_SETFOREGROUND | MB_SYSTEMMODAL,
            )
        };
        r == IDYES
    }

    fn list_windows(&self, filter: Option<&str>) -> Result<String> {
        let f = filter.map(str::to_lowercase);
        let mut out = String::new();
        for w in win::list() {
            if self.config.is_blocked(&w.process) {
                continue;
            }
            if let Some(f) = &f
                && !w.title.to_lowercase().contains(f)
                && !w.process.to_lowercase().contains(f)
            {
                continue;
            }
            let _ = writeln!(out, "{}", w.summary());
        }
        if out.is_empty() {
            out.push_str("no matching windows");
        }
        Ok(out)
    }

    fn root(&self, w: &WindowInfo) -> Result<IUIAutomationElement> {
        unsafe { self.auto.ElementFromHandle(w.handle()) }
            .map_err(|e| anyhow!("can't read {} (it may run as administrator): {e}", w.process))
    }

    fn read_window(&mut self, spec: &str, max_items: Option<usize>) -> Result<String> {
        let w = self.window(spec)?;
        let root = self.root(&w)?;
        let max = max_items.unwrap_or(self.config.max_read_items).clamp(1, 5000);
        let mut lines = String::new();
        let mut cache = Vec::new();
        let mut truncated = false;
        // Indent by listed ancestors only; unnamed layout panes stay invisible.
        let mut indent_at_depth: Vec<usize> = vec![0];
        uia::walk(&self.walker, &root, MAX_WALK, |e, n, depth| {
            indent_at_depth.truncate(depth + 1);
            let indent = *indent_at_depth.last().unwrap_or(&0);
            if depth > 0 && n.offscreen {
                return false;
            }
            let val = uia::value(e, n, 200);
            let listed = depth > 0 && (!n.name.trim().is_empty() || uia::is_interactive(n.ctype) || val.is_some());
            if listed {
                if cache.len() >= max {
                    truncated = true;
                    return false;
                }
                cache.push(e.clone());
                let _ = write!(lines, "{}e{} {}", "  ".repeat(indent), cache.len(), uia::type_name(n.ctype));
                if !n.name.trim().is_empty() {
                    let _ = write!(lines, " \"{}\"", uia::clip(n.name.trim(), 120));
                }
                if !n.automation_id.is_empty() && n.automation_id.len() <= 60 && !n.automation_id.chars().all(|c| c.is_ascii_digit()) {
                    let _ = write!(lines, " #{}", n.automation_id);
                }
                if let Some(v) = val {
                    let _ = write!(lines, " value=\"{v}\"");
                }
                if n.password {
                    lines.push_str(" [password]");
                }
                if !n.enabled {
                    lines.push_str(" [disabled]");
                }
                lines.push('\n');
            }
            indent_at_depth.push(if listed { indent + 1 } else { indent });
            true
        });
        self.cache_hwnd = w.hwnd;
        self.cache = cache;
        self.log("read_window", json!({ "window": w.summary(), "items": self.cache.len() }));
        let mut out = format!("window {}\n", w.summary());
        if self.cache.is_empty() {
            out.push_str("(no readable controls: the app may draw its own UI. A screenshot tool is planned.)\n");
        }
        out.push_str(&lines);
        if truncated {
            let _ = writeln!(out, "… stopped at {max} items; pass a larger max_items to see more");
        }
        Ok(out)
    }

    fn find(&mut self, w: &WindowInfo, t: &Target) -> Result<IUIAutomationElement> {
        if let Some(id) = &t.id {
            let idx: usize = id
                .trim()
                .trim_start_matches(['e', 'E'])
                .parse()
                .map_err(|_| anyhow!("bad id \"{id}\"; ids look like e12"))?;
            if self.cache_hwnd != w.hwnd {
                bail!("ids belong to the last read_window of this window; call read_window first");
            }
            let e = self
                .cache
                .get(idx.wrapping_sub(1))
                .ok_or_else(|| anyhow!("no {id} in the last read_window"))?
                .clone();
            uia::node(&e).map_err(|_| anyhow!("{id} is gone (the window changed); call read_window again"))?;
            return Ok(e);
        }
        let name = t.name.as_deref().unwrap_or("").trim().to_lowercase();
        let want_type = t.control_type.as_deref().map(str::to_lowercase);
        let root = self.root(w)?;
        let mut exact: Vec<IUIAutomationElement> = Vec::new();
        let mut partial: Vec<IUIAutomationElement> = Vec::new();
        uia::walk(&self.walker, &root, MAX_WALK, |e, n, depth| {
            if depth > 0 && n.offscreen {
                return false;
            }
            let type_ok = want_type.as_ref().is_none_or(|t| uia::type_name(n.ctype).to_lowercase() == *t);
            let nm = n.name.trim().to_lowercase();
            if depth > 0 && type_ok && !nm.is_empty() {
                if nm == name {
                    exact.push(e.clone());
                } else if nm.contains(&name) {
                    partial.push(e.clone());
                }
            }
            true
        });
        exact.into_iter().chain(partial).next().ok_or_else(|| {
            anyhow!("no control named \"{}\" in {}; call read_window to see the controls", t.name.as_deref().unwrap_or(""), w.process)
        })
    }

    fn press(&mut self, spec: &str, t: &Target) -> Result<String> {
        self.check_not_stopped()?;
        if t.is_empty() {
            bail!("give an id (from read_window) or a name");
        }
        let w = self.window(spec)?;
        let e = self.find(&w, t)?;
        let n = uia::node(&e)?;
        let label = format!("{} \"{}\"", uia::type_name(n.ctype), n.name.trim());
        if !n.enabled {
            bail!("{label} is disabled");
        }
        if let Some(word) = self.config.risky_word(&n.name) {
            let ok = self.confirm(&format!(
                "An AI agent wants to press {label} in {} (\"{}\").\n\nThis matches the confirm word \"{word}\". Allow it?",
                w.process, w.title
            ));
            self.log("confirm", json!({ "window": w.summary(), "control": label, "allowed": ok }));
            if !ok {
                return Ok(format!("The user declined pressing {label}. Don't retry unless they ask."));
            }
        }
        self.check_not_stopped()?;
        let how = match uia::press(&e)? {
            Pressed::Done(how) => how.to_string(),
            Pressed::NeedsClick => {
                if !win::bring_to_front(w.handle()) {
                    bail!("{label} has no press action and the window couldn't be brought to the front for a click");
                }
                let r = uia::node(&e)?.rect;
                if r.right <= r.left || r.bottom <= r.top {
                    bail!("{label} has no press action and no on-screen position");
                }
                input::click((r.left + r.right) / 2, (r.top + r.bottom) / 2)?;
                "clicked with the mouse".to_string()
            }
        };
        self.log("press", json!({ "window": w.summary(), "control": label, "how": how }));
        Ok(format!("{how} {label} in {}", w.process))
    }

    fn type_text(&mut self, spec: &str, t: &Target, text: &str, replace: bool) -> Result<String> {
        self.check_not_stopped()?;
        let w = self.window(spec)?;
        let target = if t.is_empty() { None } else { Some(self.find(&w, t)?) };
        let label = match &target {
            Some(e) => {
                let n = uia::node(e)?;
                format!("{} \"{}\"", uia::type_name(n.ctype), n.name.trim())
            }
            None => "the focused control".to_string(),
        };

        if replace {
            let e = target.as_ref().ok_or_else(|| anyhow!("replace=true needs an id or name"))?;
            self.guard_password(&w, e, &label)?;
            uia::set_value(e, text)?;
            self.log("set_value", json!({ "window": w.summary(), "control": label, "chars": text.chars().count() }));
            return Ok(format!("set {label} to the text ({} chars)", text.chars().count()));
        }

        if !win::bring_to_front(w.handle()) {
            bail!("couldn't bring {} to the front to type; ask the user to click it", w.process);
        }
        if let Some(e) = &target {
            unsafe { e.SetFocus() }.map_err(|err| anyhow!("couldn't focus {label}: {err}"))?;
        }
        std::thread::sleep(std::time::Duration::from_millis(60));
        let focused = unsafe { self.auto.GetFocusedElement() }.ok();
        if let Some(f) = &focused {
            self.guard_password(&w, f, &label)?;
        }
        let hwnd = w.hwnd;
        let thread = unsafe { GetWindowThreadProcessId(w.handle(), None) };
        input::type_text(text, thread, self.config.type_delay_ms, || {
            if stop::is_stopped() {
                bail!(stop::STOPPED_MSG);
            }
            if win::foreground_root() != hwnd {
                bail!("focus moved to another window, so typing stopped partway");
            }
            Ok(())
        })?;
        self.log("type", json!({ "window": w.summary(), "control": label, "chars": text.chars().count() }));
        Ok(format!("typed {} chars into {label} in {}", text.chars().count(), w.process))
    }

    fn guard_password(&self, w: &WindowInfo, e: &IUIAutomationElement, label: &str) -> Result<()> {
        let is_pw = uia::node(e).map(|n| n.password).unwrap_or(false);
        if is_pw && self.config.confirm_password_fields {
            let ok = self.confirm(&format!(
                "An AI agent wants to type into a password field ({label}) in {} (\"{}\"). Allow it?",
                w.process, w.title
            ));
            self.log("confirm", json!({ "window": w.summary(), "control": label, "password": true, "allowed": ok }));
            if !ok {
                bail!("The user declined typing into the password field. Don't retry unless they ask.");
            }
        }
        Ok(())
    }

    fn focus_window(&self, spec: &str) -> Result<String> {
        self.check_not_stopped()?;
        let w = self.window(spec)?;
        let ok = win::bring_to_front(w.handle());
        self.log("focus", json!({ "window": w.summary(), "ok": ok }));
        if ok { Ok(format!("{} is in front", w.summary())) } else { bail!("Windows refused to bring {} to the front", w.process) }
    }
}
