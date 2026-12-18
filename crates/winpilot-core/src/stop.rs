//! Emergency stop: pressing Esc twice quickly (real keyboard only) blocks actions for a few seconds
//! and aborts typing in progress.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE;
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, HC_ACTION, KBDLLHOOKSTRUCT, LLKHF_INJECTED, MSG,
    SetWindowsHookExW, TranslateMessage, WH_KEYBOARD_LL, WM_KEYDOWN,
};

const DOUBLE_PRESS_MS: u64 = 600;
const BLOCK_MS: u64 = 5_000;

static LAST_ESC_MS: AtomicU64 = AtomicU64::new(0);
static STOP_UNTIL_MS: AtomicU64 = AtomicU64::new(0);

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

pub fn is_stopped() -> bool {
    now_ms() < STOP_UNTIL_MS.load(Ordering::Relaxed)
}

pub const STOPPED_MSG: &str =
    "Stopped: the user pressed Esc twice. Do not retry; ask the user what to do next.";

/// Installs the low-level keyboard hook on its own thread with a message loop.
pub fn start_hook() {
    std::thread::Builder::new()
        .name("winpilot-esc-hook".into())
        .spawn(|| unsafe {
            let module = GetModuleHandleW(None).ok();
            let hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook_proc), module.map(Into::into), 0);
            if let Err(e) = hook {
                tracing::warn!("Esc-twice stop unavailable: {e}");
                return;
            }
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        })
        .ok();
}

unsafe extern "system" fn hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 && wparam.0 as u32 == WM_KEYDOWN {
        let k = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        let injected = (k.flags.0 & LLKHF_INJECTED.0) != 0;
        if k.vkCode == VK_ESCAPE.0 as u32 && !injected {
            let now = now_ms();
            let last = LAST_ESC_MS.swap(now, Ordering::Relaxed);
            if now.saturating_sub(last) < DOUBLE_PRESS_MS {
                STOP_UNTIL_MS.store(now + BLOCK_MS, Ordering::Relaxed);
                LAST_ESC_MS.store(0, Ordering::Relaxed);
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}
