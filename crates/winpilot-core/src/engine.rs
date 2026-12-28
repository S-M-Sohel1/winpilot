//! The engine: one COM thread that owns UI Automation and runs every action in order.

use crate::config::Config;
use crate::control::Control;
use crate::uia::{self, Pressed};
use crate::clipboard;
use crate::win::{self, WindowInfo};
use crate::{apps, background, capture, confirm, keys, input, log, marker, ocr, stop};
use anyhow::{Context as _, Result, anyhow, bail};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, mpsc};
use std::thread::sleep;
use std::time::{Duration, Instant};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx};
use windows::Win32::Foundation::{LPARAM, POINT, RECT, WPARAM};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, CUIAutomation8, IUIAutomation, IUIAutomation2, IUIAutomationCacheRequest, IUIAutomationElement, IUIAutomationScrollPattern, IUIAutomationTreeWalker,
    IUIAutomationWindowPattern, ScrollAmount, ScrollAmount_NoAmount, ScrollAmount_SmallDecrement,
    IUIAutomationScrollItemPattern, ScrollAmount_SmallIncrement, UIA_DocumentControlTypeId, UIA_MenuBarControlTypeId, UIA_ScrollItemPatternId,
    UIA_ScrollPatternId, UIA_ScrollPatternNoScroll, UIA_WindowPatternId,
};
use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext};
use windows::Win32::UI::WindowsAndMessaging::{
    GA_ROOT, GetAncestor, GetWindowThreadProcessId, IsWindow, PostMessageW, WM_CLOSE, WindowFromPoint,
};
use windows::core::Interface;

/// Which control to act on: an `id` from the last `read_window` of that window, or a `name`
/// (exact match preferred, then partial), optionally narrowed by control type. For clicks also
/// a `t` id from `read_text`, or `text` found on screen by OCR.
#[derive(Debug, Clone, Default)]
pub struct Target {
    pub id: Option<String>,
    pub name: Option<String>,
    pub control_type: Option<String>,
    pub text: Option<String>,
}

impl Target {
    fn is_empty(&self) -> bool {
        self.id.is_none() && self.name.is_none() && self.text.is_none()
    }

    /// Points at text read by OCR rather than a control.
    fn is_ocr(&self) -> bool {
        self.text.is_some() || self.id.as_deref().is_some_and(|id| id.trim().starts_with(['t', 'T']))
    }
}

/// What `wait_for` waits for.
#[derive(Debug, Clone)]
pub enum WaitFor {
    /// A window matching the spec exists (it may be opening).
    Window,
    /// The window closes.
    WindowClosed,
    /// A control appears.
    Appears(Target),
    /// A control goes away (removed or scrolled off).
    Disappears(Target),
    /// A control becomes enabled.
    Enabled(Target),
    /// Text shows up in any control's name or value (case-insensitive).
    Text(String),
    /// Anything in the window (or in `scope`) changes. `from_now` compares with the window as it is
    /// now instead of with the last read_window.
    Changes { scope: Target, from_now: bool },
}

/// Default and longest wait.
pub const WAIT_DEFAULT_MS: u64 = 10_000;
pub const WAIT_MAX_MS: u64 = 300_000;
const WAIT_POLL_MS: u64 = 250;
/// How long to wait for the user to let go of Ctrl, Alt, Shift or Win.
const KEYS_UP_MS: u64 = 20_000;
/// Most changed lines reported.
const WAIT_MAX_DIFF: usize = 40;

type Job = Box<dyn FnOnce(&mut Ctx) + Send>;

/// Handle to the engine thread. Cheap to clone; methods block until the action finishes.
#[derive(Clone)]
pub struct Engine {
    tx: mpsc::Sender<Job>,
    pub(crate) control: Arc<Control>,
}

impl Engine {
    pub fn start(config: Config) -> Result<Self> {
        unsafe {
            // Physical pixels everywhere, so element rectangles match the mouse.
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        }
        stop::start_hook();
        let (tx, rx) = mpsc::channel::<Job>();
        let control = Arc::new(Control::default());
        let ctx_control = control.clone();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<()>>();
        std::thread::Builder::new().name("winpilot-uia".into()).spawn(move || {
            let ctx = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok() }
                .context("COM init failed")
                .and_then(|_| Ctx::new(config, ctx_control));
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
        Ok(Self { tx, control })
    }

    /// Pauses or interrupts actions from outside.
    pub fn control(&self) -> Arc<Control> {
        self.control.clone()
    }

    /// Whether the user pressed Esc twice in the last few seconds.
    pub fn user_stopped(&self) -> bool {
        stop::is_stopped()
    }

    fn run<R: Send + 'static>(&self, f: impl FnOnce(&mut Ctx) -> Result<R> + Send + 'static) -> Result<R> {
        let (rtx, rrx) = mpsc::channel();
        self.tx
            .send(Box::new(move |c| {
                let _ = rtx.send(f(c));
            }))
            .map_err(|_| anyhow!("engine stopped"))?;
        rrx.recv().map_err(|_| anyhow!("the action crashed; try again"))?.map_err(explain)
    }

    /// Open windows, one per line, front-most first. `filter` matches title or process.
    pub fn list_windows(&self, filter: Option<String>) -> Result<String> {
        self.run(move |c| c.list_windows(filter.as_deref()))
    }

    /// The window's controls as an indented outline with ids like `e12`.
    /// `offscreen` also lists controls scrolled out of view, marked [off screen].
    pub fn read_window(&self, window: String, max_items: Option<usize>, offscreen: bool) -> Result<String> {
        self.run(move |c| c.read_window(&window, max_items, offscreen))
    }

    /// Waits until a condition holds in a window: see [`WaitFor`].
    pub fn wait_for(&self, window: String, condition: WaitFor, timeout_ms: Option<u64>) -> Result<String> {
        self.run(move |c| c.wait_for(&window, &condition, timeout_ms))
    }

    /// Presses a button, menu item, checkbox, tab, list item and so on.
    pub fn press(&self, window: String, target: Target) -> Result<String> {
        self.run(move |c| c.press(&window, &target))
    }

    /// Types text into the window, optionally into a specific control first. Uses the background
    /// where possible; `real_keys` always presses real keys in the front window.
    pub fn type_text(&self, window: String, target: Target, text: String, replace: bool, real_keys: bool) -> Result<String> {
        self.run(move |c| c.type_text(&window, &target, &text, replace, real_keys))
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
    /// Scrolls by `amount` steps in `direction`, or `to` "top", "bottom", a percentage, or "view"
    /// (brings the target control into view).
    pub fn scroll(&self, window: String, target: Target, direction: Option<String>, amount: u32, to: Option<String>) -> Result<String> {
        self.run(move |c| c.scroll(&window, &target, direction.as_deref(), amount, to.as_deref()))
    }

    /// Opens an app by Start-menu name (Calculator, Paint) or program (notepad.exe).
    pub fn open_app(&self, name: String) -> Result<String> {
        self.run(move |c| c.open_app(&name))
    }

    /// The text on screen in a window, read by Windows' OCR, as phrases with ids like t3 for `click`.
    /// For apps whose controls can't be read. Works on covered windows.
    pub fn read_text(&self, window: String, max_items: Option<usize>) -> Result<String> {
        self.run(move |c| c.read_text(&window, max_items))
    }

    /// Asks a window to close, like clicking its X. The app may ask to save first.
    pub fn close_window(&self, window: String) -> Result<String> {
        self.run(move |c| c.close_window(&window))
    }

    /// A JPEG of one window, longest side at most `max_side` pixels. `save_to` also saves the full-size
    /// picture to that file (.png or .jpg) or into that folder; it never overwrites a file.
    pub fn screenshot(&self, window: String, max_side: Option<u32>, save_to: Option<String>) -> Result<Screenshot> {
        self.run(move |c| c.screenshot(&window, max_side, save_to.as_deref()))
    }

    /// Reads the clipboard (`action` "read"), or writes exactly one of text, files or a picture file to it ("write").
    pub fn clipboard(&self, action: String, text: Option<String>, files: Vec<String>, image: Option<String>) -> Result<String> {
        self.run(move |c| c.clipboard(&action, text.as_deref(), &files, image.as_deref()))
    }

    /// Drags with the real mouse from a control or screenshot point to another one, in the same window
    /// or in `to_window`.
    pub fn drag(&self, window: String, from: Target, from_point: Option<(f64, f64)>, to: Target, to_point: Option<(f64, f64)>, to_window: Option<String>) -> Result<String> {
        self.run(move |c| c.drag(&window, &from, from_point, &to, to_point, to_window.as_deref()))
    }

    /// Draws strokes with the real mouse, each one along screenshot points with the button held
    /// down, e.g. lines, curves and shapes on a canvas.
    pub fn draw(&self, window: String, strokes: Vec<Vec<(f64, f64)>>) -> Result<String> {
        self.run(move |c| c.draw(&window, &strokes))
    }
}

/// A window screenshot ready to hand to a model.
pub struct Screenshot {
    pub jpeg: Vec<u8>,
    pub text: String,
}

struct Unfocused {
    hwnd: isize,
    element: IUIAutomationElement,
    /// The value typing left there through UI Automation; more typing continues at its end.
    filled: Option<String>,
}

pub struct Ctx {
    auto: IUIAutomation,
    walker: IUIAutomationTreeWalker,
    /// One cache request for whole-tree reads, and one that leaves out off-screen controls.
    tree_request: Option<IUIAutomationCacheRequest>,
    onscreen_request: Option<IUIAutomationCacheRequest>,
    config: Config,
    control: Arc<Control>,
    /// The window and control last filled without giving it focus. The next keys are meant for it.
    unfocused: Option<Unfocused>,
    cache_hwnd: isize,
    cache: Vec<IUIAutomationElement>,
    /// The last read_window of `cache_hwnd`, one line per control without ids: the baseline for
    /// `wait_for` changes.
    last_lines: Vec<String>,
    /// Per window: screen origin and scale of its last screenshot, to map click coordinates.
    /// Per window, its latest screenshot. Points given by x,y are pixels of that picture.
    shots: HashMap<isize, Shot>,
    /// The last read_text: window and phrases, placed relative to the window's top-left corner.
    texts: (isize, Vec<(String, RECT)>),
}

const MAX_WALK: usize = 5000;
/// How long read_window waits for a Chromium page to expose its controls.
const WEB_WAKE_MS: u64 = 2500;

/// Scrolls an off-screen control into view where the app supports it. Returns whether it's on screen.
fn bring_into_view(e: &IUIAutomationElement) -> bool {
    let off = |e: &IUIAutomationElement| uia::node(e).map(|n| n.offscreen).unwrap_or(true);
    if !off(e) {
        return true;
    }
    let Ok(p) = (unsafe { e.GetCurrentPatternAs::<IUIAutomationScrollItemPattern>(UIA_ScrollItemPatternId) }) else {
        return false;
    };
    if unsafe { p.ScrollIntoView() }.is_err() {
        return false;
    }
    for _ in 0..10 {
        std::thread::sleep(std::time::Duration::from_millis(50));
        if !off(e) {
            // Let smooth scrolling settle so the position is final.
            std::thread::sleep(std::time::Duration::from_millis(150));
            return true;
        }
    }
    false
}

/// A scrollable element's vertical position in percent, or None if it can't scroll vertically.
fn vertical_scroll(e: &IUIAutomationElement) -> Option<f64> {
    let p: IUIAutomationScrollPattern = unsafe { e.GetCurrentPatternAs(UIA_ScrollPatternId) }.ok()?;
    if !unsafe { p.CurrentVerticallyScrollable() }.ok()?.as_bool() {
        return None;
    }
    unsafe { p.CurrentVerticalScrollPercent() }.ok().filter(|v| *v >= 0.0)
}

impl Ctx {
    /// Walks the control view under `root`: one cache request when the app supports it,
    /// otherwise element by element. With `onscreen_only` the cache request already leaves out
    /// off-screen controls (the visitor still has to skip them on the slow path). Returns whether
    /// the cache request was used.
    fn walk(&self, root: &IUIAutomationElement, onscreen_only: bool, visit: impl FnMut(&IUIAutomationElement, &uia::Node, usize) -> bool) -> bool {
        let mut visit = visit;
        let req = if onscreen_only { &self.onscreen_request } else { &self.tree_request };
        if let Some(req) = req
            && std::env::var_os("WINPILOT_NO_CACHE").is_none()
            && uia::walk_cached(req, root, MAX_WALK, &mut visit).is_some()
        {
            return true;
        }
        uia::walk(&self.walker, root, MAX_WALK, visit);
        false
    }
}

#[derive(Default)]
struct Snapshot {
    items: Vec<(usize, String, IUIAutomationElement)>,
    truncated: bool,
    /// Off-screen controls left out (subtrees count once, so it's a lower bound).
    offscreen: usize,
    /// Listed documents: item index and element, for the scroll position hint.
    docs: Vec<(usize, IUIAutomationElement)>,
    /// Other controls showing part of their content: item index (None if not listed) and scroll percent.
    scrollers: Vec<(Option<usize>, f64)>,
    /// Off-screen controls were left out by the app, so `offscreen` couldn't count them.
    filtered: bool,
}

/// Where a window's latest screenshot sits.
#[derive(Clone, Copy)]
struct Shot {
    /// The picture's top-left relative to the window frame.
    offset: (i32, i32),
    scale: f64,
    /// The frame's size when it was taken.
    size: (i32, i32),
}

/// Lines in `new` but not `old`, and in `old` but not `new`, counting repeats.
fn diff_lines<'a>(old: &'a [String], new: &'a [String]) -> (Vec<&'a String>, Vec<&'a String>) {
    let mut counts: HashMap<&String, i64> = HashMap::new();
    for l in old {
        *counts.entry(l).or_default() += 1;
    }
    let mut added = Vec::new();
    for l in new {
        let c = counts.entry(l).or_default();
        if *c > 0 {
            *c -= 1;
        } else {
            added.push(l);
        }
    }
    let mut left: HashMap<&String, i64> = HashMap::new();
    for l in new {
        *left.entry(l).or_default() += 1;
    }
    let mut removed = Vec::new();
    for l in old {
        let c = left.entry(l).or_default();
        if *c > 0 {
            *c -= 1;
        } else {
            removed.push(l);
        }
    }
    (added, removed)
}

impl Ctx {
    fn new(config: Config, control: Arc<Control>) -> Result<Self> {
        // The newer object can act on a control without focusing it.
        let auto: IUIAutomation = unsafe {
            CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)
                .or_else(|_| CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER))?
        };
        let walker = unsafe { auto.ControlViewWalker()? };
        let tree_request = uia::tree_request(&auto, false).ok();
        let onscreen_request = uia::tree_request(&auto, true).ok();
        Ok(Self { auto, walker, tree_request, onscreen_request, config, control, unfocused: None, cache_hwnd: 0, cache: Vec::new(), last_lines: Vec::new(), shots: HashMap::new(), texts: (0, Vec::new()) })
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

    /// Call right before real keys or clicks: waits while the user is talking or holds Ctrl, Alt,
    /// Shift or Win, which would turn our input into shortcuts.
    fn wait_for_free_keys(&self) -> Result<()> {
        let mut held_since = None;
        loop {
            self.check_not_stopped()?;
            if self.control.is_interrupted() {
                bail!("Interrupted: the user said something new");
            }
            if self.control.is_paused() {
                held_since = None;
            } else if input::modifier_held() {
                let t = *held_since.get_or_insert_with(std::time::Instant::now);
                if t.elapsed().as_millis() as u64 > KEYS_UP_MS {
                    bail!("Ctrl, Alt, Shift or Win is being held down, so nothing more was sent; ask the user to let go of it");
                }
            } else {
                return Ok(());
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    /// Asks the user. Only their own mouse or keyboard can answer Yes.
    fn confirm(&self, message: &str) -> bool {
        confirm::ask(message)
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
        unsafe { self.auto.ElementFromHandle(w.handle()) }.map_err(|e| {
            // An elevated app can't be read from a normal one; otherwise Windows can't tell us more.
            let elevated = win::is_elevated(w.pid).unwrap_or(false) && !win::is_elevated(std::process::id()).unwrap_or(false);
            if elevated {
                anyhow!("can't read {}: it runs as administrator and winpilot doesn't ({e})", w.process)
            } else {
                anyhow!("can't read {}: {e}", w.process)
            }
        })
    }

    /// Walks `root` and returns its listed controls: indent, text (without id) and element.
    fn snapshot(&self, root: &IUIAutomationElement, max: usize, include_offscreen: bool) -> Snapshot {
        let mut snap = Snapshot::default();
        // Indent by listed ancestors only; unnamed layout panes stay invisible.
        let mut indent_at_depth: Vec<usize> = vec![0];
        let cached = self.walk(root, !include_offscreen, |e, n, depth| {
            indent_at_depth.truncate(depth + 1);
            let indent = *indent_at_depth.last().unwrap_or(&0);
            let hidden = depth > 0 && n.offscreen;
            if hidden && !include_offscreen {
                // A hidden menu bar is the window's system menu, which no scrolling reveals.
                let system_menu = n.ctype == UIA_MenuBarControlTypeId.0;
                if !system_menu && (!n.name.trim().is_empty() || uia::is_interactive(n.ctype)) {
                    snap.offscreen += 1;
                }
                return false;
            }
            let val = uia::value(e, n, 200);
            // Scrolling containers get an id even without a name, so they can be scrolled.
            let listed = depth > 0 && (!n.name.trim().is_empty() || uia::is_interactive(n.ctype) || val.is_some() || n.scroll.is_some());
            if listed {
                if snap.items.len() >= max {
                    snap.truncated = true;
                    return false;
                }
                let mut text = uia::type_name(n.ctype).to_string();
                if !n.name.trim().is_empty() {
                    let _ = write!(text, " \"{}\"", uia::clip(n.name.trim(), 120));
                }
                if !n.automation_id.is_empty() && n.automation_id.len() <= 60 && !n.automation_id.chars().all(|c| c.is_ascii_digit()) {
                    let _ = write!(text, " #{}", n.automation_id);
                }
                if let Some(v) = val {
                    let _ = write!(text, " value=\"{v}\"");
                }
                if n.password {
                    text.push_str(" [password]");
                }
                if !n.enabled {
                    text.push_str(" [disabled]");
                }
                if hidden {
                    text.push_str(" [off screen]");
                }
                if n.ctype == UIA_DocumentControlTypeId.0 && !hidden {
                    snap.docs.push((snap.items.len(), e.clone()));
                }
                snap.items.push((indent, text, e.clone()));
            }
            if let Some(pct) = n.scroll
                && !hidden
                && n.ctype != UIA_DocumentControlTypeId.0
            {
                snap.scrollers.push((listed.then(|| snap.items.len() - 1), pct));
            }
            indent_at_depth.push(if listed { indent + 1 } else { indent });
            true
        });
        snap.filtered = cached && !include_offscreen;
        snap
    }

    /// Reads the whole window, makes it the id cache and the wait_for baseline.
    fn read_into_cache(&mut self, w: &WindowInfo, max: usize, offscreen: bool) -> Result<Snapshot> {
        let root = self.root(w)?;
        let snap = self.snapshot(&root, max, offscreen);
        self.cache_hwnd = w.hwnd;
        self.cache = snap.items.iter().map(|(_, _, e)| e.clone()).collect();
        // wait_for compares on-screen controls only, so a read that lists off-screen ones is no baseline.
        self.last_lines = if offscreen { Vec::new() } else { snap.items.iter().map(|(_, t, _)| t.clone()).collect() };
        Ok(snap)
    }

    fn read_window(&mut self, spec: &str, max_items: Option<usize>, offscreen: bool) -> Result<String> {
        let w = self.window(spec)?;
        let max = max_items.unwrap_or(self.config.max_read_items).clamp(1, 5000);
        let mut snap = self.read_into_cache(&w, max, offscreen)?;
        // Chromium (Chrome, Edge, Electron) builds a page's tree only once something asks for it,
        // and drops the page area entirely while the window is covered or minimized.
        let mut page_missing = None;
        if snap.docs.is_empty() && win::is_chromium(w.handle()) {
            match self.wake_page(&w, |c| Ok(Some(c.read_into_cache(&w, max, offscreen)?).filter(|s| !s.docs.is_empty())))? {
                Ok(Some(s)) => snap = s,
                Ok(None) => {
                    // The last tries replaced the cache; read once more so ids match what's listed.
                    snap = self.read_into_cache(&w, max, offscreen)?;
                    page_missing = Some(
                        "… the web page in this window isn't readable yet (only the app's own controls are listed); \
                         read again in a moment, or click inside the page first",
                    );
                }
                Err(why) => page_missing = Some(why),
            }
        }
        self.log("read_window", json!({ "window": w.summary(), "items": self.cache.len() }));
        let mut out = format!("window {}\n", w.summary());
        if w.minimized && !offscreen {
            out.push_str("(the window is minimized, so its content isn't on screen; call focus_window, then read it again)\n");
        } else if snap.items.is_empty() {
            out.push_str("(no readable controls: the app may draw its own UI; read_text reads its text by OCR, or try screenshot)\n");
        }
        for (i, (indent, text, _)) in snap.items.iter().enumerate() {
            let _ = writeln!(out, "{}e{} {text}", "  ".repeat(*indent), i + 1);
        }
        if snap.truncated {
            let _ = writeln!(out, "… stopped at {max} items; pass a larger max_items to see more");
        }
        if let Some(m) = page_missing {
            let _ = writeln!(out, "{m}");
        }
        // VS Code (and other apps built on its editor) hides the code from UI Automation until its
        // screen reader mode is on, and shows this text in the editor's place.
        if let Some((i, _)) = snap.items.iter().enumerate().find(|(_, (_, t, _))| t.contains("\"The editor is not accessible at this time")) {
            let _ = writeln!(
                out,
                "… e{} is a code editor that hides its text until screen reader mode is on; press_keys shift+alt+f1 in \
                 this window turns it on (VS Code keeps it on), then read again",
                i + 1
            );
        }
        let more = |pct: f64| match pct {
            p if p < 0.5 => "more below".to_string(),
            p if p > 99.5 => "more above".to_string(),
            p => format!("at {p:.0}%, more above and below"),
        };
        let mut scrolls = 0;
        for (i, e) in &snap.docs {
            if let Some(pct) = vertical_scroll(e) {
                let _ = writeln!(out, "… e{} scrolls: {}", i + 1, more(pct));
                scrolls += 1;
            }
        }
        for (i, pct) in snap.scrollers.iter().take(5) {
            match i {
                Some(i) => writeln!(out, "… e{} scrolls: {}", i + 1, more(*pct)),
                None => writeln!(out, "… an area without an id scrolls: {}", more(*pct)),
            }
            .ok();
            scrolls += 1;
        }
        let how = "scroll to them (scroll with to=\"bottom\" or to=\"view\" and a name), or read again with \
                   offscreen=true to list them too";
        if snap.offscreen > 0 {
            let _ = writeln!(out, "… at least {} more controls are off screen and not listed; {how}", snap.offscreen);
        } else if snap.filtered && scrolls > 0 {
            let _ = writeln!(out, "… controls scrolled out of view aren't listed; {how}");
        }
        Ok(out)
    }

    /// First control under `root` whose name matches (exact, then partial), optionally of a type.
    /// On-screen controls first; then off-screen ones, such as fields further down a web page.
    /// `typing` prefers controls that take text, so a field wins over its label of the same name.
    fn find_by_name(&self, root: &IUIAutomationElement, name: &str, control_type: Option<&str>, typing: bool) -> Option<IUIAutomationElement> {
        self.find_named(root, name, control_type, typing, false).or_else(|| self.find_named(root, name, control_type, typing, true))
    }

    fn find_named(&self, root: &IUIAutomationElement, name: &str, control_type: Option<&str>, typing: bool, offscreen: bool) -> Option<IUIAutomationElement> {
        let name = name.trim().to_lowercase();
        let want_type = control_type.map(str::to_lowercase);
        // Best first: exact typable, partial typable (only when typing), exact, partial.
        let mut found: [Option<IUIAutomationElement>; 4] = Default::default();
        self.walk(root, !offscreen, |e, n, depth| {
            if found[0].is_some() || (!typing && found[2].is_some()) {
                return false;
            }
            if depth > 0 && n.offscreen && !offscreen {
                return false;
            }
            let type_ok = want_type.as_ref().is_none_or(|t| uia::type_name(n.ctype).to_lowercase() == *t);
            let nm = n.name.trim().to_lowercase();
            if depth > 0 && type_ok && !nm.is_empty() {
                let takes_text = typing && uia::takes_text(n.ctype);
                let slot = match (nm == name, nm.contains(&name)) {
                    (true, _) => if takes_text { 0 } else { 2 },
                    (false, true) => if takes_text { 1 } else { 3 },
                    _ => return true,
                };
                if found[slot].is_none() {
                    found[slot] = Some(e.clone());
                }
            }
            true
        });
        found.into_iter().flatten().next()
    }

    fn find(&mut self, w: &WindowInfo, t: &Target) -> Result<IUIAutomationElement> {
        self.find_target(w, t, false)
    }

    /// Chromium (Chrome, Edge, Electron) builds a page's tree only once something asks for it, and
    /// drops it while the window is covered or minimized. Wakes the page, bringing a covered window
    /// up for a moment without the keyboard, and calls `f` until it returns something or time runs
    /// out. Err holds why the page can't be woken.
    fn wake_page<T>(
        &mut self,
        w: &WindowInfo,
        mut f: impl FnMut(&mut Self) -> Result<Option<T>>,
    ) -> Result<std::result::Result<Option<T>, &'static str>> {
        if w.minimized {
            return Ok(Err("… this is a Chromium-based window (Chrome, Edge or an Electron app) that is minimized, and \
                           those don't expose their web page then; only the app's own controls are listed. Call \
                           focus_window, then read_window again"));
        }
        let covered = !win::on_top_at_center(w, capture::frame(w.handle()));
        if covered && !self.config.peek_covered {
            return Ok(Err("… this is a Chromium-based window (Chrome, Edge or an Electron app) that is covered, and those \
                           don't expose their web page then; only the app's own controls are listed. Call focus_window, \
                           then read_window again (or set peek_covered = true)"));
        }
        let above = covered.then(|| win::peek(w.handle()));
        let until = Instant::now() + Duration::from_millis(WEB_WAKE_MS);
        let found = loop {
            if let Some((page, _)) = win::web_content(w.handle()) {
                let _ = unsafe { self.auto.ElementFromHandle(page) };
            }
            sleep(Duration::from_millis(150));
            match f(self) {
                Ok(Some(v)) => break Ok(Some(v)),
                Ok(None) if Instant::now() < until => continue,
                other => break other,
            }
        };
        if let Some(above) = above {
            win::unpeek(w.handle(), above);
        }
        Ok(Ok(found?))
    }

    fn find_target(&mut self, w: &WindowInfo, t: &Target, typing: bool) -> Result<IUIAutomationElement> {
        if t.is_ocr() {
            bail!("t ids and text come from OCR (read_text) and work only with click; use an e id from read_window here");
        }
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
        let root = self.root(w)?;
        let name = t.name.as_deref().unwrap_or("");
        let mut found = self.find_by_name(&root, name, t.control_type.as_deref(), typing);
        // A Chromium page may simply not be there yet, or hidden because the window is covered.
        if found.is_none() && win::is_chromium(w.handle()) {
            found = self.wake_page(w, |c| Ok(c.find_by_name(&root, name, t.control_type.as_deref(), typing)))?.ok().flatten();
        }
        found.ok_or_else(|| anyhow!("no control named \"{name}\" in {}; call read_window to see the controls", w.process))
    }

    fn wait_for(&mut self, spec: &str, cond: &WaitFor, timeout_ms: Option<u64>) -> Result<String> {
        self.check_not_stopped()?;
        let timeout = timeout_ms.unwrap_or(WAIT_DEFAULT_MS).clamp(100, WAIT_MAX_MS);
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(timeout);
        let secs = |ms: u64| format!("{:.1} s", ms as f64 / 1000.0);
        let started = std::time::Instant::now();
        let tick = |this: &Self| -> Result<bool> {
            this.check_not_stopped()?;
            if this.control.is_interrupted() {
                bail!("Interrupted: the user said something new, so the wait ended early");
            }
            if std::time::Instant::now() >= deadline {
                return Ok(false);
            }
            std::thread::sleep(std::time::Duration::from_millis(WAIT_POLL_MS));
            Ok(true)
        };

        // Window-level conditions don't need the window to exist yet.
        match cond {
            WaitFor::Window => loop {
                if let Ok(w) = self.window(spec) {
                    return Ok(format!("window open after {}: {}", secs(started.elapsed().as_millis() as u64), w.summary()));
                }
                if !tick(self)? {
                    bail!("timed out after {}: no window matching \"{spec}\" opened", secs(timeout));
                }
            },
            WaitFor::WindowClosed => {
                let Ok(w) = self.window(spec) else {
                    return Ok(format!("no window matching \"{spec}\" is open"));
                };
                loop {
                    if !unsafe { IsWindow(Some(w.handle())) }.as_bool() {
                        return Ok(format!("{} closed after {}", w.process, secs(started.elapsed().as_millis() as u64)));
                    }
                    if !tick(self)? {
                        bail!("timed out after {}: {} is still open", secs(timeout), w.summary());
                    }
                }
            }
            _ => {}
        }

        let w = self.window(spec)?;
        let gone = || !unsafe { IsWindow(Some(w.handle())) }.as_bool();
        match cond {
            WaitFor::Appears(t) | WaitFor::Enabled(t) => {
                let enabled = matches!(cond, WaitFor::Enabled(_));
                let name = t.name.as_deref().unwrap_or("");
                if name.trim().is_empty() && t.id.is_none() {
                    bail!("give the name of the control to wait for");
                }
                loop {
                    let found = if t.id.is_some() { self.find(&w, t).ok() } else {
                        self.root(&w).ok().and_then(|r| self.find_by_name(&r, name, t.control_type.as_deref(), false))
                    };
                    if let Some(e) = found
                        && let Ok(n) = uia::node(&e)
                        && (!enabled || n.enabled)
                    {
                        let label = format!("{} \"{}\"", uia::type_name(n.ctype), n.name.trim());
                        let what = if enabled { "is enabled" } else { "appeared" };
                        return Ok(format!("{label} {what} after {} in {}", secs(started.elapsed().as_millis() as u64), w.process));
                    }
                    if gone() {
                        bail!("{} closed while waiting", w.process);
                    }
                    if !tick(self)? {
                        let what = if enabled { "became enabled" } else { "appeared" };
                        bail!("timed out after {}: no control named \"{name}\" {what} in {}", secs(timeout), w.process);
                    }
                }
            }
            WaitFor::Disappears(t) => {
                if t.is_empty() {
                    bail!("give the id or name of the control to wait for");
                }
                // An id pins one element; a name is searched again each time.
                let pinned = if t.id.is_some() { Some(self.find(&w, t)?) } else { None };
                loop {
                    let present = match &pinned {
                        Some(e) => uia::node(e).is_ok_and(|n| !n.offscreen),
                        None => self
                            .root(&w)
                            .ok()
                            .and_then(|r| self.find_by_name(&r, t.name.as_deref().unwrap_or(""), t.control_type.as_deref(), false))
                            .is_some(),
                    };
                    if !present {
                        return Ok(format!("the control is gone after {}", secs(started.elapsed().as_millis() as u64)));
                    }
                    if gone() {
                        return Ok(format!("{} closed", w.process));
                    }
                    if !tick(self)? {
                        bail!("timed out after {}: the control is still there", secs(timeout));
                    }
                }
            }
            WaitFor::Text(text) => {
                let needle = text.trim().to_lowercase();
                if needle.is_empty() {
                    bail!("give the text to wait for");
                }
                loop {
                    let root = self.root(&w)?;
                    let snap = self.snapshot(&root, 5000, false);
                    if let Some((_, line, _)) = snap.items.iter().find(|(_, l, _)| l.to_lowercase().contains(&needle)) {
                        return Ok(format!("found after {}: {line}", secs(started.elapsed().as_millis() as u64)));
                    }
                    if gone() {
                        bail!("{} closed while waiting", w.process);
                    }
                    if !tick(self)? {
                        bail!("timed out after {}: \"{text}\" didn't show up in {}", secs(timeout), w.process);
                    }
                }
            }
            WaitFor::Changes { scope, from_now } => {
                let max = 5000;
                let scope_root = if scope.is_empty() { None } else { Some(self.find(&w, scope)?) };
                let read = |this: &Self| -> Result<Vec<String>> {
                    let root = match &scope_root {
                        Some(e) => e.clone(),
                        None => this.root(&w)?,
                    };
                    Ok(this.snapshot(&root, max, false).items.into_iter().map(|(_, t, _)| t).collect())
                };
                let baseline = if !*from_now && scope_root.is_none() && self.cache_hwnd == w.hwnd && !self.last_lines.is_empty() {
                    self.last_lines.clone()
                } else {
                    read(self)?
                };
                loop {
                    if gone() {
                        return Ok(format!("{} closed", w.process));
                    }
                    let now = read(self)?;
                    if now != baseline {
                        let (added, removed) = diff_lines(&baseline, &now);
                        // Refresh ids so the new controls can be used straight away.
                        let full = self.read_into_cache(&w, self.config.max_read_items.max(1), false)?;
                        let mut used = vec![false; full.items.len()];
                        let mut out = format!(
                            "changed after {} in {}: {} new, {} gone (ids below are from a fresh read_window)\n",
                            secs(started.elapsed().as_millis() as u64),
                            w.process,
                            added.len(),
                            removed.len()
                        );
                        for line in added.iter().take(WAIT_MAX_DIFF) {
                            let id = full.items.iter().enumerate().position(|(i, (_, t, _))| !used[i] && t == *line);
                            match id {
                                Some(i) => {
                                    used[i] = true;
                                    let _ = writeln!(out, "+ e{} {line}", i + 1);
                                }
                                None => {
                                    let _ = writeln!(out, "+ {line}");
                                }
                            }
                        }
                        for line in removed.iter().take(WAIT_MAX_DIFF.saturating_sub(added.len().min(WAIT_MAX_DIFF))) {
                            let _ = writeln!(out, "- {line}");
                        }
                        if added.len() + removed.len() > WAIT_MAX_DIFF {
                            let _ = writeln!(out, "… more changes; read_window to see all");
                        }
                        self.log("wait_for", json!({ "window": w.summary(), "added": added.len(), "removed": removed.len() }));
                        return Ok(out);
                    }
                    if !tick(self)? {
                        bail!("timed out after {}: nothing changed in {}", secs(timeout), w.process);
                    }
                }
            }
            WaitFor::Window | WaitFor::WindowClosed => unreachable!(),
        }
    }

    fn press(&mut self, spec: &str, t: &Target) -> Result<String> {
        self.check_not_stopped()?;
        self.unfocused = None;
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
        let before: Vec<isize> = win::list(false).iter().filter(|o| o.pid == w.pid).map(|o| o.hwnd).collect();
        let front = win::foreground_root();
        let own = unsafe { e.CurrentNativeWindowHandle() }.ok().filter(|h| !h.is_invalid() && win::is_push_button(*h));
        let result = match own {
            // A window message doesn't hold UI Automation for the app while a dialog from the click is open.
            Some(h) => match win::click_button(h, PRESS_WAIT_MS as u32) {
                Some(true) => Some(Pressed::Done("pressed")),
                Some(false) => None,
                None => bail!("{} isn't responding (it may be hung)", w.process),
            },
            None => press_in_background(&e)?,
        };
        let how = match result {
            None => {
                // The app is still inside its click handler: usually a dialog it opened, which waits for an answer.
                let until = Instant::now() + Duration::from_millis(1000);
                let opened = loop {
                    let new: Vec<WindowInfo> =
                        win::list(false).into_iter().filter(|o| o.pid == w.pid && !before.contains(&o.hwnd)).collect();
                    if !new.is_empty() || Instant::now() >= until {
                        break new;
                    }
                    sleep(Duration::from_millis(100));
                };
                self.log("press", json!({ "window": w.summary(), "control": label, "how": "pressed, app busy" }));
                return Ok(if opened.is_empty() {
                    format!("pressed {label} in {}; the app is still busy with it and hasn't answered yet. Wait, then read the window again", w.process)
                } else {
                    let list: Vec<String> = opened.iter().map(WindowInfo::summary).collect();
                    format!("pressed {label} in {}; it opened {}, which waits for an answer. Read that window next", w.process, list.join(" and "))
                });
            }
            Some(Pressed::Done(how)) => {
                win::keep_front(front, w.hwnd);
                how.to_string()
            }
            Some(Pressed::NeedsClick) => {
                if !win::bring_to_front(w.handle()) {
                    bail!("{label} has no press action and the window couldn't be brought to the front for a click");
                }
                self.wait_for_free_keys()?;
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

    fn type_text(&mut self, spec: &str, t: &Target, text: &str, replace: bool, real_keys: bool) -> Result<String> {
        self.check_not_stopped()?;
        let w = self.window(spec)?;
        let last = self.take_unfocused(&w);
        let (target, filled) = if t.is_empty() {
            last.map_or((None, None), |u| (Some(u.element), u.filled))
        } else {
            let e = self.find_target(&w, t, true)?;
            let same = last.filter(|u| unsafe { self.auto.CompareElements(&u.element, &e) }.is_ok_and(|b| b.as_bool()));
            (Some(e), same.and_then(|u| u.filled))
        };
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
            let quiet = self.config.background_typing && !real_keys && win::foreground_root() != w.hwnd;
            match if quiet { self.without_focus(|| uia::set_value(e, text)) } else { None } {
                Some(done) => done?,
                None => uia::set_value(e, text)?,
            }
            self.unfocused = Some(Unfocused { hwnd: w.hwnd, element: e.clone(), filled: None });
            self.log("set_value", json!({ "window": w.summary(), "control": label, "chars": text.chars().count() }));
            return Ok(format!("set {label} to the text ({} chars)", text.chars().count()));
        }

        if let Some(e) = &target
            && self.config.background_typing
            && !real_keys
            && win::foreground_root() != w.hwnd
        {
            let n = uia::node(e)?;
            // Behind another window, the outline would point at the wrong thing.
            if win::on_top_at_center(&w, n.rect) {
                self.mark(n.rect, marker::Shape::Box);
                self.check_not_stopped()?;
            }
            // A covered Chromium page ignores values set from outside; bring it up for a moment.
            let peeked = (self.config.peek_covered && win::is_chromium(w.handle()) && !win::on_top_at_center(&w, n.rect))
                .then(|| win::peek(w.handle()));
            let front = win::foreground_root();
            let typed = self.without_focus(|| background::type_text(e, &n, text, filled.as_deref())).unwrap_or(Ok(background::Typed::NotPossible));
            win::keep_front(front, w.hwnd);
            if let Some(above) = peeked {
                win::unpeek(w.handle(), above);
            }
            let typed = typed?;
            let now_filled = if let background::Typed::Yes(v) = &typed { v.clone() } else { None };
            if !matches!(typed, background::Typed::NotPossible) {
                self.unfocused = Some(Unfocused { hwnd: w.hwnd, element: e.clone(), filled: now_filled });
                let chars = text.chars().count();
                self.log("type", json!({ "window": w.summary(), "control": label, "chars": chars, "background": true }));
                let note = match typed {
                    background::Typed::Differs(now) => format!("; the control changed it, and now holds \"{now}\""),
                    _ => String::new(),
                };
                return Ok(format!("typed {chars} chars into {label} in {} in the background{note}", w.process));
            }
        }
        if !win::bring_to_front(w.handle()) {
            bail!("couldn't bring {} to the front to type; ask the user to click it", w.process);
        }
        if let Some(e) = &target {
            self.focus(e).map_err(|err| anyhow!("couldn't focus {label}: {err}"))?;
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
        if let (Some(e), Some(_)) = (&target, &filled) {
            self.cursor_to_end(&w, e, filled.as_deref())?;
        }
        let total = text.chars().count();
        let mut typed = 0;
        input::type_text(text, thread, self.config.type_delay_ms, || {
            self.wait_for_free_keys().map_err(|e| anyhow!("{e} (typed {typed} of {total} characters)"))?;
            typed += 1;
            if win::foreground_root() != hwnd {
                bail!("focus moved to another window, so typing stopped partway");
            }
            Ok(())
        })?;
        self.log("type", json!({ "window": w.summary(), "control": label, "chars": text.chars().count() }));
        Ok(format!("typed {} chars into {label} in {}", text.chars().count(), w.process))
    }

    /// Runs `f` with UI Automation's habit of focusing a control before acting on it turned off:
    /// that would bring the window to the front. None if this Windows can't turn it off.
    fn without_focus<R>(&self, f: impl FnOnce() -> R) -> Option<R> {
        let auto: IUIAutomation2 = self.auto.cast().ok()?;
        unsafe { auto.SetAutoSetFocus(false) }.ok()?;
        let r = f();
        let _ = unsafe { auto.SetAutoSetFocus(true) };
        Some(r)
    }

    /// The control last filled in `w` without focus, if nothing else was used since.
    fn take_unfocused(&mut self, w: &WindowInfo) -> Option<Unfocused> {
        self.unfocused.take().filter(|u| u.hwnd == w.hwnd && uia::node(&u.element).is_ok())
    }

    /// Focuses a control and waits until it says it has the focus. Browsers take a moment after
    /// their window comes to the front, and lose keys sent before that.
    fn focus(&self, e: &IUIAutomationElement) -> Result<()> {
        unsafe { e.SetFocus() }?;
        for _ in 0..25 {
            if unsafe { e.CurrentHasKeyboardFocus() }.is_ok_and(|b| b.as_bool()) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        Ok(())
    }

    /// After a background fill the cursor may still be at the start; typing would have left it at
    /// the end. Only if the field still holds what was filled in.
    fn cursor_to_end(&self, w: &WindowInfo, e: &IUIAutomationElement, filled: Option<&str>) -> Result<()> {
        if filled.is_none() || uia::raw_value(e).as_deref() != filled {
            return Ok(());
        }
        self.wait_for_free_keys()?;
        if win::foreground_root() != w.hwnd {
            bail!("focus moved to another window, so nothing was typed");
        }
        for c in keys::parse("end")? {
            keys::send(&c, self.config.type_delay_ms.max(20))?;
        }
        Ok(())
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
        if !ok {
            bail!("Windows refused to bring {} to the front", w.process);
        }
        // A minimized window plays a restore animation; until it ends, screenshots come back black.
        let now = win::settle(w.handle()).unwrap_or(w);
        Ok(format!("{} is in front", now.summary()))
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

    /// The control with the keyboard focus.
    fn focused(&self) -> Option<(IUIAutomationElement, uia::Node)> {
        let e = unsafe { self.auto.GetFocusedElement() }.ok()?;
        let n = uia::node(&e).ok()?;
        Some((e, n))
    }

    /// After a confirm popup: brings `w` back to the front and the focus back to `e`.
    fn back_to(&self, w: &WindowInfo, e: Option<&IUIAutomationElement>) -> Result<()> {
        self.front(w)?;
        if let Some(e) = e {
            self.focus(e).map_err(|err| anyhow!("couldn't put the focus back after asking the user, so no keys were sent: {err}"))?;
        }
        Ok(())
    }

    /// Before a key reaches the focused control, asks the user first when it would type into a
    /// password field, or when Space or Enter would press a control with a confirm word (or Enter
    /// a dialog's default button with one). `allowed` remembers what they allowed in this call.
    /// Ok(Some(message)) = the user declined.
    fn check_key(&self, w: &WindowInfo, c: &keys::Combo, allowed: &mut HashSet<String>) -> Result<Option<String>> {
        let types = keys::types_text(c);
        let activates = keys::activates(c);
        if !types && !activates {
            return Ok(None);
        }
        let Some((e, n)) = self.focused() else { return Ok(None) };
        let kind = uia::type_name(n.ctype);
        let label = format!("{kind} \"{}\"", n.name.trim());
        let place = format!("in {} (\"{}\")", w.process, w.title);
        // (what the user allows, the question, what to report if they decline)
        let mut asks: Vec<(String, String, String)> = Vec::new();
        if types && n.password && self.config.confirm_password_fields {
            asks.push((
                format!("password {label}"),
                format!("An AI agent wants to type keys into a password field ({label}) {place}. Allow it?"),
                "The user declined typing into the password field. Don't retry unless they ask.".into(),
            ));
        }
        if activates && !is_text_field(&n)
            && let Some(word) = self.config.risky_word(&n.name)
        {
            asks.push((
                label.clone(),
                format!("An AI agent wants to press {} on {label} {place}.\n\nThis matches the confirm word \"{word}\". Allow it?", c.name),
                format!("The user declined: {} on {label}. Don't retry unless they ask.", c.name),
            ));
        }
        if keys::is_enter(c) && kind != "Button"
            && let Some(def) = win::default_button_text()
            && let Some(word) = self.config.risky_word(&def)
        {
            let button = format!("Button \"{def}\"");
            asks.push((
                button.clone(),
                format!("An AI agent wants to press {} {place}, which presses the default button {button}.\n\nThis matches the confirm word \"{word}\". Allow it?", c.name),
                format!("The user declined: {} would press {button}. Don't retry unless they ask.", c.name),
            ));
        }
        let mut asked = false;
        for (what, question, declined) in asks {
            if allowed.contains(&what) {
                continue;
            }
            asked = true;
            let ok = self.confirm(&question);
            self.log("confirm", json!({ "window": w.summary(), "control": what, "keys": c.name, "allowed": ok }));
            if !ok {
                return Ok(Some(declined));
            }
            allowed.insert(what);
        }
        if asked {
            self.back_to(w, Some(&e))?;
        }
        Ok(None)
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
        let unfocused = self.take_unfocused(&w);
        self.front(&w)?;
        if let Some(u) = &unfocused {
            self.focus(&u.element).map_err(|err| anyhow!("couldn't focus the control that was typed into, so no keys were sent: {err}"))?;
        }
        std::thread::sleep(std::time::Duration::from_millis(40));
        if let Some(u) = &unfocused {
            self.cursor_to_end(&w, &u.element, u.filled.as_deref())?;
        }
        // Delete etc. in a text field is editing; elsewhere (a file list) it may destroy something.
        let start = self.focused();
        let in_text = start.as_ref().is_some_and(|(_, n)| is_text_field(n));
        if !in_text && combos.iter().any(|c| self.config.risky_word(&c.name).is_some()) {
            for c in &combos {
                if let Some(msg) = self.confirm_risky(&w, &format!("the key {}", c.name), &c.name, "press") {
                    return Ok(msg);
                }
            }
            self.back_to(&w, start.as_ref().map(|(e, _)| e))?;
        }
        let gap = self.config.type_delay_ms.max(20);
        let mut allowed = HashSet::new();
        let mut sent = 0;
        for _ in 0..repeat {
            for c in &combos {
                self.wait_for_free_keys()?;
                if win::foreground_root() != w.hwnd {
                    bail!("focus moved to another window, so the keys stopped before {}", c.name);
                }
                if let Some(msg) = self.check_key(&w, c, &mut allowed)? {
                    let before = if sent > 0 { format!(" The {sent} key(s) before it were sent.") } else { String::new() };
                    return Ok(format!("{msg}{before}"));
                }
                keys::send(c, gap)?;
                sent += 1;
            }
        }
        let names: Vec<&str> = combos.iter().map(|c| c.name.as_str()).collect();
        let times = if repeat > 1 { format!(" ×{repeat}") } else { String::new() };
        self.log("keys", json!({ "window": w.summary(), "keys": names, "repeat": repeat }));
        Ok(format!("pressed {}{times} in {}", names.join(" "), w.process))
    }

    fn click(&mut self, spec: &str, t: &Target, point: Option<(f64, f64)>, button: Option<&str>, double: bool) -> Result<String> {
        self.check_not_stopped()?;
        self.unfocused = None;
        let button = input::Button::parse(button)?;
        let w = self.window(spec)?;
        let elem = if t.is_empty() || t.is_ocr() { None } else { Some(self.find(&w, t)?) };
        if t.is_empty() && point.is_none() {
            bail!("give an id or name, text, or x and y from a screenshot");
        }
        self.front(&w)?;
        let ocr = if t.is_ocr() { Some(self.ocr_target(&w, t)?) } else { None };
        let (sx, sy) = match &ocr {
            Some((_, r)) => ((r.left + r.right) / 2, (r.top + r.bottom) / 2),
            None => self.point_for(&w, elem.as_ref(), point)?,
        };
        let top = root_at((sx, sy));
        if top != w.hwnd {
            bail!("another window ({}) covers that point; it wasn't clicked", win::describe(top));
        }
        let (label, name) = match &ocr {
            Some((text, _)) => (format!("text \"{text}\""), text.clone()),
            None => self.label_at(elem.as_ref(), (sx, sy)),
        };
        if let Some(msg) = self.confirm_risky(&w, &label, &name, "click") {
            return Ok(msg);
        }
        match (elem.as_ref().and_then(|e| uia::node(e).ok()), &ocr) {
            (Some(n), _) => self.mark(n.rect, marker::Shape::Box),
            (None, Some((_, r))) => self.mark(*r, marker::Shape::Box),
            (None, None) => self.mark(marker::point(sx, sy), marker::Shape::Ring),
        }
        self.front(&w)?;
        self.wait_for_free_keys()?;
        if win::foreground_root() != w.hwnd {
            bail!("focus moved to another window, so nothing was clicked");
        }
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

    fn scroll(&mut self, spec: &str, t: &Target, direction: Option<&str>, amount: u32, to: Option<&str>) -> Result<String> {
        self.check_not_stopped()?;
        let dir = direction.map(|d| d.trim().to_lowercase()).filter(|d| !d.is_empty());
        let (horizontal, forward) = match dir.as_deref() {
            Some("down") | None => (false, true),
            Some("up") => (false, false),
            Some("right") => (true, true),
            Some("left") => (true, false),
            Some(o) => bail!("unknown direction \"{o}\"; use up, down, left or right"),
        };
        let to = to.map(|v| v.trim().to_lowercase()).filter(|v| !v.is_empty());
        if dir.is_none() && to.is_none() {
            bail!("give a direction (up, down, left, right) or to (top, bottom, a percentage, or view)");
        }
        let amount = amount.clamp(1, 50);
        let w = self.window(spec)?;
        if to.as_deref() == Some("view") {
            if t.is_empty() {
                bail!("to=\"view\" needs the control to bring into view, by id or name");
            }
            let e = self.find(&w, t)?;
            let n = uia::node(&e)?;
            let label = format!("{} \"{}\"", uia::type_name(n.ctype), uia::clip(n.name.trim(), 60));
            if !bring_into_view(&e) {
                bail!("{label} can't be scrolled into view here; scroll the page with a direction instead");
            }
            self.log("scroll", json!({ "window": w.summary(), "target": label, "to": "view" }));
            return Ok(format!("scrolled {label} into view; read the window again to use it"));
        }
        let start = if t.is_empty() { self.root(&w)? } else { self.find(&w, t)? };
        if let Some(to) = &to {
            let pct: f64 = match to.as_str() {
                "top" | "start" | "left" => 0.0,
                "bottom" | "end" | "right" => 100.0,
                v => v
                    .trim_end_matches('%')
                    .trim()
                    .parse::<f64>()
                    .map_err(|_| anyhow!("unknown to \"{v}\"; use top, bottom, a percentage like 50, or view"))?
                    .clamp(0.0, 100.0),
            };
            let Some((e, p)) = self.scrollable(&start, horizontal) else {
                bail!("this area has no scroll position to jump to; scroll it with a direction and amount instead");
            };
            let (h, v) = if horizontal { (pct, UIA_ScrollPatternNoScroll) } else { (UIA_ScrollPatternNoScroll, pct) };
            unsafe { p.SetScrollPercent(h, v) }?;
            // Browsers report the new position a moment later.
            let at = || unsafe { if horizontal { p.CurrentHorizontalScrollPercent() } else { p.CurrentVerticalScrollPercent() } }.unwrap_or(-1.0);
            let mut now = at();
            for _ in 0..30 {
                if now < 0.0 || (now - pct).abs() < 1.0 {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
                now = at();
            }
            let n = uia::node(&e)?;
            let label = format!("{} \"{}\"", uia::type_name(n.ctype), uia::clip(n.name.trim(), 60));
            self.log("scroll", json!({ "window": w.summary(), "target": label, "to": pct }));
            let pos = if now >= 0.0 { format!(", now at {now:.0}%") } else { String::new() };
            return Ok(format!("scrolled {label} to {pct:.0}%{pos}; read the window again to see what's visible"));
        }
        let direction = dir.as_deref().unwrap_or("down");
        if let Some((e, p)) = self.scrollable(&start, horizontal) {
            let at = |p: &IUIAutomationScrollPattern| unsafe { if horizontal { p.CurrentHorizontalScrollPercent() } else { p.CurrentVerticalScrollPercent() } }.unwrap_or(-1.0);
            let before = at(&p);
            let step: ScrollAmount = if forward { ScrollAmount_SmallIncrement } else { ScrollAmount_SmallDecrement };
            let (h, v) = if horizontal { (step, ScrollAmount_NoAmount) } else { (ScrollAmount_NoAmount, step) };
            for _ in 0..amount {
                self.check_not_stopped()?;
                unsafe { p.Scroll(h, v) }?;
            }
            let mut pct = at(&p);
            for _ in 0..4 {
                if pct < 0.0 || (pct - before).abs() >= 0.01 {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
                pct = at(&p);
            }
            let n = uia::node(&e)?;
            let label = format!("{} \"{}\"", uia::type_name(n.ctype), uia::clip(n.name.trim(), 60));
            self.log("scroll", json!({ "window": w.summary(), "target": label, "direction": direction, "amount": amount }));
            if pct >= 0.0 && (pct - before).abs() < 0.01 {
                let edge = if forward { "end" } else { "start" };
                return Ok(format!("{label} didn't move: it's already at the {edge} ({pct:.0}%)"));
            }
            let pos = if pct >= 0.0 { format!(", now at {pct:.0}%") } else { String::new() };
            return Ok(format!("scrolled {label} {direction} by {amount}{pos}; read the window again to see what's visible"));
        }
        // No scroll pattern: turn the mouse wheel over the target, or over a browser's page area.
        self.front(&w)?;
        let frame = capture::frame(w.handle());
        let area = match (t.is_empty(), win::web_content(w.handle())) {
            (true, Some((_, r))) => r,
            _ => {
                let r = uia::node(&start)?.rect;
                if r.right > r.left && r.bottom > r.top { r } else { frame }
            }
        };
        // Keep to the part of the window that's on screen.
        let area = RECT {
            left: area.left.max(frame.left),
            top: area.top.max(frame.top),
            right: area.right.min(frame.right),
            bottom: area.bottom.min(frame.bottom),
        };
        if !win::on_top_at_center(&w, area) {
            bail!("another window covers the area to scroll, so the wheel wasn't turned");
        }
        let (cx, cy) = ((area.left + area.right) / 2, (area.top + area.bottom) / 2);
        let before = capture::fingerprint(area);
        self.wait_for_free_keys()?;
        input::wheel(cx, cy, if forward { amount as i32 } else { -(amount as i32) }, horizontal)?;
        self.log("scroll", json!({ "window": w.summary(), "wheel": true, "direction": direction, "amount": amount }));
        // Smooth scrolling takes a moment; watch for the picture to change.
        let mut moved = before.is_none();
        for _ in 0..8 {
            if moved {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(75));
            moved = capture::fingerprint(area) != before;
        }
        if !moved {
            return Ok(format!(
                "turned the mouse wheel {direction} {amount} notches over {}, but nothing on screen moved: it may \
                 already be at the {}, or the pointer wasn't over a part that scrolls. Try scroll with an id or name, \
                 or click inside the page and use press_keys (pagedown, home, end).",
                w.process,
                if forward { "end" } else { "start" }
            ));
        }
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

    /// Screen point of a control, or of x,y in the window's latest screenshot. The window must be in front.
    fn read_text(&mut self, spec: &str, max_items: Option<usize>) -> Result<String> {
        let w = self.window(spec)?;
        let max = max_items.unwrap_or(self.config.max_read_items).clamp(1, 5000);
        let (phrases, language) = self.ocr(&w)?;
        self.log("read_text", json!({ "window": w.summary(), "phrases": phrases.len() }));
        let mut out = format!("window {}\ntext read by OCR ({language}); it can misread, so check before acting on it\n", w.summary());
        if phrases.is_empty() {
            out.push_str("(no text found; try screenshot)\n");
        }
        for (i, (text, _)) in phrases.iter().take(max).enumerate() {
            let _ = writeln!(out, "t{} \"{}\"", i + 1, uia::clip(text, 200));
        }
        if phrases.len() > max {
            let _ = writeln!(out, "… stopped at {max} phrases; pass a larger max_items to see more");
        }
        out.push_str("… click a phrase with its t id; t ids last until the next read_text of this window\n");
        self.texts = (w.hwnd, phrases);
        Ok(out)
    }

    /// OCR of the whole window: phrases placed relative to its top-left corner, and the language used.
    fn ocr(&self, w: &WindowInfo) -> Result<(Vec<(String, RECT)>, String)> {
        let (img, origin) = capture::grab(w.handle())?;
        let (phrases, language) = ocr::recognize(&img, capture::monitor_dpi(w.handle()))?;
        let f = capture::frame(w.handle());
        let (dx, dy) = (origin.0 - f.left, origin.1 - f.top);
        let placed = phrases
            .into_iter()
            .map(|p| (p.text, RECT { left: p.rect.0 + dx, top: p.rect.1 + dy, right: p.rect.2 + dx, bottom: p.rect.3 + dy }))
            .collect();
        Ok((placed, language))
    }

    /// The phrase a t id or `text` points at, with its screen rectangle.
    fn ocr_target(&mut self, w: &WindowInfo, t: &Target) -> Result<(String, RECT)> {
        let (text, r) = if let Some(want) = &t.text {
            let norm = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
            let want = norm(want);
            if want.is_empty() {
                bail!("give the text to click");
            }
            let (phrases, _) = self.ocr(w)?;
            // Last, letters OCR often mixes up with digits count as the same: o/0, l/I/1.
            let fold = |s: &str| s.chars().map(|c| match c { 'o' => '0', 'l' | 'i' | '|' => '1', c => c }).collect::<String>();
            let tests: [&dyn Fn(&str) -> bool; 3] =
                // Partial matches only for 3 or more letters: "0" would match "101".
                [&|p| norm(p) == want, &|p| want.chars().count() >= 3 && norm(p).contains(&want), &|p| fold(&norm(p)) == fold(&want)];
            let f = capture::frame(w.handle());
            let (fw, fh) = ((f.right - f.left).max(1), (f.bottom - f.top).max(1));
            // This search counts as a read_text, so the ids it mentions work.
            self.texts = (w.hwnd, phrases.clone());
            let mut pick = None;
            for test in tests {
                let hits: Vec<usize> = (0..phrases.len()).filter(|&i| test(&phrases[i].0)).collect();
                match hits.as_slice() {
                    [] => continue,
                    [i] => pick = Some(phrases[*i].clone()),
                    many => {
                        let place = |r: &RECT| {
                            let (cx, cy) = ((r.left + r.right) / 2, (r.top + r.bottom) / 2);
                            let v = if cy < fh / 3 { "top" } else if cy < fh * 2 / 3 { "middle" } else { "bottom" };
                            let h = if cx < fw / 3 { "left" } else if cx < fw * 2 / 3 { "center" } else { "right" };
                            format!("{v} {h}")
                        };
                        let list: Vec<String> = many.iter().take(8).map(|&i| format!("t{} \"{}\" ({})", i + 1, phrases[i].0, place(&phrases[i].1))).collect();
                        bail!("OCR reads \"{want}\" in {} places in {}: {}; click the one you mean by its t id", many.len(), w.process, list.join(", "));
                    }
                }
                break;
            }
            pick.ok_or_else(|| anyhow!("OCR found no text \"{want}\" in {}; read_text shows what it reads", w.process))?
        } else {
            let id = t.id.as_deref().unwrap_or("").trim();
            let idx: usize = id[1..].parse().map_err(|_| anyhow!("bad id \"{id}\"; text ids look like t3"))?;
            if self.texts.0 != w.hwnd {
                bail!("t ids belong to the last read_text of this window; call read_text first");
            }
            self.texts.1.get(idx.wrapping_sub(1)).cloned().ok_or_else(|| anyhow!("no {id} in the last read_text"))?
        };
        let f = capture::frame(w.handle());
        Ok((text, RECT { left: r.left + f.left, top: r.top + f.top, right: r.right + f.left, bottom: r.bottom + f.top }))
    }

    fn point_for(&self, w: &WindowInfo, elem: Option<&IUIAutomationElement>, point: Option<(f64, f64)>) -> Result<(i32, i32)> {
        if let Some(e) = elem {
            bring_into_view(e);
            let r = uia::node(e)?.rect;
            if r.right <= r.left || r.bottom <= r.top {
                bail!("that control has no on-screen position");
            }
            return Ok(((r.left + r.right) / 2, (r.top + r.bottom) / 2));
        }
        let (x, y) = point.ok_or_else(|| anyhow!("give an id or name, or x and y from a screenshot"))?;
        let f = capture::frame(w.handle());
        // Without a screenshot from this session, the scale of x,y isn't known, and guessing it has
        // sent clicks to the wrong place (such as a browser's Back button).
        let Some(&Shot { offset: off, scale, size }) = self.shots.get(&w.hwnd) else {
            bail!("x,y are pixels of this window's latest screenshot, and there is none yet in this session (winpilot \
                   may have restarted); take a screenshot of {} first. Nothing was done", w.process);
        };
        if size != (f.right - f.left, f.bottom - f.top) {
            bail!("{} changed size since its latest screenshot, so x,y would land in the wrong place; take a new \
                   screenshot first. Nothing was done", w.process);
        }
        // Follows the window if it only moved.
        let p = (f.left + off.0 + (x / scale).round() as i32, f.top + off.1 + (y / scale).round() as i32);
        if p.0 < f.left || p.0 >= f.right || p.1 < f.top || p.1 >= f.bottom {
            bail!("({x}, {y}) is outside {}; use coordinates from its latest screenshot", w.process);
        }
        Ok(p)
    }

    /// Describes what's at a screen point: the given control, or whatever control is there.
    fn label_at(&self, elem: Option<&IUIAutomationElement>, (x, y): (i32, i32)) -> (String, String) {
        let hit = match elem {
            Some(e) => Some(e.clone()),
            None => unsafe { self.auto.ElementFromPoint(POINT { x, y }) }.ok(),
        };
        match hit.as_ref().and_then(|e| uia::node(e).ok()) {
            Some(n) => (format!("{} \"{}\"", uia::type_name(n.ctype), n.name.trim()), n.name),
            None => (format!("the point {x},{y}"), String::new()),
        }
    }

    fn drag(&mut self, spec: &str, from: &Target, from_pt: Option<(f64, f64)>, to: &Target, to_pt: Option<(f64, f64)>, to_window: Option<&str>) -> Result<String> {
        self.check_not_stopped()?;
        self.unfocused = None;
        let w = self.window(spec)?;
        let w2 = match to_window {
            Some(t) => self.window(t)?,
            None => w.clone(),
        };
        if from.is_empty() && from_pt.is_none() {
            bail!("say where to start: from_id, from_name, or from_x and from_y from a screenshot");
        }
        if to.is_empty() && to_pt.is_none() {
            bail!("say where to drop: to_id, to_name, or to_x and to_y from a screenshot");
        }
        let src = if from.is_empty() { None } else { Some(self.find(&w, from)?) };
        let dst = if to.is_empty() { None } else { Some(self.find(&w2, to)?) };
        if w2.hwnd != w.hwnd {
            self.front(&w2)?;
        }
        self.front(&w)?;
        let a = self.point_for(&w, src.as_ref(), from_pt)?;
        let b = self.point_for(&w2, dst.as_ref(), to_pt)?;
        if root_at(a) != w.hwnd {
            bail!("another window covers the start point; nothing was dragged");
        }
        if root_at(b) != w2.hwnd {
            bail!("another window covers the drop point; move the windows so both points show. Nothing was dragged");
        }
        let (mut from_label, from_name) = self.label_at(src.as_ref(), a);
        let (mut to_label, _) = self.label_at(dst.as_ref(), b);
        // Unnamed things such as a canvas say nothing by type alone; say where instead.
        if let (None, Some((x, y))) = (&src, from_pt) {
            from_label = format!("from {x},{y} ({from_label})");
        }
        if let (None, Some((x, y))) = (&dst, to_pt) {
            to_label = format!("{x},{y}");
        }
        if let Some(msg) = self.confirm_risky(&w, &from_label, &from_name, "drag") {
            return Ok(msg);
        }
        self.mark(marker::point(a.0, a.1), marker::Shape::Ring);
        self.mark(marker::point(b.0, b.1), marker::Shape::Ring);
        self.front(&w)?;
        self.wait_for_free_keys()?;
        if win::foreground_root() != w.hwnd {
            bail!("focus moved to another window, so nothing was dragged");
        }
        input::drag(a, b)?;
        self.log("drag", json!({ "window": w.summary(), "from": from_label, "to": to_label, "to_window": w2.summary() }));
        Ok(if w2.hwnd != w.hwnd {
            format!("dragged {from_label} from {} to {to_label} in {}", w.process, w2.summary())
        } else {
            format!("dragged {from_label} to {to_label} in {}", w.process)
        })
    }

    fn draw(&mut self, spec: &str, strokes: &[Vec<(f64, f64)>]) -> Result<String> {
        self.check_not_stopped()?;
        self.unfocused = None;
        if strokes.is_empty() || strokes.iter().any(|s| s.len() < 2) {
            bail!("each stroke needs at least 2 points, as [[x, y], [x, y], ...] in pixels of the window's latest screenshot");
        }
        if strokes.len() > 200 {
            bail!("at most 200 strokes in one draw call");
        }
        let total: usize = strokes.iter().map(Vec::len).sum();
        if total > 20_000 {
            bail!("{total} points in one draw call; at most 20000");
        }
        let w = self.window(spec)?;
        self.front(&w)?;
        let mut mapped = Vec::with_capacity(strokes.len());
        for s in strokes {
            let pts = s.iter().map(|p| self.point_for(&w, None, Some(*p))).collect::<Result<Vec<_>>>()?;
            if let Some(i) = pts.iter().position(|p| root_at(*p) != w.hwnd) {
                let (x, y) = s[i];
                bail!("another window covers the point {x},{y}; nothing was drawn");
            }
            mapped.push(pts);
        }
        let (label, name) = self.label_at(None, mapped[0][0]);
        if let Some(msg) = self.confirm_risky(&w, &label, &name, "draw on") {
            return Ok(msg);
        }
        self.mark(marker::point(mapped[0][0].0, mapped[0][0].1), marker::Shape::Ring);
        // The pointer goes back once, after the last stroke.
        let _hold = input::hold_pointer();
        for (i, pts) in mapped.iter().enumerate() {
            self.check_not_stopped()?;
            if i == 0 {
                self.front(&w)?;
            }
            self.wait_for_free_keys()?;
            if win::foreground_root() != w.hwnd {
                bail!("focus moved to another window, so only {i} of {} strokes were drawn", mapped.len());
            }
            input::stroke(pts)?;
        }
        self.log("draw", json!({ "window": w.summary(), "on": label, "strokes": strokes.len(), "points": total }));
        let n = |v: f64| (v * 10.0).round() / 10.0;
        if let [one] = strokes {
            let ((x0, y0), (x1, y1)) = (one[0], one[one.len() - 1]);
            return Ok(format!(
                "drew one stroke through {} points, from {},{} to {},{}, on {label} in {}",
                one.len(),
                n(x0),
                n(y0),
                n(x1),
                n(y1),
                w.process
            ));
        }
        Ok(format!("drew {} strokes ({total} points) on {label} in {}", strokes.len(), w.process))
    }

    fn clipboard(&mut self, action: &str, text: Option<&str>, files: &[String], image: Option<&str>) -> Result<String> {
        self.check_not_stopped()?;
        match action.trim().to_ascii_lowercase().as_str() {
            "read" | "get" | "paste" => {
                let c = clipboard::read()?;
                self.log("clipboard", json!({ "action": "read" }));
                Ok(match c {
                    clipboard::Content::Text { text, cut } => {
                        let more = if cut { "\n… cut here; the clipboard holds more" } else { "" };
                        format!("the clipboard holds text ({} characters):\n{text}{more}", text.chars().count())
                    }
                    clipboard::Content::Files(f) => format!("the clipboard holds {} copied file(s):\n{}", f.len(), f.join("\n")),
                    clipboard::Content::Image { width, height } => {
                        format!("the clipboard holds a picture, {width}x{height} px; paste it into an app and screenshot that to see it")
                    }
                    clipboard::Content::Private => "the clipboard holds something an app marked private (like a password from a password \
                         manager), so winpilot didn't read it"
                        .to_string(),
                    clipboard::Content::Empty => "the clipboard is empty".to_string(),
                    clipboard::Content::Other => "the clipboard holds something other than text, files or a picture".to_string(),
                })
            }
            "write" | "set" | "copy" => {
                let given = text.is_some() as u8 + !files.is_empty() as u8 + image.is_some() as u8;
                if given != 1 {
                    bail!("give exactly one of text, files or image to write");
                }
                if let Some(t) = text {
                    clipboard::write_text(t)?;
                    self.log("clipboard", json!({ "action": "write", "chars": t.chars().count() }));
                    return Ok(format!("copied {} characters of text; paste with press_keys ctrl+v", t.chars().count()));
                }
                if let Some(i) = image {
                    let path = existing_path(i)?;
                    let img = image::open(&path).map_err(|e| anyhow!("can't open {} as a picture: {e}", path.display()))?.to_rgb8();
                    clipboard::write_image(&img)?;
                    self.log("clipboard", json!({ "action": "write", "image": path }));
                    return Ok(format!(
                        "copied the picture {} ({}x{}); paste with press_keys ctrl+v",
                        path.display(),
                        img.width(),
                        img.height()
                    ));
                }
                let paths = files.iter().map(|f| existing_path(f)).collect::<Result<Vec<_>>>()?;
                clipboard::write_files(&paths)?;
                self.log("clipboard", json!({ "action": "write", "files": paths }));
                let list: Vec<String> = paths.iter().map(|p| p.display().to_string()).collect();
                Ok(format!(
                    "copied {} file(s) as Explorer does: {}. Paste with press_keys ctrl+v to attach or copy them",
                    paths.len(),
                    list.join(", ")
                ))
            }
            other => bail!("action must be read or write, not \"{other}\""),
        }
    }

    fn screenshot(&mut self, spec: &str, max_side: Option<u32>, save_to: Option<&str>) -> Result<Screenshot> {
        let w = self.window(spec)?;
        let (img, origin) = capture::grab(w.handle())?;
        let saved = match save_to {
            Some(p) => {
                let path = save_path(p, &w.process)?;
                img.save(&path).map_err(|e| anyhow!("couldn't save {}: {e}", path.display()))?;
                Some(path)
            }
            None => None,
        };
        let shot = capture::encode(&img, origin, max_side.unwrap_or(1280).clamp(200, 2560), 70)?;
        let f = capture::frame(w.handle());
        let s = Shot { offset: (shot.origin.0 - f.left, shot.origin.1 - f.top), scale: shot.scale, size: (f.right - f.left, f.bottom - f.top) };
        self.shots.insert(w.hwnd, s);
        self.log("screenshot", json!({ "window": w.summary(), "w": shot.width, "h": shot.height, "saved": saved }));
        let mut text = format!(
            "{} screenshot {}x{} px. To click something in it, call click with this window and x,y in these image pixels.",
            w.summary(),
            shot.width,
            shot.height
        );
        if let Some(p) = saved {
            let _ = write!(text, " Saved the full-size picture ({}x{}) to {}", img.width(), img.height(), p.display());
        }
        Ok(Screenshot { text, jpeg: shot.jpeg })
    }
}

/// How long `press` waits for the app's click handler before reporting it as busy.
const PRESS_WAIT_MS: u64 = 1500;

struct SendElement(IUIAutomationElement);
// SAFETY: the engine runs UI Automation in the multithreaded apartment, where elements may be used from any thread.
unsafe impl Send for SendElement {}

/// Presses on a helper thread, so an app that opens a modal dialog from the click doesn't hold the
/// engine until the dialog closes. None if the app hasn't returned after [`PRESS_WAIT_MS`]; the
/// helper finishes on its own when it does.
fn press_in_background(e: &IUIAutomationElement) -> Result<Option<Pressed>> {
    let (tx, rx) = mpsc::channel();
    let el = SendElement(e.clone());
    std::thread::Builder::new().name("winpilot-press".into()).spawn(move || {
        let el = el;
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let _ = tx.send(uia::press(&el.0));
    })?;
    match rx.recv_timeout(Duration::from_millis(PRESS_WAIT_MS)) {
        Ok(r) => r.map(Some),
        Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
        Err(mpsc::RecvTimeoutError::Disconnected) => bail!("the press crashed; try again"),
    }
}

/// Adds words to Windows error codes that would otherwise reach the caller as bare numbers.
fn explain(e: anyhow::Error) -> anyhow::Error {
    let text = format!("{e:#}");
    let words = [
        ("0x80131505", "the app didn't answer in time; it may be busy, or waiting on a dialog it opened (see list_windows)"),
        ("0x80040201", "that control is gone; read the window again"),
        ("0x80040200", "that control isn't enabled"),
        ("0x80040202", "that control has no point that can be clicked"),
        ("0x80131509", "the app refused that action on this control"),
        ("0x80070005", "access denied"),
    ];
    match words.iter().find(|(code, _)| text.contains(code)) {
        Some((_, w)) => anyhow!("{text} ({w})"),
        None => e,
    }
}

/// The top-level window at a screen point.
/// A field where keys type text, so Delete or Space there is editing.
fn is_text_field(n: &uia::Node) -> bool {
    matches!(uia::type_name(n.ctype), "Edit" | "Document")
}

fn root_at((x, y): (i32, i32)) -> isize {
    unsafe { GetAncestor(WindowFromPoint(POINT { x, y }), GA_ROOT) }.0 as isize
}

/// A full path that exists, for files to put on the clipboard.
fn existing_path(spec: &str) -> Result<std::path::PathBuf> {
    let p = std::path::PathBuf::from(spec.trim());
    if !p.is_absolute() {
        bail!("{spec} isn't a full path; give one like C:\\Users\\Name\\Pictures\\photo.png");
    }
    if !p.exists() {
        bail!("{} doesn't exist", p.display());
    }
    Ok(p)
}

/// Where to save a screenshot: the file given, or a new file in the folder given. Never overwrites.
fn save_path(spec: &str, process: &str) -> Result<std::path::PathBuf> {
    let p = std::path::PathBuf::from(spec.trim());
    if !p.is_absolute() {
        bail!("save_to must be a full path like C:\\Users\\Name\\Pictures\\shot.png, or a folder");
    }
    let path = if p.is_dir() || spec.trim().ends_with(['\\', '/']) {
        if !p.is_dir() {
            bail!("the folder {} doesn't exist", p.display());
        }
        let stem: String = process.trim_end_matches(".exe").chars().filter(|c| c.is_ascii_alphanumeric()).collect();
        let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
        let base = format!("winpilot-{stem}-{:04}{:02}{:02}-{:02}{:02}{:02}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond);
        let mut path = p.join(format!("{base}.png"));
        let mut n = 2;
        while path.exists() {
            path = p.join(format!("{base}-{n}.png"));
            n += 1;
        }
        path
    } else {
        p
    };
    if !matches!(path.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase).as_deref(), Some("png" | "jpg" | "jpeg")) {
        bail!("save_to must end in .png or .jpg, or be a folder");
    }
    if path.exists() {
        bail!("{} already exists; winpilot doesn't overwrite files, so pick another name", path.display());
    }
    if !path.parent().is_some_and(|d| d.is_dir()) {
        bail!("the folder for {} doesn't exist", path.display());
    }
    Ok(path)
}
