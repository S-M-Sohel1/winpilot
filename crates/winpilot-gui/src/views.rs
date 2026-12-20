//! Which of the two small windows is on screen: the bar (for typing) or the status bubble (while a
//! task runs). Neither takes the focus unless the user opens the bar.
//!
//! Slint's own show() activates a window, so both stay "shown" to Slint and are hidden and shown
//! here through Windows.

use crate::settings::Settings;
use crate::ui::{Bar, Bubble};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use slint::{ComponentHandle, Timer, TimerMode, Weak};
use std::cell::Cell;
use std::ffi::c_void;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DwmSetWindowAttribute};
use windows::Win32::UI::WindowsAndMessaging::{
    GWL_EXSTYLE, GetSystemMetrics, GetWindowLongPtrW, GetWindowRect, HWND_TOPMOST, IsWindowVisible, SM_CXSCREEN, SW_HIDE,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SetForegroundWindow, SetWindowLongPtrW, SetWindowPos, ShowWindow,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
};

/// A task shorter than this doesn't swap the windows, so quick answers don't flicker.
const COLLAPSE_AFTER: Duration = Duration::from_millis(400);
/// How long the bubble stays after the last news when nothing is running.
const LINGER: Duration = Duration::from_secs(8);
/// Distance from the top of the screen.
const TOP: i32 = 12;

pub struct Views {
    bar: Weak<Bar>,
    bubble: Weak<Bubble>,
    settings: Arc<Mutex<Settings>>,
    /// The bubble took the bar's place, so the bar comes back when the task ends.
    bar_collapsed: Cell<bool>,
    collapse: Timer,
    linger: Timer,
    setup: Timer,
}

fn hwnd(w: &slint::Window) -> Option<HWND> {
    match w.window_handle().window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(h) => Some(HWND(h.hwnd.get() as *mut c_void)),
        _ => None,
    }
}

fn visible(w: &slint::Window) -> bool {
    hwnd(w).is_some_and(|h| unsafe { IsWindowVisible(h) }.as_bool())
}

fn hide(w: &slint::Window) {
    if let Some(h) = hwnd(w) {
        let _ = unsafe { ShowWindow(h, SW_HIDE) };
    }
}

impl Views {
    pub fn new(bar: &Bar, bubble: &Bubble, settings: Arc<Mutex<Settings>>) -> Rc<Self> {
        let v = Rc::new(Self {
            bar: bar.as_weak(),
            bubble: bubble.as_weak(),
            settings,
            bar_collapsed: Cell::new(false),
            collapse: Timer::default(),
            linger: Timer::default(),
            setup: Timer::default(),
        });
        let on = |f: fn(&Rc<Self>)| {
            let v = v.clone();
            move || f(&v)
        };
        bar.on_state_changed(on(Self::update));
        bar.on_show_bar(on(Self::open_bar));
        bar.on_hide_bar(on(Self::close_bar));
        bar.on_toggle_bar(on(|v| if v.bar_visible() { v.close_bar() } else { v.open_bar() }));
        bubble.on_open(on(Self::open_bar));
        {
            let bar = bar.as_weak();
            bubble.on_stop(move || {
                if let Some(b) = bar.upgrade() {
                    b.invoke_stop();
                }
            });
        }
        v
    }

    /// Creates the bubble's window, off screen, then hides it. Call before the event loop starts.
    pub fn prepare(self: &Rc<Self>) -> Result<(), slint::PlatformError> {
        let Some(bubble) = self.bubble.upgrade() else { return Ok(()) };
        bubble.window().set_position(slint::PhysicalPosition::new(-32_000, -32_000));
        bubble.show()?;
        let v = self.clone();
        // The window exists only once the event loop has run.
        self.setup.start(TimerMode::Repeated, Duration::from_millis(20), move || {
            let (Some(bubble), Some(bar)) = (v.bubble.upgrade(), v.bar.upgrade()) else { return };
            let (Some(h), Some(bar_h)) = (hwnd(bubble.window()), hwnd(bar.window())) else { return };
            v.setup.stop();
            unsafe {
                let ex = GetWindowLongPtrW(h, GWL_EXSTYLE);
                SetWindowLongPtrW(h, GWL_EXSTYLE, ex | (WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW).0 as isize);
                // Rounded on Windows 11; older versions ignore it.
                let round = DWMWCP_ROUND;
                let _ = DwmSetWindowAttribute(h, DWMWA_WINDOW_CORNER_PREFERENCE, (&raw const round).cast(), size_of_val(&round) as u32);
                let _ = ShowWindow(h, SW_HIDE);
                let _ = SetForegroundWindow(bar_h);
            }
            v.update();
        });
        Ok(())
    }

    fn enabled(&self) -> bool {
        self.settings.lock().unwrap().bubble
    }

    fn bar_visible(&self) -> bool {
        self.bar.upgrade().is_some_and(|b| visible(b.window()))
    }

    /// The user wants the bar, to type in.
    fn open_bar(self: &Rc<Self>) {
        self.show_bar();
        if let Some(h) = self.bar.upgrade().and_then(|b| hwnd(b.window())) {
            let _ = unsafe { SetForegroundWindow(h) };
        }
    }

    /// Shows the bar without taking the focus.
    fn show_bar(&self) {
        self.bar_collapsed.set(false);
        self.collapse.stop();
        self.hide_bubble();
        let Some(bar) = self.bar.upgrade() else { return };
        if let Some(h) = hwnd(bar.window())
            && !visible(bar.window())
        {
            let _ = unsafe { SetWindowPos(h, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW) };
            // Windows forgets what was drawn while hidden; changing the background redraws it all.
            bar.set_repaint(!bar.get_repaint());
        }
    }

    /// The user closed the bar; a running task shows in the bubble, and the bar stays closed after.
    fn close_bar(self: &Rc<Self>) {
        if let Some(b) = self.bar.upgrade() {
            hide(b.window());
        }
        self.bar_collapsed.set(false);
        if self.bar.upgrade().is_some_and(|b| b.get_busy()) {
            self.update();
        }
    }

    /// A task started, or got a new instruction: swap the bar for the bubble unless it ends at once.
    pub fn task_running(self: &Rc<Self>) {
        if !self.enabled() || !self.bar_visible() {
            return;
        }
        let v = self.clone();
        self.collapse.start(TimerMode::SingleShot, COLLAPSE_AFTER, move || {
            let Some(bar) = v.bar.upgrade() else { return };
            if bar.get_busy() && visible(bar.window()) {
                hide(bar.window());
                v.bar_collapsed.set(true);
                v.update();
            }
        });
    }

    /// Follows the bar's status: what the bubble says, and whether it's on screen.
    fn update(self: &Rc<Self>) {
        let (Some(bar), Some(bubble)) = (self.bar.upgrade(), self.bubble.upgrade()) else { return };
        let (busy, listening) = (bar.get_busy(), bar.get_listening());
        bubble.set_busy(busy);
        bubble.set_listening(listening);
        bubble.set_status(bar.get_status());
        bubble.set_step(if busy { bar.get_log().lines().last().unwrap_or("").trim().into() } else { "".into() });
        if self.bar_collapsed.get() && !busy {
            return self.show_bar();
        }
        if !self.enabled() || visible(bar.window()) || self.setup.running() {
            return self.hide_bubble();
        }
        self.show_bubble(&bubble);
        if busy || listening {
            self.linger.stop();
        } else {
            let v = self.clone();
            self.linger.start(TimerMode::SingleShot, LINGER, move || v.hide_bubble());
        }
    }

    fn show_bubble(&self, bubble: &Bubble) {
        let Some(h) = hwnd(bubble.window()) else { return };
        if visible(bubble.window()) {
            return;
        }
        unsafe {
            let mut r = RECT::default();
            let _ = GetWindowRect(h, &mut r);
            let x = ((GetSystemMetrics(SM_CXSCREEN) - (r.right - r.left)) / 2).max(0);
            let _ = SetWindowPos(h, Some(HWND_TOPMOST), x, TOP, 0, 0, SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW);
        }
        bubble.set_repaint(!bubble.get_repaint());
    }

    fn hide_bubble(&self) {
        self.linger.stop();
        if let Some(b) = self.bubble.upgrade() {
            hide(b.window());
        }
    }
}
