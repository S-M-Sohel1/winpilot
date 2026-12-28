//! Top-level window listing, lookup and focusing.

use crate::config::norm_process;
use anyhow::{Result, anyhow};
use serde::Serialize;
use std::ffi::c_void;
use windows::Win32::Foundation::{CloseHandle, ERROR_TIMEOUT, GetLastError, HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
use windows::Win32::System::Threading::{
    OpenProcessToken, AttachThreadInput, GetCurrentThreadId, OpenProcess, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BM_CLICK, DC_HASDEFID, DM_GETDEFID, GA_PARENT, GUITHREADINFO, GWL_STYLE, GetDlgItem, GetGUIThreadInfo, SMTO_ABORTIFHUNG,
    SendMessageTimeoutW, WS_CHILD,
    BringWindowToTop, EnumChildWindows, EnumWindows, GA_ROOT, GW_HWNDPREV, GW_OWNER, GWL_EXSTYLE, GetAncestor, GetClassNameW,
    GetForegroundWindow, GetWindow, GetWindowLongW, GetWindowRect, GetWindowTextLengthW, GetWindowTextW,
    GetWindowThreadProcessId, HWND_NOTOPMOST, HWND_TOPMOST, IsIconic, IsWindowVisible, SW_RESTORE, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SetForegroundWindow, SetWindowPos, ShowWindow, WS_EX_TOOLWINDOW, WindowFromPoint,
};
use windows::core::{BOOL, PWSTR};

#[derive(Debug, Clone, Serialize)]
pub struct WindowInfo {
    pub hwnd: isize,
    pub title: String,
    pub process: String,
    pub pid: u32,
    pub minimized: bool,
    pub rect: (i32, i32, i32, i32),
    /// The window this one belongs to, such as the main window of a popup or dialog.
    pub owner: Option<isize>,
}

impl WindowInfo {
    pub fn handle(&self) -> HWND {
        HWND(self.hwnd as *mut c_void)
    }

    pub fn summary(&self) -> String {
        let (x, y, w, h) = self.rect;
        let state = if self.minimized { " [minimized]".to_string() } else { format!(" at {x},{y} {w}x{h}") };
        let popup = self.owner.map(|o| format!(" [popup of 0x{o:X}]")).unwrap_or_default();
        format!("0x{:X} {} \"{}\"{}{}", self.hwnd, self.process, self.title, state, popup)
    }
}

pub fn process_name(pid: u32) -> String {
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return format!("pid{pid}");
        };
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len).is_ok();
        let _ = CloseHandle(h);
        if !ok {
            return format!("pid{pid}");
        }
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        path.rsplit('\\').next().unwrap_or(&path).to_string()
    }
}

/// A short description of any top-level window: process and title.
pub fn describe(hwnd: isize) -> String {
    let h = HWND(hwnd as *mut core::ffi::c_void);
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(h, Some(&mut pid));
        let mut buf = [0u16; 256];
        let n = GetWindowTextW(h, &mut buf).max(0) as usize;
        let title = String::from_utf16_lossy(&buf[..n]);
        if title.is_empty() { process_name(pid) } else { format!("{} \"{title}\"", process_name(pid)) }
    }
}

/// Whether a process runs as administrator (elevated). None if Windows won't say.
pub fn is_elevated(pid: u32) -> Option<bool> {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut token = Default::default();
        let opened = OpenProcessToken(h, TOKEN_QUERY, &mut token).is_ok();
        let _ = CloseHandle(h);
        if !opened {
            return None;
        }
        let mut el = TOKEN_ELEVATION::default();
        let mut len = 0u32;
        let ok = GetTokenInformation(token, TokenElevation, Some(&mut el as *mut _ as *mut c_void), size_of::<TOKEN_ELEVATION>() as u32, &mut len)
            .is_ok();
        let _ = CloseHandle(token);
        ok.then_some(el.TokenIsElevated != 0)
    }
}

fn info(hwnd: HWND) -> Option<WindowInfo> {
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() {
            return None;
        }
        let mut cloaked: u32 = 0;
        if DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, &mut cloaked as *mut u32 as *mut c_void, 4).is_ok()
            && cloaked != 0
        {
            return None;
        }
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return None;
        }
        let mut buf = vec![0u16; len as usize + 1];
        let n = GetWindowTextW(hwnd, &mut buf);
        let title = String::from_utf16_lossy(&buf[..n.max(0) as usize]);
        if title.trim().is_empty() {
            return None;
        }
        let owner = GetWindow(hwnd, GW_OWNER).ok().filter(|o| !o.is_invalid() && IsWindowVisible(*o).as_bool());
        // Tool windows are mostly hidden helpers, but one owned by a visible window is a real popup,
        // such as a WinForms form shown with an owner and a tool-window border.
        let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        if ex & WS_EX_TOOLWINDOW.0 != 0 && owner.is_none() {
            return None;
        }
        let minimized = IsIconic(hwnd).as_bool();
        let mut r = RECT::default();
        let _ = GetWindowRect(hwnd, &mut r);
        let (w, h) = (r.right - r.left, r.bottom - r.top);
        if !minimized && (w <= 1 || h <= 1) {
            return None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let mut process = process_name(pid);
        if process.eq_ignore_ascii_case("ApplicationFrameHost.exe")
            && let Some(app_pid) = hosted_app(hwnd, pid)
        {
            // Store apps live in a child window of another process; name the app, not the frame.
            pid = app_pid;
            process = process_name(app_pid);
        }
        Some(WindowInfo {
            hwnd: hwnd.0 as isize,
            title,
            process,
            pid,
            minimized,
            rect: (r.left, r.top, w, h),
            owner: owner.map(|o| o.0 as isize),
        })
    }
}

/// For a Store app frame window, the process id of the app inside it.
fn hosted_app(frame: HWND, frame_pid: u32) -> Option<u32> {
    struct Search {
        frame_pid: u32,
        found: Option<u32>,
    }
    unsafe extern "system" fn child(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let s = unsafe { &mut *(lparam.0 as *mut Search) };
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        if pid != 0 && pid != s.frame_pid {
            s.found = Some(pid);
            return BOOL(0);
        }
        BOOL(1)
    }
    let mut s = Search { frame_pid, found: None };
    unsafe {
        let _ = EnumChildWindows(Some(frame), Some(child), LPARAM(&mut s as *mut Search as isize));
    }
    s.found
}

unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let out = unsafe { &mut *(lparam.0 as *mut Vec<WindowInfo>) };
    if let Some(w) = info(hwnd) {
        out.push(w);
    }
    BOOL(1)
}

/// Whether a window belongs to another winpilot program (another agent's server, the desktop app)
/// or is a winpilot confirm popup. They're never listed, so one agent can't answer or close
/// another's popup, or change winpilot's settings.
fn is_winpilot(w: &WindowInfo) -> bool {
    let mut buf = [0u16; 64];
    let n = unsafe { GetClassNameW(w.handle(), &mut buf) } as usize;
    norm_process(&w.process).starts_with("winpilot")
        || w.title == crate::confirm::TITLE
        || String::from_utf16_lossy(&buf[..n]) == crate::confirm::CLASS
}

/// Visible, titled top-level windows, front-most first. Never other winpilot programs' windows;
/// this process's own windows only if `include_own`.
pub fn list(include_own: bool) -> Vec<WindowInfo> {
    let mut out: Vec<WindowInfo> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM(&mut out as *mut _ as isize));
    }
    let me = std::process::id();
    out.retain(|w| if w.pid == me { include_own } else { !is_winpilot(w) });
    out
}

/// Finds a window by `0x` handle, process name (`notepad`, `notepad.exe`) or title text.
pub fn resolve(spec: &str, include_own: bool) -> Result<WindowInfo> {
    let all = list(include_own);
    let s = spec.trim();
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        let h = isize::from_str_radix(hex, 16).map_err(|_| anyhow!("bad window handle {s}"))?;
        return all
            .into_iter()
            .find(|w| w.hwnd == h)
            .ok_or_else(|| anyhow!("window {s} not found; it may have closed. Call list_windows."));
    }
    let proc_key = norm_process(s);
    let lower = s.to_lowercase();
    let pick = |cands: Vec<&WindowInfo>| -> Option<WindowInfo> {
        cands.iter().find(|w| !w.minimized).or(cands.first()).map(|w| (*w).clone())
    };
    let by_proc: Vec<_> = all.iter().filter(|w| norm_process(&w.process) == proc_key).collect();
    if let Some(w) = pick(by_proc) {
        return Ok(w);
    }
    let exact: Vec<_> = all.iter().filter(|w| w.title.to_lowercase() == lower).collect();
    if let Some(w) = pick(exact) {
        return Ok(w);
    }
    let partial: Vec<_> = all.iter().filter(|w| w.title.to_lowercase().contains(&lower)).collect();
    pick(partial).ok_or_else(|| anyhow!("no window matches \"{s}\". Call list_windows to see what is open."))
}

/// Root window of whatever has keyboard focus now.
pub fn foreground_root() -> isize {
    unsafe {
        let fg = GetForegroundWindow();
        let root = GetAncestor(fg, GA_ROOT);
        if root.0.is_null() { fg.0 as isize } else { root.0 as isize }
    }
}

/// Whether `w` is what the user sees at the middle of `r`.
pub fn on_top_at_center(w: &WindowInfo, r: RECT) -> bool {
    if r.right <= r.left || r.bottom <= r.top {
        return false;
    }
    let pt = POINT { x: (r.left + r.right) / 2, y: (r.top + r.bottom) / 2 };
    unsafe { GetAncestor(WindowFromPoint(pt), GA_ROOT) }.0 as isize == w.hwnd
}

/// Whether a top-level window belongs to a Chromium-based app (Chrome, Edge, Electron apps).
pub fn is_chromium(top: HWND) -> bool {
    let mut buf = [0u16; 64];
    let n = unsafe { GetClassNameW(top, &mut buf) } as usize;
    String::from_utf16_lossy(&buf[..n]).starts_with("Chrome_WidgetWin_")
}

/// The page area of a Chromium-based window (Chrome, Edge, Electron apps): the largest visible
/// render widget child, with its screen rectangle.
pub fn web_content(top: HWND) -> Option<(HWND, RECT)> {
    struct Search {
        best: Option<(HWND, RECT)>,
    }
    unsafe extern "system" fn child(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let s = unsafe { &mut *(lparam.0 as *mut Search) };
        let mut buf = [0u16; 64];
        let n = unsafe { GetClassNameW(hwnd, &mut buf) } as usize;
        if String::from_utf16_lossy(&buf[..n]) == "Chrome_RenderWidgetHostHWND" && unsafe { IsWindowVisible(hwnd) }.as_bool() {
            let mut r = RECT::default();
            if unsafe { GetWindowRect(hwnd, &mut r) }.is_ok() && r.right > r.left && r.bottom > r.top {
                let area = |r: &RECT| (r.right - r.left) as i64 * (r.bottom - r.top) as i64;
                if s.best.as_ref().is_none_or(|(_, b)| area(&r) > area(b)) {
                    s.best = Some((hwnd, r));
                }
            }
        }
        BOOL(1)
    }
    let mut s = Search { best: None };
    unsafe {
        let _ = EnumChildWindows(Some(top), Some(child), LPARAM(&mut s as *mut Search as isize));
    }
    s.best
}

/// Restores and activates a window. Returns whether it ended up in front.
/// Shows a covered window on top of the others without giving it the keyboard, and moves it one
/// pixel and back so Chromium notices it's visible and draws its page. Typing in the front window
/// isn't interrupted. Returns the window that was just above it, for [`unpeek`].
pub fn peek(hwnd: HWND) -> HWND {
    unsafe {
        let above = GetWindow(hwnd, GW_HWNDPREV).unwrap_or_default();
        let keep = SWP_NOSIZE | SWP_NOMOVE | SWP_NOACTIVATE;
        let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, keep);
        let _ = SetWindowPos(hwnd, Some(HWND_NOTOPMOST), 0, 0, 0, 0, keep);
        let mut r = RECT::default();
        if GetWindowRect(hwnd, &mut r).is_ok() {
            let flags = SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE;
            let _ = SetWindowPos(hwnd, None, r.left + 1, r.top, 0, 0, flags);
            let _ = SetWindowPos(hwnd, None, r.left, r.top, 0, 0, flags);
        }
        above
    }
}

/// Puts a window back under the one that was above it before [`peek`].
pub fn unpeek(hwnd: HWND, above: HWND) {
    if !above.is_invalid() {
        unsafe {
            let _ = SetWindowPos(hwnd, Some(above), 0, 0, 0, 0, SWP_NOSIZE | SWP_NOMOVE | SWP_NOACTIVATE);
        }
    }
}

/// After acting on `target` in the background: if `target` takes the keyboard for itself (Chromium
/// does on every accessibility action), gives it back to `prev`, the window the user was in, so
/// their typing doesn't land in the other app. A new window the action opened, such as a dialog,
/// keeps it.
pub fn keep_front(prev: isize, target: isize) {
    if prev == 0 || prev == target {
        return;
    }
    let until = std::time::Instant::now() + std::time::Duration::from_millis(400);
    while std::time::Instant::now() < until {
        if foreground_root() == target {
            bring_to_front(HWND(prev as *mut c_void));
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// Waits (up to about a second) for a window to stop moving, such as after a restore animation,
/// and returns its current state.
pub fn settle(hwnd: HWND) -> Option<WindowInfo> {
    let mut last = None;
    for _ in 0..20 {
        let now = info(hwnd)?;
        if !now.minimized && last.as_ref().is_some_and(|l: &WindowInfo| l.rect == now.rect) {
            // DWM shows the window a frame or two after it lands.
            std::thread::sleep(std::time::Duration::from_millis(60));
            return Some(now);
        }
        last = Some(now);
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    last
}

pub fn bring_to_front(hwnd: HWND) -> bool {
    unsafe {
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        if foreground_root() == hwnd.0 as isize {
            return true;
        }
        let _ = SetForegroundWindow(hwnd);
        if wait_front(hwnd) {
            return true;
        }
        // Windows only lets the process that owns the foreground move it; borrow its input queue.
        let fg_thread = GetWindowThreadProcessId(GetForegroundWindow(), None);
        let me = GetCurrentThreadId();
        let attached = fg_thread != 0 && fg_thread != me && AttachThreadInput(me, fg_thread, true).as_bool();
        let _ = BringWindowToTop(hwnd);
        let _ = SetForegroundWindow(hwnd);
        if attached {
            let _ = AttachThreadInput(me, fg_thread, false);
        }
        wait_front(hwnd)
    }
}

fn wait_front(hwnd: HWND) -> bool {
    for _ in 0..10 {
        if foreground_root() == hwnd.0 as isize {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    false
}

/// The caption of the default button of the classic dialog that has the keyboard focus. Enter
/// presses that button even when the focus is on another control of the dialog.
pub fn default_button_text() -> Option<String> {
    unsafe {
        let thread = GetWindowThreadProcessId(GetForegroundWindow(), None);
        let mut gti = GUITHREADINFO { cbSize: size_of::<GUITHREADINFO>() as u32, ..Default::default() };
        GetGUIThreadInfo(thread, &mut gti).ok()?;
        let mut h = gti.hwndFocus;
        for _ in 0..32 {
            if h.0.is_null() {
                return None;
            }
            let mut buf = [0u16; 16];
            let n = GetClassNameW(h, &mut buf) as usize;
            if String::from_utf16_lossy(&buf[..n]) == "#32770" {
                let mut r = 0usize;
                let ok = SendMessageTimeoutW(h, DM_GETDEFID, WPARAM(0), LPARAM(0), SMTO_ABORTIFHUNG, 300, Some(&mut r));
                if ok.0 == 0 || ((r >> 16) & 0xFFFF) as u32 != DC_HASDEFID {
                    return None;
                }
                let button = GetDlgItem(Some(h), (r & 0xFFFF) as i32).ok()?;
                let mut text = [0u16; 256];
                let n = GetWindowTextW(button, &mut text).max(0) as usize;
                return Some(String::from_utf16_lossy(&text[..n]).replace('&', ""));
            }
            if (GetWindowLongW(h, GWL_STYLE) as u32 & WS_CHILD.0) == 0 {
                return None;
            }
            h = GetAncestor(h, GA_PARENT);
        }
        None
    }
}

/// Whether `h` is a classic push button with its own window (Win32 or WinForms), not a check box,
/// radio button or group box.
pub fn is_push_button(h: HWND) -> bool {
    let mut buf = [0u16; 128];
    let n = unsafe { GetClassNameW(h, &mut buf) } as usize;
    let class = String::from_utf16_lossy(&buf[..n]).to_ascii_lowercase();
    if class != "button" && !(class.starts_with("windowsforms") && class.contains(".button.")) {
        return false;
    }
    // BS_PUSHBUTTON, BS_DEFPUSHBUTTON, BS_OWNERDRAW, split and command-link buttons.
    let kind = unsafe { GetWindowLongW(h, GWL_STYLE) } as u32 & 0xF;
    matches!(kind, 0 | 1 | 0xB..=0xF) && unsafe { IsWindowEnabled(h) }.as_bool()
}

/// Clicks a push button through its window message, waiting at most `wait_ms` for the app's click
/// handler. Some(true) if it finished, Some(false) if it's still running (a dialog it opened usually
/// keeps it there; the click still happens), None if the app is hung.
pub fn click_button(h: HWND, wait_ms: u32) -> Option<bool> {
    let mut res = 0usize;
    let r = unsafe { SendMessageTimeoutW(h, BM_CLICK, WPARAM(0), LPARAM(0), SMTO_ABORTIFHUNG, wait_ms, Some(&mut res)) };
    if r.0 != 0 {
        return Some(true);
    }
    // ERROR_TIMEOUT: the handler is still running. Anything else: the app is hung or gone.
    (unsafe { GetLastError() } == ERROR_TIMEOUT).then_some(false)
}
