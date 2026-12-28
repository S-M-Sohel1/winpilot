//! winpilot's confirm popup. Yes counts only when the user's own mouse or keyboard presses it:
//! low-level hooks tell real input from input a program sends (SendInput), and window messages,
//! clicks sent to the button and UI Automation never pass through them. No and closing always
//! count, whoever sends them.

use crate::win;
use anyhow::{Result, anyhow};
use std::cell::Cell;
use std::ffi::c_void;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, COLOR_GRAYTEXT, COLOR_WINDOW, COLOR_WINDOWTEXT, CreateFontIndirectW, DT_CALCRECT, DT_EDITCONTROL,
    DT_NOPREFIX, DT_WORDBREAK, DeleteObject, DrawTextW, EndPaint, GetDC, GetMonitorInfoW, GetSysColor, GetSysColorBrush,
    GetTextMetricsW, HBRUSH, HDC, HFONT, HGDIOBJ, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint, PAINTSTRUCT,
    ReleaseDC, SelectObject, SetBkColor, SetTextColor, TEXTMETRICW,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForMonitor, MDT_EFFECTIVE_DPI, SystemParametersInfoForDpi};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetFocus, SetFocus, VK_DOWN, VK_LEFT, VK_RETURN, VK_RIGHT, VK_SPACE, VK_TAB, VK_UP};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, PCWSTR};

/// The popup's title and window class. Other winpilot servers never list such a window.
pub const TITLE: &str = "winpilot: allow this action?";
pub const CLASS: &str = "winpilot-confirm";

const YES: i32 = 6;
const NO: i32 = 7;
/// Yes is ignored this long after the popup appears or moves, and by keyboard until the Yes button
/// has had the focus this long, so a click or key meant for something else can't land on it.
const ARM_MS: u64 = 600;
/// A focus move onto Yes counts as the user's only this soon after their own Tab or arrow key.
const NAV_MS: u64 = 300;
const HINT: &str = "Only your own mouse or keyboard can answer Yes.";
const IGNORED: &str = "That Yes was ignored: it came from a program, or too soon after this popup appeared.";

// Static control styles (not in the Windows features this crate uses).
const SS_NOPREFIX: u32 = 0x80;
const SS_EDITCONTROL: u32 = 0x2000;

#[derive(Clone, Copy, PartialEq)]
enum Answer {
    Waiting,
    Yes,
    No,
}

// The popup lives on the thread that asks, and the hooks run on that thread too.
thread_local! {
    static POPUP: Cell<isize> = const { Cell::new(0) };
    static YES_BTN: Cell<isize> = const { Cell::new(0) };
    static NO_BTN: Cell<isize> = const { Cell::new(0) };
    static HINT_LABEL: Cell<isize> = const { Cell::new(0) };
    static ICON: Cell<(isize, i32, i32)> = const { Cell::new((0, 0, 0)) };
    static ANSWER: Cell<Answer> = const { Cell::new(Answer::Waiting) };
    static ARMED_AT: Cell<Option<Instant>> = const { Cell::new(None) };
    static DOWN_ON_YES: Cell<bool> = const { Cell::new(false) };
    static LAST_REAL_NAV: Cell<Option<Instant>> = const { Cell::new(None) };
    /// When Yes got the focus, if the user's own key moved it there.
    static YES_FOCUS_AT: Cell<Option<Instant>> = const { Cell::new(None) };
}

fn hwnd(v: isize) -> HWND {
    HWND(v as *mut c_void)
}

/// Shows the popup and waits. True only if the user pressed Yes with their own mouse or keyboard.
/// If the popup can't be shown, the answer is No.
pub fn ask(message: &str) -> bool {
    match show(message) {
        Ok(yes) => yes,
        Err(e) => {
            tracing::warn!("confirm popup failed, so the action was declined: {e}");
            false
        }
    }
}

fn decide(a: Answer) {
    if ANSWER.get() == Answer::Waiting {
        ANSWER.set(a);
        // Wakes the message loop. The answer itself stays on this thread, not in the message.
        unsafe {
            let _ = PostMessageW(Some(hwnd(POPUP.get())), WM_NULL, WPARAM(0), LPARAM(0));
        }
    }
}

fn rearm() {
    ARMED_AT.set(Some(Instant::now() + Duration::from_millis(ARM_MS)));
    DOWN_ON_YES.set(false);
}

fn armed() -> bool {
    ARMED_AT.get().is_some_and(|t| Instant::now() >= t)
}

fn on_yes(pt: POINT) -> bool {
    unsafe { WindowFromPoint(pt) }.0 as isize == YES_BTN.get()
}

fn popup_in_front() -> bool {
    unsafe { GetForegroundWindow() }.0 as isize == POPUP.get()
}

unsafe extern "system" fn mouse_hook(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let m = unsafe { &*(lp.0 as *const MSLLHOOKSTRUCT) };
        let real = m.flags & (LLMHF_INJECTED | LLMHF_LOWER_IL_INJECTED) == 0;
        match wp.0 as u32 {
            WM_LBUTTONDOWN => DOWN_ON_YES.set(real && armed() && on_yes(m.pt)),
            WM_LBUTTONUP => {
                if real && DOWN_ON_YES.get() && on_yes(m.pt) {
                    decide(Answer::Yes);
                }
                DOWN_ON_YES.set(false);
            }
            _ => {}
        }
    }
    unsafe { CallNextHookEx(None, code, wp, lp) }
}

unsafe extern "system" fn key_hook(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 && wp.0 as u32 == WM_KEYDOWN {
        let k = unsafe { &*(lp.0 as *const KBDLLHOOKSTRUCT) };
        let real = k.flags.0 & (LLKHF_INJECTED.0 | LLKHF_LOWER_IL_INJECTED.0) == 0;
        let vk = k.vkCode as u16;
        if real && popup_in_front() {
            if [VK_TAB, VK_LEFT, VK_RIGHT, VK_UP, VK_DOWN].iter().any(|v| v.0 == vk) {
                LAST_REAL_NAV.set(Some(Instant::now()));
            }
            let presses = vk == VK_RETURN.0 || vk == VK_SPACE.0;
            let focused = unsafe { GetFocus() }.0 as isize == YES_BTN.get();
            let settled = YES_FOCUS_AT.get().is_some_and(|t| t.elapsed() >= Duration::from_millis(ARM_MS));
            if presses && focused && settled && armed() {
                decide(Answer::Yes);
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wp, lp) }
}

/// Makes `id` look like the default button, as a dialog does for the focused button.
fn set_default(id: i32) {
    for (b, me) in [(YES_BTN.get(), YES), (NO_BTN.get(), NO)] {
        let style = if me == id { BS_DEFPUSHBUTTON } else { BS_PUSHBUTTON };
        unsafe {
            SendMessageW(hwnd(b), BM_SETSTYLE, Some(WPARAM(style as usize)), Some(LPARAM(1)));
        }
    }
}

unsafe extern "system" fn wnd_proc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_COMMAND => {
                let id = (wp.0 & 0xFFFF) as i32;
                let code = ((wp.0 >> 16) & 0xFFFF) as u32;
                match (id, code) {
                    (YES, BN_SETFOCUS) => {
                        // Focus moved by a program (a posted Tab, a click message) doesn't count.
                        let by_user = LAST_REAL_NAV.get().is_some_and(|t| t.elapsed() < Duration::from_millis(NAV_MS));
                        YES_FOCUS_AT.set(by_user.then(Instant::now));
                        set_default(YES);
                    }
                    (NO, BN_SETFOCUS) => {
                        YES_FOCUS_AT.set(None);
                        set_default(NO);
                    }
                    // Yes from a message or a click sent to the button: the hooks decide, not this.
                    (YES, BN_CLICKED) => {
                        if ANSWER.get() == Answer::Waiting {
                            let _ = SetWindowTextW(hwnd(HINT_LABEL.get()), &HSTRING::from(IGNORED));
                        }
                    }
                    (_, BN_CLICKED) => decide(Answer::No),
                    _ => {}
                }
                LRESULT(0)
            }
            // Enter presses the focused button, as in a dialog.
            DM_GETDEFID => {
                let id = if GetFocus().0 as isize == YES_BTN.get() { YES } else { NO };
                LRESULT(((DC_HASDEFID << 16) | id as u32) as isize)
            }
            WM_ACTIVATE => {
                if (wp.0 & 0xFFFF) as u32 != WA_INACTIVE {
                    let _ = SetFocus(Some(hwnd(NO_BTN.get())));
                }
                LRESULT(0)
            }
            WM_WINDOWPOSCHANGED => {
                let p = &*(lp.0 as *const WINDOWPOS);
                if !p.flags.contains(SWP_NOMOVE) || !p.flags.contains(SWP_NOSIZE) || p.flags.contains(SWP_SHOWWINDOW) {
                    rearm();
                }
                DefWindowProcW(h, msg, wp, lp)
            }
            WM_CLOSE => {
                decide(Answer::No);
                LRESULT(0)
            }
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let dc = BeginPaint(h, &mut ps);
                let (icon, at, size) = ICON.get();
                if icon != 0 {
                    let _ = DrawIconEx(dc, at, at, HICON(icon as *mut c_void), size, size, 0, None, DI_NORMAL);
                }
                let _ = EndPaint(h, &ps);
                LRESULT(0)
            }
            WM_CTLCOLORSTATIC => {
                let dc = HDC(wp.0 as *mut c_void);
                let gray = lp.0 == HINT_LABEL.get();
                SetTextColor(dc, COLORREF(GetSysColor(if gray { COLOR_GRAYTEXT } else { COLOR_WINDOWTEXT })));
                SetBkColor(dc, COLORREF(GetSysColor(COLOR_WINDOW)));
                LRESULT(GetSysColorBrush(COLOR_WINDOW).0 as isize)
            }
            _ => DefWindowProcW(h, msg, wp, lp),
        }
    }
}

fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max { s.to_string() } else { s.chars().take(max).collect::<String>() + "…" }
}

struct Cleanup {
    popup: HWND,
    font: HFONT,
    hooks: Vec<HHOOK>,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        unsafe {
            for h in self.hooks.drain(..) {
                let _ = UnhookWindowsHookEx(h);
            }
            let _ = DestroyWindow(self.popup);
            let _ = DeleteObject(HGDIOBJ(self.font.0));
        }
        for c in [&POPUP, &YES_BTN, &NO_BTN, &HINT_LABEL] {
            c.set(0);
        }
        ICON.set((0, 0, 0));
        ARMED_AT.set(None);
        YES_FOCUS_AT.set(None);
        LAST_REAL_NAV.set(None);
        DOWN_ON_YES.set(false);
    }
}

fn show(message: &str) -> Result<bool> {
    if POPUP.get() != 0 {
        return Err(anyhow!("a confirm popup is already open on this thread"));
    }
    let text = clip(message, 1000);
    unsafe {
        let inst = GetModuleHandleW(None)?;
        let class = HSTRING::from(CLASS);
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wnd_proc),
            hInstance: inst.into(),
            lpszClassName: PCWSTR(class.as_ptr()),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            hbrBackground: HBRUSH((COLOR_WINDOW.0 + 1) as *mut c_void),
            ..Default::default()
        };
        // Fails harmlessly when the class already exists.
        RegisterClassW(&wc);

        // Centered on the screen with the mouse, sized for its DPI.
        let mut cursor = POINT::default();
        let _ = GetCursorPos(&mut cursor);
        let monitor = MonitorFromPoint(cursor, MONITOR_DEFAULTTOPRIMARY);
        let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(monitor, &mut mi);
        let (mut dpi, mut dpi_y) = (96u32, 96u32);
        let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y);
        let s = |v: i32| v * dpi as i32 / 96;

        let mut ncm = NONCLIENTMETRICSW { cbSize: size_of::<NONCLIENTMETRICSW>() as u32, ..Default::default() };
        SystemParametersInfoForDpi(SPI_GETNONCLIENTMETRICS.0, ncm.cbSize, Some(&mut ncm as *mut _ as *mut c_void), 0, dpi)?;
        let font = CreateFontIndirectW(&ncm.lfMessageFont);

        // Measure the message at a fixed width.
        let margin = s(16);
        let icon = s(32);
        let text_x = margin + icon + s(12);
        let text_w = s(380);
        let mut wide: Vec<u16> = text.encode_utf16().collect();
        let dc = GetDC(None);
        let old = SelectObject(dc, HGDIOBJ(font.0));
        let mut r = RECT { left: 0, top: 0, right: text_w, bottom: 0 };
        DrawTextW(dc, &mut wide, &mut r, DT_CALCRECT | DT_WORDBREAK | DT_EDITCONTROL | DT_NOPREFIX);
        let mut tm = TEXTMETRICW::default();
        let _ = GetTextMetricsW(dc, &mut tm);
        SelectObject(dc, old);
        ReleaseDC(None, dc);
        let line = tm.tmHeight.max(s(16));
        let work = mi.rcWork;
        let text_h = r.bottom.max(icon).min((work.bottom - work.top) / 2);

        let client_w = text_x + text_w + margin;
        let hint_y = margin + text_h + s(10);
        let btn_w = s(88);
        let btn_h = (line + s(10)).max(s(28));
        let btn_y = hint_y + line + s(12);
        let client_h = btn_y + btn_h + margin;

        let style = WS_POPUP | WS_CAPTION | WS_SYSMENU;
        let ex = WS_EX_TOPMOST | WS_EX_DLGMODALFRAME | WS_EX_CONTROLPARENT;
        let mut wr = RECT { left: 0, top: 0, right: client_w, bottom: client_h };
        AdjustWindowRectExForDpi(&mut wr, style, false, ex, dpi)?;
        let (ww, wh) = (wr.right - wr.left, wr.bottom - wr.top);
        let x = work.left + ((work.right - work.left) - ww) / 2;
        let y = work.top + ((work.bottom - work.top) - wh) / 2;
        let popup = CreateWindowExW(ex, PCWSTR(class.as_ptr()), &HSTRING::from(TITLE), style, x, y, ww, wh, None, None, Some(inst.into()), None)?;
        POPUP.set(popup.0 as isize);
        let mut cleanup = Cleanup { popup, font, hooks: Vec::new() };

        let child = |class: &str, label: &str, style: u32, (x, y, w, h): (i32, i32, i32, i32), id: i32| -> Result<HWND> {
            let c = CreateWindowExW(
                WINDOW_EX_STYLE(0), &HSTRING::from(class), &HSTRING::from(label), WS_CHILD | WS_VISIBLE | WINDOW_STYLE(style),
                x, y, w, h, Some(popup), Some(HMENU(id as isize as *mut c_void)), Some(inst.into()), None,
            )?;
            SendMessageW(c, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(0)));
            Ok(c)
        };
        child("STATIC", &text, SS_NOPREFIX | SS_EDITCONTROL, (text_x, margin, text_w, text_h), 0)?;
        let hint = child("STATIC", HINT, SS_NOPREFIX, (margin, hint_y, client_w - 2 * margin, line), 0)?;
        let tab = WS_TABSTOP.0 | BS_NOTIFY as u32;
        let yes = child("BUTTON", "Yes", tab | BS_PUSHBUTTON as u32, (client_w - margin - 2 * btn_w - s(8), btn_y, btn_w, btn_h), YES)?;
        let no = child("BUTTON", "No", tab | BS_DEFPUSHBUTTON as u32, (client_w - margin - btn_w, btn_y, btn_w, btn_h), NO)?;
        YES_BTN.set(yes.0 as isize);
        NO_BTN.set(no.0 as isize);
        HINT_LABEL.set(hint.0 as isize);
        // The system icon; DrawIconEx scales it. (LoadIconWithScaleDown needs Common Controls 6,
        // which this exe doesn't load, so it couldn't start.)
        if let Ok(i) = LoadIconW(None, IDI_WARNING) {
            ICON.set((i.0 as isize, margin, icon));
        }

        let module = Some(inst.into());
        cleanup.hooks.push(SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), module, 0)?);
        cleanup.hooks.push(SetWindowsHookExW(WH_KEYBOARD_LL, Some(key_hook), module, 0)?);

        ANSWER.set(Answer::Waiting);
        rearm();
        let _ = ShowWindow(popup, SW_SHOWNORMAL);
        win::bring_to_front(popup);
        let _ = SetFocus(Some(no));

        let mut msg = MSG::default();
        while ANSWER.get() == Answer::Waiting {
            let r = GetMessageW(&mut msg, None, 0, 0);
            if r.0 == 0 {
                // Someone asked this thread to quit: pass it on and treat it as No.
                PostQuitMessage(msg.wParam.0 as i32);
                break;
            }
            if r.0 == -1 {
                break;
            }
            if !IsDialogMessageW(popup, &msg).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        let yes = ANSWER.get() == Answer::Yes;
        ANSWER.set(Answer::Waiting);
        drop(cleanup);
        Ok(yes)
    }
}
