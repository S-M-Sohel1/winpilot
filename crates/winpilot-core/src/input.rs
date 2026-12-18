//! Real keyboard and mouse input through SendInput (the fallback path).

use anyhow::{Result, bail};
use std::mem::size_of;
use windows::Win32::Foundation::POINT;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, GetKeyboardLayout, HKL, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT,
    KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MAPVK_VK_TO_VSC, MOUSEEVENTF_LEFTDOWN,
    MOUSEEVENTF_LEFTUP, MOUSEINPUT, MapVirtualKeyExW, SendInput, VIRTUAL_KEY, VK_CAPITAL, VK_RETURN,
    VK_SHIFT, VK_TAB, VkKeyScanExW,
};
use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, SetCursorPos};

/// Tags our own injected events.
const MARK: usize = 0x5750_4C54;

fn key(vk: VIRTUAL_KEY, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT { wVk: vk, wScan: scan, dwFlags: flags, time: 0, dwExtraInfo: MARK },
        },
    }
}

fn send(inputs: &[INPUT]) -> Result<()> {
    let sent = unsafe { SendInput(inputs, size_of::<INPUT>() as i32) };
    if sent as usize != inputs.len() {
        bail!("Windows blocked the input (an elevated window or a secure desktop may be in front)");
    }
    Ok(())
}

/// Key-down/up events for one chunk of text.
fn events_for(text: &str) -> Vec<INPUT> {
    let mut v = Vec::with_capacity(text.len() * 2);
    for ch in text.chars() {
        match ch {
            '\r' => {}
            '\n' => {
                v.push(key(VK_RETURN, 0, KEYBD_EVENT_FLAGS(0)));
                v.push(key(VK_RETURN, 0, KEYEVENTF_KEYUP));
            }
            '\t' => {
                v.push(key(VK_TAB, 0, KEYBD_EVENT_FLAGS(0)));
                v.push(key(VK_TAB, 0, KEYEVENTF_KEYUP));
            }
            _ => {
                let mut buf = [0u16; 2];
                for unit in ch.encode_utf16(&mut buf) {
                    v.push(key(VIRTUAL_KEY(0), *unit, KEYEVENTF_UNICODE));
                    v.push(key(VIRTUAL_KEY(0), *unit, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP));
                }
            }
        }
    }
    v
}

/// A key on the keyboard layout: virtual key, scan code, and whether Shift is needed.
struct LayoutKey {
    vk: u16,
    scan: u16,
    shift: bool,
}

/// The key for `ch` on layout `hkl`, or None if the layout has no plain or Shift-only key for it.
fn layout_key(ch: char, hkl: HKL, caps_on: bool) -> Option<LayoutKey> {
    if matches!(ch, '\n' | '\r' | '\t') {
        return None;
    }
    let mut units = [0u16; 2];
    if ch.encode_utf16(&mut units).len() != 1 {
        return None;
    }
    let res = unsafe { VkKeyScanExW(units[0], hkl) };
    if res == -1 {
        return None;
    }
    let vk = (res & 0xFF) as u16;
    let mods = ((res >> 8) & 0xFF) as u8;
    if mods & !1 != 0 {
        return None; // needs Ctrl/Alt (AltGr): use a Unicode packet instead
    }
    let mut shift = mods & 1 != 0;
    if caps_on && ch.is_alphabetic() {
        shift = !shift;
    }
    Some(LayoutKey { vk, scan: scan_code(vk, hkl), shift })
}

fn scan_code(vk: u16, hkl: HKL) -> u16 {
    unsafe { MapVirtualKeyExW(vk as u32, MAPVK_VK_TO_VSC, Some(hkl)) as u16 }
}

fn pause(ms: u64) {
    std::thread::sleep(std::time::Duration::from_millis(ms));
}

/// Types text into the foreground window, which belongs to thread `target_thread`.
/// `keep_going` runs every few characters and can abort.
///
/// Characters on the target's keyboard layout are sent as real key presses, `key_delay_ms`
/// apart, with Shift held around the key. Others go as Unicode packets followed by a longer
/// pause: WinUI/TSF apps such as Windows 11 Notepad read a queued packet's character late, so
/// back-to-back packets all come out as the last one, and the key after a packet can lose Shift.
pub fn type_text(
    text: &str,
    target_thread: u32,
    key_delay_ms: u64,
    mut keep_going: impl FnMut() -> Result<()>,
) -> Result<()> {
    let hkl = unsafe { GetKeyboardLayout(target_thread) };
    let caps_on = unsafe { GetKeyState(VK_CAPITAL.0 as i32) } & 1 != 0;
    let shift_scan = scan_code(VK_SHIFT.0, hkl);
    let mut buf = [0u8; 4];
    for (i, ch) in text.chars().enumerate() {
        if i % 8 == 0 {
            keep_going()?;
        }
        match layout_key(ch, hkl, caps_on) {
            Some(k) => {
                let vk = VIRTUAL_KEY(k.vk);
                if k.shift {
                    send(&[key(VK_SHIFT, shift_scan, KEYBD_EVENT_FLAGS(0))])?;
                    pause(key_delay_ms.min(10));
                }
                send(&[key(vk, k.scan, KEYBD_EVENT_FLAGS(0)), key(vk, k.scan, KEYEVENTF_KEYUP)])?;
                if k.shift {
                    pause(key_delay_ms.min(10));
                    send(&[key(VK_SHIFT, shift_scan, KEYEVENTF_KEYUP)])?;
                }
                pause(key_delay_ms);
            }
            None => {
                send(&events_for(ch.encode_utf8(&mut buf)))?;
                pause((key_delay_ms * 4).max(60));
            }
        }
    }
    Ok(())
}

/// Left-clicks at screen coordinates (physical pixels), then puts the pointer back.
pub fn click(x: i32, y: i32) -> Result<()> {
    unsafe {
        let mut old = POINT::default();
        let had_old = GetCursorPos(&mut old).is_ok();
        SetCursorPos(x, y)?;
        let m = |flags| INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT { dx: 0, dy: 0, mouseData: 0, dwFlags: flags, time: 0, dwExtraInfo: MARK },
            },
        };
        let r = send(&[m(MOUSEEVENTF_LEFTDOWN), m(MOUSEEVENTF_LEFTUP)]);
        std::thread::sleep(std::time::Duration::from_millis(30));
        if had_old {
            let _ = SetCursorPos(old.x, old.y);
        }
        r
    }
}
