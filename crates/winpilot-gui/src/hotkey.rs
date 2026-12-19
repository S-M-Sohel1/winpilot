//! Hold-to-talk: a low-level keyboard hook that reports when the chosen key goes down and up,
//! and whether another key was pressed meanwhile (then it was a shortcut, not talking).

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc;
use std::time::Instant;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Input::{RAWINPUTDEVICE, RIDEV_REMOVE, RegisterRawInputDevices};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, HC_ACTION, KBDLLHOOKSTRUCT, LLKHF_INJECTED, MSG,
    SetWindowsHookExW, TranslateMessage, WH_KEYBOARD_LL, WM_KEYDOWN, WM_KEYUP, WM_SYSKEYDOWN, WM_SYSKEYUP,
};

pub enum HotkeyEvent {
    Down,
    /// Released after `held_ms`. `chord` = another key was pressed while holding.
    Up { held_ms: u64, chord: bool },
}

static KEY: AtomicU32 = AtomicU32::new(0);
static ALLOW_INJECTED: AtomicBool = AtomicBool::new(false);
static TX: OnceLock<mpsc::Sender<HotkeyEvent>> = OnceLock::new();
static STATE: std::sync::Mutex<Option<(Instant, bool)>> = std::sync::Mutex::new(None);

/// Virtual-key code for names like "right ctrl", "right alt", "f8", "scroll lock".
pub fn parse(name: &str) -> Option<u32> {
    let n = name.trim().to_lowercase().replace(['-', '_'], " ");
    let vk = match n.as_str() {
        "right ctrl" | "rctrl" | "right control" => VK_RCONTROL,
        "left ctrl" | "lctrl" | "left control" => VK_LCONTROL,
        "right alt" | "ralt" | "altgr" => VK_RMENU,
        "left alt" | "lalt" => VK_LMENU,
        "right shift" | "rshift" => VK_RSHIFT,
        "caps lock" | "capslock" => VK_CAPITAL,
        "scroll lock" | "scrolllock" => VK_SCROLL,
        "pause" => VK_PAUSE,
        "insert" => VK_INSERT,
        "menu" | "apps" => VK_APPS,
        _ => {
            let f: u16 = n.strip_prefix('f')?.parse().ok()?;
            if !(1..=24).contains(&f) {
                return None;
            }
            VIRTUAL_KEY(VK_F1.0 + f - 1)
        }
    };
    Some(vk.0 as u32)
}

/// Changes the hold-to-talk key (0 turns it off).
pub fn set_key(vk: u32) {
    KEY.store(vk, Ordering::Relaxed);
}

unsafe extern "system" fn hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let k = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        let injected = (k.flags.0 & LLKHF_INJECTED.0) != 0;
        let target = KEY.load(Ordering::Relaxed);
        if target != 0 && (!injected || ALLOW_INJECTED.load(Ordering::Relaxed)) {
            let msg = wparam.0 as u32;
            let down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
            let up = msg == WM_KEYUP || msg == WM_SYSKEYUP;
            let mut st = STATE.lock().unwrap();
            if k.vkCode == target {
                if down && st.is_none() {
                    *st = Some((Instant::now(), false));
                    if let Some(tx) = TX.get() {
                        let _ = tx.send(HotkeyEvent::Down);
                    }
                } else if up
                    && let Some((t0, chord)) = st.take()
                    && let Some(tx) = TX.get()
                {
                    let _ = tx.send(HotkeyEvent::Up { held_ms: t0.elapsed().as_millis() as u64, chord });
                }
            } else if down && let Some((_, chord)) = st.as_mut() {
                *chord = true;
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

/// Drops the raw keyboard and mouse input that the window library asks for and we don't use.
/// While a process has it, Windows doesn't call that process's own keyboard hooks when one of its
/// windows has the focus, so hold-to-talk and Esc twice would go dead after a click on the bar.
/// Call once the event loop runs.
pub fn release_raw_input() {
    let remove = |usage| RAWINPUTDEVICE { usUsagePage: 1, usUsage: usage, dwFlags: RIDEV_REMOVE, hwndTarget: HWND::default() };
    let devices = [remove(2), remove(6)]; // mouse, keyboard
    if let Err(e) = unsafe { RegisterRawInputDevices(&devices, size_of::<RAWINPUTDEVICE>() as u32) } {
        tracing::warn!("the talk key may not work while winpilot's own window is focused: {e}");
    }
}

/// Starts the hook thread. Events arrive on the returned receiver.
pub fn start(vk: u32) -> mpsc::Receiver<HotkeyEvent> {
    let (tx, rx) = mpsc::channel();
    let _ = TX.set(tx);
    set_key(vk);
    // Tests drive the hotkey with SendInput, which real use ignores.
    ALLOW_INJECTED.store(std::env::var_os("WINPILOT_TEST_INJECTED_HOTKEY").is_some(), Ordering::Relaxed);
    std::thread::Builder::new()
        .name("winpilot-hotkey".into())
        .spawn(|| unsafe {
            let module = GetModuleHandleW(None).ok();
            if let Err(e) = SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook), module.map(Into::into), 0) {
                tracing::warn!("hold-to-talk unavailable: {e}");
                return;
            }
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        })
        .expect("hotkey thread");
    rx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_key_names() {
        assert_eq!(parse("Right Ctrl"), Some(VK_RCONTROL.0 as u32));
        assert_eq!(parse("right-alt"), Some(VK_RMENU.0 as u32));
        assert_eq!(parse("F8"), Some(VK_F8.0 as u32));
        assert_eq!(parse("f25"), None);
        assert_eq!(parse("banana"), None);
    }
}
