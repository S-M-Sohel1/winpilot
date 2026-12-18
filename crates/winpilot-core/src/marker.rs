//! On-screen markers: a short-lived outline around the control (or a ring around the point) that
//! winpilot is about to press, type into or click, so the user can see what happens.
//!
//! The marker is a layered, click-through, topmost tool window that never takes focus. It lives on
//! its own thread with its own message loop; the engine talks to it with SendMessage, so it is
//! fully hidden again before the action runs.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreatePen, CreateSolidBrush, DeleteObject, Ellipse, EndPaint, FillRect, GetStockObject, HGDIOBJ,
    InvalidateRect, NULL_BRUSH, PAINTSTRUCT, PS_SOLID, RoundRect, SelectObject, UpdateWindow,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::w;

const WM_SHOW: u32 = WM_APP + 1;
const WM_HIDE: u32 = WM_APP + 2;
/// Painted, then made fully transparent by the color key.
const KEY: COLORREF = COLORREF(0x00FF00FF);
/// Orange, as 0x00BBGGRR.
const COLOR: COLORREF = COLORREF(0x00008CFF);
const PEN: i32 = 4;
const PAD: i32 = 6;
const RING: i32 = 22;

#[derive(Clone, Copy, PartialEq)]
pub enum Shape {
    /// Outline a control's bounding box.
    Box,
    /// Ring around a single point.
    Ring,
}

static WINDOW: OnceLock<isize> = OnceLock::new();
static SHAPE_RING: AtomicBool = AtomicBool::new(false);

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_SHOW => {
                let r = &*(lparam.0 as *const RECT);
                SHAPE_RING.store(wparam.0 == 1, Ordering::Relaxed);
                let _ = SetWindowPos(
                    hwnd,
                    Some(HWND_TOPMOST),
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
                let _ = InvalidateRect(Some(hwnd), None, true);
                let _ = UpdateWindow(hwnd);
                LRESULT(0)
            }
            WM_HIDE => {
                let _ = ShowWindow(hwnd, SW_HIDE);
                LRESULT(0)
            }
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let dc = BeginPaint(hwnd, &mut ps);
                let mut rc = RECT::default();
                let _ = GetClientRect(hwnd, &mut rc);
                let key = CreateSolidBrush(KEY);
                FillRect(dc, &rc, key);
                let _ = DeleteObject(key.into());
                let pen = CreatePen(PS_SOLID, PEN, COLOR);
                let old_pen = SelectObject(dc, pen.into());
                let old_brush = SelectObject(dc, HGDIOBJ(GetStockObject(NULL_BRUSH).0));
                let h = PEN / 2 + 1;
                if SHAPE_RING.load(Ordering::Relaxed) {
                    let _ = Ellipse(dc, rc.left + h, rc.top + h, rc.right - h, rc.bottom - h);
                } else {
                    let _ = RoundRect(dc, rc.left + h, rc.top + h, rc.right - h, rc.bottom - h, 10, 10);
                }
                SelectObject(dc, old_pen);
                SelectObject(dc, old_brush);
                let _ = DeleteObject(pen.into());
                let _ = EndPaint(hwnd, &ps);
                LRESULT(0)
            }
            WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

fn window() -> Option<HWND> {
    let h = *WINDOW.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel();
        let spawned = std::thread::Builder::new().name("winpilot-marker".into()).spawn(move || unsafe {
            let instance = GetModuleHandleW(None).unwrap_or_default();
            let class = WNDCLASSW {
                lpfnWndProc: Some(wndproc),
                hInstance: instance.into(),
                lpszClassName: w!("winpilot-marker"),
                hCursor: HCURSOR::default(),
                ..Default::default()
            };
            RegisterClassW(&class);
            let hwnd = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                w!("winpilot-marker"),
                w!(""),
                WS_POPUP,
                0,
                0,
                1,
                1,
                None,
                None,
                Some(instance.into()),
                None,
            );
            let Ok(hwnd) = hwnd else {
                let _ = tx.send(0isize);
                return;
            };
            let _ = SetLayeredWindowAttributes(hwnd, KEY, 235, LWA_COLORKEY | LWA_ALPHA);
            let _ = tx.send(hwnd.0 as isize);
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        });
        if spawned.is_err() {
            return 0;
        }
        rx.recv_timeout(Duration::from_secs(2)).unwrap_or(0)
    });
    (h != 0).then_some(HWND(h as *mut _))
}

/// Shows the marker around `rect` (screen pixels) for `ms`, then hides it. Returns at once when
/// `ms` is 0 or the rect is empty. Any failure just skips the marker.
pub fn flash(rect: RECT, shape: Shape, ms: u64) {
    if ms == 0 || rect.right <= rect.left || rect.bottom <= rect.top {
        return;
    }
    let Some(hwnd) = window() else { return };
    let r = match shape {
        Shape::Box => RECT { left: rect.left - PAD, top: rect.top - PAD, right: rect.right + PAD, bottom: rect.bottom + PAD },
        Shape::Ring => {
            let (cx, cy) = ((rect.left + rect.right) / 2, (rect.top + rect.bottom) / 2);
            RECT { left: cx - RING, top: cy - RING, right: cx + RING, bottom: cy + RING }
        }
    };
    unsafe {
        let mut result = 0usize;
        let ring = WPARAM(usize::from(shape == Shape::Ring));
        if SendMessageTimeoutW(hwnd, WM_SHOW, ring, LPARAM(&r as *const RECT as isize), SMTO_ABORTIFHUNG, 1000, Some(&mut result))
            .0
            == 0
        {
            return;
        }
        std::thread::sleep(Duration::from_millis(ms));
        let _ = SendMessageTimeoutW(hwnd, WM_HIDE, WPARAM(0), LPARAM(0), SMTO_ABORTIFHUNG, 1000, Some(&mut result));
    }
}

/// A point as a tiny rect, for `Shape::Ring`.
pub fn point(x: i32, y: i32) -> RECT {
    RECT { left: x, top: y, right: x + 1, bottom: y + 1 }
}
