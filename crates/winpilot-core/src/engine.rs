//! The engine: one COM thread that owns UI Automation and runs every action in order.

use crate::config::Config;
use crate::uia::{self, Pressed};
use crate::win::{self, WindowInfo};
use crate::{apps, capture, keys, input, log, marker, stop};
use anyhow::{Context as _, Result, anyhow, bail};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx};
use windows::Win32::Foundation::{LPARAM, POINT, RECT, WPARAM};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationElement, IUIAutomationScrollPattern, IUIAutomationTreeWalker,
    IUIAutomationWindowPattern, ScrollAmount, ScrollAmount_NoAmount, ScrollAmount_SmallDecrement,
    ScrollAmount_SmallIncrement, UIA_ScrollPatternId, UIA_WindowPatternId,
};
use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext};
use windows::Win32::UI::WindowsAndMessaging::{
    GA_ROOT, GetAncestor, GetWindowThreadProcessId, IDYES, MB_DEFBUTTON2, PostMessageW, WM_CLOSE, WindowFromPoint, MB_ICONWARNING, MB_SETFOREGROUND, MB_SYSTEMMODAL, MB_TOPMOST, MB_YESNO, MessageBoxW,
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

    /// Presses keys or shortcuts like `ctrl+s`, `alt+f4`, `ctrl+a delete`, `repeat` times.
    pub fn press_keys(&self, window: String, keys: String, repeat: u32) -> Result<String> {
        self.run(move |c| c.press_keys(&window, &keys, repeat))
    }

    /// Clicks a control (by id/name) or a point given in the last screenshot's pixels.
    pub fn click(&self, window: String, target: Target, point: Option<(f64, f64)>, button: Option<String>, double: bool) -> Result<String> {
        self.run(move |c| c.click(&window, &target, point, button.as_deref(), double))
    }

    /// Scrolls a control (or the window's main scrollable area) up/down/left/right by `amount` steps.
    pub fn scroll(&self, window: String, target: Target, direction: String, amount: u32) -> Result<String> {
        self.run(move |c| c.scroll(&window, &target, &direction, amount))
    }

    /// Opens an app by Start-menu name (Calculator, Paint) or program (notepad.exe).
    pub fn open_app(&self, name: String) -> Result<String> {
        self.run(move |c| c.open_app(&name))
    }

    /// Asks a window to close, like clicking its X. The app may ask to save first.
    pub fn close_window(&self, window: String) -> Result<String> {
        self.run(move |c| c.close_window(&window))
    }

    /// A JPEG of one window, longest side at most `max_side` pixels.
    pub fn screenshot(&self, window: String, max_side: Option<u32>) -> Result<Screenshot> {
        self.run(move |c| c.screenshot(&window, max_side))
    }
}

/// A window screenshot ready to hand to a model.
pub struct Screenshot {
    pub jpeg: Vec<u8>,
    pub text: String,
}

pub struct Ctx {
    auto: IUIAutomation,
    walker: IUIAutomationTreeWalker,
    config: Config,
    cache_hwnd: isize,
    cache: Vec<IUIAutomationElement>,
    /// Per window: screen origin and scale of its last screenshot, to map click coordinates.
    shots: HashMap<isize, ((i32, i32), f64)>,
}

const MAX_WALK: usize = 5000;

impl Ctx {
    fn new(config: Config) -> Result<Self> {
        let auto: IUIAutomation = unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)? };
        let walker = unsafe { auto.ControlViewWalker()? };
        Ok(Self { auto, walker, config, cache_hwnd: 0, cache: Vec::new(), shots: HashMap::new() })
    }

    fn log(&self, action: &str, detail: serde_json::Value) {
        log::action(self.config.log_actions, action, detail);
    }

    /// Resolves a window and refuses blocked ones.
    fn window(&self, spec: &str) -> Result<WindowInfo> {
        let w = win::resolve(spec, self.config.allow_own_windows)?;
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
        for w in win::list(self.config.allow_own_windows) {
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
        self.mark(n.rect, marker::Shape::Box);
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
                input::click((r.left + r.right) / 2, (r.top + r.bottom) / 2, input::Button::Left, false)?;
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
            self.mark(uia::node(e)?.rect, marker::Shape::Box);
            self.check_not_stopped()?;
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
        if let Some(r) = target.as_ref().or(focused.as_ref()).and_then(|e| uia::node(e).ok()).map(|n| n.rect) {
            self.mark(r, marker::Shape::Box);
            self.check_not_stopped()?;
            if win::foreground_root() != w.hwnd {
                bail!("focus moved to another window before typing; nothing was typed");
            }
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

    /// Asks the user before an action on a risky-named target. Ok(None) = go ahead.
    fn confirm_risky(&self, w: &WindowInfo, label: &str, name: &str, what: &str) -> Option<String> {
        let word = self.config.risky_word(name)?;
        let ok = self.confirm(&format!(
            "An AI agent wants to {what} {label} in {} (\"{}\").\n\nThis matches the confirm word \"{word}\". Allow it?",
            w.process, w.title
        ));
        self.log("confirm", json!({ "window": w.summary(), "target": label, "allowed": ok }));
        if ok { None } else { Some(format!("The user declined: {what} {label}. Don't retry unless they ask.")) }
    }

    /// Outlines what's about to be used, if markers are on.
    fn mark(&self, rect: RECT, shape: marker::Shape) {
        marker::flash(rect, shape, self.config.marker_ms);
    }

    fn front(&self, w: &WindowInfo) -> Result<()> {
        if !win::bring_to_front(w.handle()) {
            bail!("couldn't bring {} to the front; ask the user to click it", w.process);
        }
        Ok(())
    }

    fn press_keys(&mut self, spec: &str, keys_spec: &str, repeat: u32) -> Result<String> {
        self.check_not_stopped()?;
        let combos = keys::parse(keys_spec)?;
        let repeat = repeat.clamp(1, 50);
        let w = self.window(spec)?;
        self.front(&w)?;
        std::thread::sleep(std::time::Duration::from_millis(40));
        // Delete etc. in a text field is editing; elsewhere (a file list) it may destroy something.
        let in_text = unsafe { self.auto.GetFocusedElement() }
            .ok()
            .and_then(|f| uia::node(&f).ok())
            .is_some_and(|n| matches!(uia::type_name(n.ctype), "Edit" | "Document"));
        if !in_text {
            for c in &combos {
                if let Some(msg) = self.confirm_risky(&w, &format!("the key {}", c.name), &c.name, "press") {
                    return Ok(msg);
                }
            }
            self.front(&w)?;
        }
        let gap = self.config.type_delay_ms.max(20);
        for _ in 0..repeat {
            for c in &combos {
                self.check_not_stopped()?;
                if win::foreground_root() != w.hwnd {
                    bail!("focus moved to another window, so the keys stopped before {}", c.name);
                }
                keys::send(c, gap)?;
            }
        }
        let names: Vec<&str> = combos.iter().map(|c| c.name.as_str()).collect();
        let times = if repeat > 1 { format!(" ×{repeat}") } else { String::new() };
        self.log("keys", json!({ "window": w.summary(), "keys": names, "repeat": repeat }));
        Ok(format!("pressed {}{times} in {}", names.join(" "), w.process))
    }

    fn click(&mut self, spec: &str, t: &Target, point: Option<(f64, f64)>, button: Option<&str>, double: bool) -> Result<String> {
        self.check_not_stopped()?;
        let button = input::Button::parse(button)?;
        let w = self.window(spec)?;
        let elem = if t.is_empty() { None } else { Some(self.find(&w, t)?) };
        if elem.is_none() && point.is_none() {
            bail!("give an id or name, or x and y from a screenshot");
        }
        self.front(&w)?;
        let (sx, sy) = match (&elem, point) {
            (Some(e), _) => {
                let r = uia::node(e)?.rect;
                if r.right <= r.left || r.bottom <= r.top {
                    bail!("that control has no on-screen position");
                }
                ((r.left + r.right) / 2, (r.top + r.bottom) / 2)
            }
            (None, Some((x, y))) => {
                let f = capture::frame(w.handle());
                let (origin, scale) = self.shots.get(&w.hwnd).copied().unwrap_or(((f.left, f.top), 1.0));
                let p = (origin.0 + (x / scale).round() as i32, origin.1 + (y / scale).round() as i32);
                if p.0 < f.left || p.0 >= f.right || p.1 < f.top || p.1 >= f.bottom {
                    bail!("({x}, {y}) is outside the window; use coordinates from its latest screenshot");
                }
                p
            }
            _ => unreachable!(),
        };
        let pt = POINT { x: sx, y: sy };
        let top = unsafe { GetAncestor(WindowFromPoint(pt), GA_ROOT) };
        if top.0 as isize != w.hwnd {
            bail!("another window covers that point; it wasn't clicked");
        }
        let hit = match &elem {
            Some(e) => Some(e.clone()),
            None => unsafe { self.auto.ElementFromPoint(pt) }.ok(),
        };
        let (label, name) = match hit.as_ref().and_then(|e| uia::node(e).ok()) {
            Some(n) => (format!("{} \"{}\"", uia::type_name(n.ctype), n.name.trim()), n.name),
            None => (format!("the point {sx},{sy}"), String::new()),
        };
        if let Some(msg) = self.confirm_risky(&w, &label, &name, "click") {
            return Ok(msg);
        }
        match elem.as_ref().and_then(|e| uia::node(e).ok()) {
            Some(n) => self.mark(n.rect, marker::Shape::Box),
            None => self.mark(marker::point(sx, sy), marker::Shape::Ring),
        }
        self.front(&w)?;
        self.check_not_stopped()?;
        input::click(sx, sy, button, double)?;
        let kind = format!("{}{}", if double { "double-" } else { "" }, match button {
            input::Button::Left => "clicked",
            input::Button::Right => "right-clicked",
            input::Button::Middle => "middle-clicked",
        });
        self.log("click", json!({ "window": w.summary(), "target": label, "x": sx, "y": sy, "kind": kind }));
        Ok(format!("{kind} {label} in {}", w.process))
    }

    fn scrollable(&self, start: &IUIAutomationElement, horizontal: bool) -> Option<(IUIAutomationElement, IUIAutomationScrollPattern)> {
        let ok = |e: &IUIAutomationElement| -> Option<IUIAutomationScrollPattern> {
            let p: IUIAutomationScrollPattern = unsafe { e.GetCurrentPatternAs(UIA_ScrollPatternId) }.ok()?;
            let can = unsafe { if horizontal { p.CurrentHorizontallyScrollable() } else { p.CurrentVerticallyScrollable() } };
            can.ok().filter(|b| b.as_bool()).map(|_| p)
        };
        // The element itself, then its ancestors.
        let mut cur = Some(start.clone());
        while let Some(e) = cur {
            if let Some(p) = ok(&e) {
                return Some((e, p));
            }
            cur = unsafe { self.walker.GetParentElement(&e) }.ok();
        }
        // Otherwise the first scrollable descendant.
        let mut found = None;
        uia::walk(&self.walker, start, 2000, |e, n, depth| {
            if found.is_some() || (depth > 0 && n.offscreen) {
                return false;
            }
            if let Some(p) = ok(e) {
                found = Some((e.clone(), p));
                return false;
            }
            true
        });
        found
    }

    fn scroll(&mut self, spec: &str, t: &Target, direction: &str, amount: u32) -> Result<String> {
        self.check_not_stopped()?;
        let (horizontal, forward) = match direction.trim().to_lowercase().as_str() {
            "down" => (false, true),
            "up" => (false, false),
            "right" => (true, true),
            "left" => (true, false),
            o => bail!("unknown direction \"{o}\"; use up, down, left or right"),
        };
        let amount = amount.clamp(1, 50);
        let w = self.window(spec)?;
        let start = if t.is_empty() { self.root(&w)? } else { self.find(&w, t)? };
        if let Some((e, p)) = self.scrollable(&start, horizontal) {
            let step: ScrollAmount = if forward { ScrollAmount_SmallIncrement } else { ScrollAmount_SmallDecrement };
            let (h, v) = if horizontal { (step, ScrollAmount_NoAmount) } else { (ScrollAmount_NoAmount, step) };
            for _ in 0..amount {
                self.check_not_stopped()?;
                unsafe { p.Scroll(h, v) }?;
            }
            let pct = unsafe { if horizontal { p.CurrentHorizontalScrollPercent() } else { p.CurrentVerticalScrollPercent() } }.unwrap_or(-1.0);
            let n = uia::node(&e)?;
            let label = format!("{} \"{}\"", uia::type_name(n.ctype), n.name.trim());
            self.log("scroll", json!({ "window": w.summary(), "target": label, "direction": direction, "amount": amount }));
            let pos = if pct >= 0.0 { format!(", now at {pct:.0}%") } else { String::new() };
            return Ok(format!("scrolled {label} {direction} by {amount}{pos}; read the window again to see what's visible"));
        }
        // No scroll pattern: turn the mouse wheel over the target.
        self.front(&w)?;
        let r = uia::node(&start)?.rect;
        let r = if r.right > r.left && r.bottom > r.top { r } else { capture::frame(w.handle()) };
        let (cx, cy) = ((r.left + r.right) / 2, (r.top + r.bottom) / 2);
        input::wheel(cx, cy, if forward { amount as i32 } else { -(amount as i32) }, horizontal)?;
        self.log("scroll", json!({ "window": w.summary(), "wheel": true, "direction": direction, "amount": amount }));
        Ok(format!("turned the mouse wheel {direction} {amount} notches over {}; read the window again to check", w.process))
    }

    fn open_app(&mut self, name: &str) -> Result<String> {
        self.check_not_stopped()?;
        if self.config.is_blocked(name) {
            bail!("{name} is on the user's block list");
        }
        let own = self.config.allow_own_windows;
        let before: HashSet<isize> = win::list(own).iter().map(|w| w.hwnd).collect();
        let fg_before = win::foreground_root();
        let opened = apps::open(name)?;
        self.log("open_app", json!({ "query": name, "opened": opened }));
        let start = stop::now_ms();
        while stop::now_ms() < start + 8_000 {
            std::thread::sleep(std::time::Duration::from_millis(250));
            let now = win::list(own);
            if let Some(w) = now.iter().find(|w| !before.contains(&w.hwnd)) {
                // Give Store apps a moment to attach, so the window shows the app's own process.
                std::thread::sleep(std::time::Duration::from_millis(400));
                let w = win::resolve(&format!("0x{:X}", w.hwnd), own).unwrap_or_else(|_| w.clone());
                if self.config.is_blocked(&w.process) {
                    bail!("opened {opened}, but {} is on the user's block list", w.process);
                }
                return Ok(format!("opened {opened}: {}", w.summary()));
            }
            // Some apps (File Explorer, Windows 11 Notepad) reuse a window that already exists.
            let fg = win::foreground_root();
            if stop::now_ms() > start + 1_500
                && fg != fg_before
                && let Some(w) = now.iter().find(|w| w.hwnd == fg)
            {
                return Ok(format!(
                    "Windows brought an existing window to the front instead of opening a new one: {}. It may \
                     have added a tab there, or just shown the window; read_window to see which. Don't close \
                     tabs you didn't open.",
                    w.summary()
                ));
            }
        }
        Ok(format!(
            "asked Windows to open {opened}, but no new window appeared within 8 s; it may still be starting. Call list_windows."
        ))
    }

    fn close_window(&mut self, spec: &str) -> Result<String> {
        self.check_not_stopped()?;
        let w = self.window(spec)?;
        let via_uia = self
            .root(&w)
            .ok()
            .and_then(|r| unsafe { r.GetCurrentPatternAs::<IUIAutomationWindowPattern>(UIA_WindowPatternId) }.ok())
            .is_some_and(|p| unsafe { p.Close() }.is_ok());
        if !via_uia {
            unsafe { PostMessageW(Some(w.handle()), WM_CLOSE, WPARAM(0), LPARAM(0)) }?;
        }
        self.log("close", json!({ "window": w.summary() }));
        for _ in 0..12 {
            std::thread::sleep(std::time::Duration::from_millis(125));
            if !win::list(self.config.allow_own_windows).iter().any(|x| x.hwnd == w.hwnd) {
                return Ok(format!("closed {}", w.summary()));
            }
        }
        Ok(format!(
            "asked {} to close, but it's still open; it may be asking to save. Call list_windows or read_window.",
            w.summary()
        ))
    }

    fn screenshot(&mut self, spec: &str, max_side: Option<u32>) -> Result<Screenshot> {
        let w = self.window(spec)?;
        let shot = capture::capture(w.handle(), max_side.unwrap_or(1280).clamp(200, 2560), 70)?;
        self.shots.insert(w.hwnd, (shot.origin, shot.scale));
        self.log("screenshot", json!({ "window": w.summary(), "w": shot.width, "h": shot.height }));
        Ok(Screenshot {
            text: format!(
                "{} screenshot {}x{} px. To click something in it, call click with this window and x,y in these image pixels.",
                w.summary(), shot.width, shot.height
            ),
            jpeg: shot.jpeg,
        })
    }
}
