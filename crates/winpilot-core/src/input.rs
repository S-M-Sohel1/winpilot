//! Real keyboard and mouse input through SendInput (the fallback path).

use anyhow::{Result, bail};
use std::mem::size_of;
use windows::Win32::Foundation::POINT;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetKeyState, GetKeyboardLayout, HKL, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT,
    KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MAPVK_VK_TO_VSC, MOUSE_EVENT_FLAGS,
    MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_MOVE, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN,
    MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_WHEEL, MOUSEINPUT,
    MapVirtualKeyExW, SendInput, VIRTUAL_KEY, VK_CAPITAL, VK_RETURN,
    VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT, VK_TAB, VkKeyScanExW,
};
use windows::Win32::UI::Input::KeyboardAndMouse::GetDoubleClickTime;
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SetCursorPos,
};

/// Tags our own injected events.
pub(crate) const MARK: usize = 0x5750_4C54;

fn key(vk: VIRTUAL_KEY, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT { wVk: vk, wScan: scan, dwFlags: flags, time: 0, dwExtraInfo: MARK },
        },
    }
}

pub(crate) fn send(inputs: &[INPUT]) -> Result<()> {
    let sent = unsafe { SendInput(inputs, size_of::<INPUT>() as i32) };
    if sent as usize != inputs.len() {
        bail!("Windows blocked the input (an elevated window or a secure desktop may be in front)");
    }
    Ok(())
}

/// Whether Ctrl, Alt, Shift or Win is down right now. Keys sent then would become shortcuts.
pub fn modifier_held() -> bool {
    [VK_CONTROL, VK_MENU, VK_SHIFT, VK_LWIN, VK_RWIN].iter().any(|k| unsafe { GetAsyncKeyState(k.0 as i32) } < 0)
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
/// `keep_going` runs before every character; it can wait or abort.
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
    for ch in text.chars() {
        keep_going()?;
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

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Button {
    Left,
    Right,
    Middle,
}

impl Button {
    pub fn parse(s: Option<&str>) -> anyhow::Result<Self> {
        match s.map(|s| s.trim().to_lowercase()).as_deref() {
            None | Some("") | Some("left") => Ok(Self::Left),
            Some("right") => Ok(Self::Right),
            Some("middle") => Ok(Self::Middle),
            Some(o) => bail!("unknown button \"{o}\"; use left, right or middle"),
        }
    }
}

fn mouse(flags: MOUSE_EVENT_FLAGS, data: i32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT { dx: 0, dy: 0, mouseData: data as u32, dwFlags: flags, time: 0, dwExtraInfo: MARK },
        },
    }
}

/// Where the user's pointer was before a [`PointerHold`] began, once a mouse action moved it.
static HELD: std::sync::Mutex<Option<POINT>> = std::sync::Mutex::new(None);
/// How many [`PointerHold`]s are alive. Holds nest (`draw` inside `run_steps`); only the
/// outermost one puts the pointer back, so an inner one ending doesn't close a hover menu that
/// the next step still needs.
static HOLDS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// While alive, mouse actions leave the pointer where they end instead of putting it back after
/// each one, so a menu that opens on hover (a colour palette, a flyout) stays open for the next
/// click. Dropping the last one puts the pointer back where the user left it.
pub struct PointerHold(());

pub fn hold_pointer() -> PointerHold {
    HOLDS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    PointerHold(())
}

impl Drop for PointerHold {
    fn drop(&mut self) {
        if HOLDS.fetch_sub(1, std::sync::atomic::Ordering::SeqCst) == 1
            && let Some(p) = HELD.lock().unwrap_or_else(|e| e.into_inner()).take()
        {
            let _ = unsafe { SetCursorPos(p.x, p.y) };
        }
    }
}

/// The point to put the pointer back to after a mouse action, or None to leave it (no position
/// known, or a [`PointerHold`] will put it back later).
fn pointer_home() -> Option<POINT> {
    let mut now = POINT::default();
    let known = unsafe { GetCursorPos(&mut now) }.is_ok();
    if HOLDS.load(std::sync::atomic::Ordering::SeqCst) > 0 {
        let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
        if held.is_none() && known {
            *held = Some(now);
        }
        return None;
    }
    known.then_some(now)
}

/// Moves the pointer to (x, y), runs `f`, then puts the pointer back where the user left it.
fn at_point(x: i32, y: i32, f: impl FnOnce() -> Result<()>) -> Result<()> {
    unsafe {
        let home = pointer_home();
        SetCursorPos(x, y)?;
        std::thread::sleep(std::time::Duration::from_millis(15));
        let r = f();
        std::thread::sleep(std::time::Duration::from_millis(30));
        if let Some(p) = home {
            let _ = SetCursorPos(p.x, p.y);
        }
        r
    }
}

/// Clicks at screen coordinates (physical pixels), once or twice.
pub fn click(x: i32, y: i32, button: Button, double: bool) -> Result<()> {
    let (down, up) = match button {
        Button::Left => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
        Button::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
        Button::Middle => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
    };
    at_point(x, y, || {
        send(&[mouse(down, 0), mouse(up, 0)])?;
        if double {
            let gap = (unsafe { GetDoubleClickTime() } / 4).clamp(20, 120);
            std::thread::sleep(std::time::Duration::from_millis(gap as u64));
            send(&[mouse(down, 0), mouse(up, 0)])?;
        }
        Ok(())
    })
}

/// Turns the mouse wheel at screen coordinates. Positive `notches` scroll down/right.
pub fn wheel(x: i32, y: i32, notches: i32, horizontal: bool) -> Result<()> {
    at_point(x, y, || {
        for _ in 0..notches.unsigned_abs() {
            let (flags, delta) = if horizontal {
                (MOUSEEVENTF_HWHEEL, 120 * notches.signum())
            } else {
                (MOUSEEVENTF_WHEEL, -120 * notches.signum())
            };
            send(&[mouse(flags, delta)])?;
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        Ok(())
    })
}

/// A real pointer move to screen coordinates (physical pixels), as a mouse would make it.
fn move_to(x: i32, y: i32) -> INPUT {
    let (vx, vy, vw, vh) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN).max(2),
            GetSystemMetrics(SM_CYVIRTUALSCREEN).max(2),
        )
    };
    let mut i = mouse(MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK, 0);
    i.Anonymous.mi.dx = ((x - vx) as i64 * 65535 / (vw - 1) as i64) as i32;
    i.Anonymous.mi.dy = ((y - vy) as i64 * 65535 / (vh - 1) as i64) as i32;
    i
}

/// Drags with the left button from one screen point to another, so apps see a real drag, then
/// puts the pointer back where the user left it.
pub fn drag(from: (i32, i32), to: (i32, i32)) -> Result<()> {
    drag_path(&[from, to], true)
}

/// Waits precisely for a few milliseconds; plain sleeps round up to the system timer (often 15 ms).
fn pause_exact(ms: f64) {
    let until = std::time::Instant::now() + std::time::Duration::from_secs_f64(ms / 1000.0);
    while std::time::Instant::now() < until {
        std::thread::yield_now();
    }
}

/// Lets go of the left button when dropped while still holding it, also if drawing fails or
/// panics halfway; a button left down would turn the user's next mouse move into a drag.
struct LeftDown(bool);

impl Drop for LeftDown {
    fn drop(&mut self) {
        if self.0 {
            let _ = send(&[mouse(MOUSEEVENTF_LEFTUP, 0)]);
        }
    }
}

/// Draws one stroke with the left button along `points` (screen pixels), as fast as a browser or
/// paint app reliably follows: about a quick hand's speed (15 px every 7 ms). Many apps sample the
/// pointer about once per screen frame (~16 ms), so the whole movement spans at least a few frames
/// (a quicker one is dropped or taken as a tap), and the press and release get time to register.
pub fn stroke(points: &[(i32, i32)]) -> Result<()> {
    const FRAME: f64 = 17.0;
    const STEP_PX: f64 = 15.0;
    let Some(&first) = points.first() else { return Ok(()) };
    let mut path = Vec::new();
    for pair in points.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        let len = f64::from((b.0 - a.0).pow(2) + (b.1 - a.1).pow(2)).sqrt();
        let steps = ((len / STEP_PX).ceil() as i32).clamp(1, 500);
        path.extend((1..=steps).map(|k| (a.0 + (b.0 - a.0) * k / steps, a.1 + (b.1 - a.1) * k / steps)));
    }
    // About 2000 px/s, like a quick hand, but at least 3 frames of movement in all.
    let step_ms = (3.0 * FRAME / path.len().max(1) as f64).max(7.0);
    let home = pointer_home();
    let mut button = LeftDown(false);
    let r = (|| {
        send(&[move_to(first.0, first.1)])?;
        pause_exact(FRAME);
        send(&[mouse(MOUSEEVENTF_LEFTDOWN, 0)])?;
        button.0 = true;
        pause_exact(2.0 * FRAME);
        // Drawing apps start the line at the first move, so make that one tiny.
        if let Some(&next) = points.get(1) {
            send(&[move_to(first.0 + (next.0 - first.0).signum(), first.1 + (next.1 - first.1).signum())])?;
            pause_exact(step_ms);
        }
        for (i, &(x, y)) in path.iter().enumerate() {
            send(&[move_to(x, y)])?;
            // The app sees about one position per frame, so where the path turns it gets up to a
            // frame per 30 degrees: a corner or the bend of a curve isn't cut short. Straight
            // stretches go at full speed.
            let bend = match path.get(i + 1) {
                Some(&n) if i > 0 => turn(path[i - 1], (x, y), n),
                _ => 0.0,
            };
            pause_exact((FRAME * bend / 30f64.to_radians()).min(FRAME).max(step_ms));
        }
        pause_exact(2.0 * FRAME);
        send(&[mouse(MOUSEEVENTF_LEFTUP, 0)])?;
        button.0 = false;
        // Let the app finish the stroke before the next one starts.
        pause_exact(2.0 * FRAME);
        Ok(())
    })();
    // Let go before the pointer moves back, or that would drag too.
    std::mem::drop(button);
    if let Some(p) = home {
        let _ = unsafe { SetCursorPos(p.x, p.y) };
    }
    r
}

/// How sharply a path turns at `b`, in radians (0 = straight on).
fn turn(a: (i32, i32), b: (i32, i32), c: (i32, i32)) -> f64 {
    let (ux, uy) = (f64::from(b.0 - a.0), f64::from(b.1 - a.1));
    let (vx, vy) = (f64::from(c.0 - b.0), f64::from(c.1 - b.1));
    let (lu, lv) = ((ux * ux + uy * uy).sqrt(), (vx * vx + vy * vy).sqrt());
    if lu < 0.5 || lv < 0.5 {
        return 0.0;
    }
    ((ux * vx + uy * vy) / (lu * lv)).clamp(-1.0, 1.0).acos()
}

/// Holds the left button down along `points` (screen pixels) in small steps, as one stroke, then
/// puts the pointer back. `drop` waits like a person dropping something on a target; without it
/// the stroke is drawn at an even pace, as for a pen on a canvas.
pub fn drag_path(points: &[(i32, i32)], drop: bool) -> Result<()> {
    use std::thread::sleep;
    use std::time::Duration;
    let Some(&first) = points.first() else { return Ok(()) };
    let home = pointer_home();
    let mut button = LeftDown(false);
    let r = (|| {
        send(&[move_to(first.0, first.1)])?;
        sleep(Duration::from_millis(40));
        send(&[mouse(MOUSEEVENTF_LEFTDOWN, 0)])?;
        button.0 = true;
        sleep(Duration::from_millis(if drop { 120 } else { 40 }));
        // Drawing apps start the line at the first move, so make that one tiny: a long first step
        // leaves a gap at the start of the stroke.
        if let Some(&next) = points.get(1) {
            let (dx, dy) = ((next.0 - first.0).signum(), (next.1 - first.1).signum());
            send(&[move_to(first.0 + dx, first.1 + dy)])?;
            sleep(Duration::from_millis(15));
        }
        for pair in points.windows(2) {
            let (a, b) = (pair[0], pair[1]);
            let len = f64::from((b.0 - a.0).pow(2) + (b.1 - a.1).pow(2)).sqrt();
            // At most 8 px a step, so curves through close points stay smooth.
            let steps = ((len / 8.0).ceil() as i32).clamp(1, 400);
            for i in 1..=steps {
                send(&[move_to(a.0 + (b.0 - a.0) * i / steps, a.1 + (b.1 - a.1) * i / steps)])?;
                sleep(Duration::from_millis(if drop { 12 } else { 6 }))
            }
        }
        let last = points[points.len() - 1];
        if drop {
            // Let the drop target notice the pointer before letting go.
            sleep(Duration::from_millis(200));
            send(&[move_to(last.0, last.1)])?;
        }
        sleep(Duration::from_millis(50));
        send(&[mouse(MOUSEEVENTF_LEFTUP, 0)])?;
        button.0 = false;
        Ok(())
    })();
    // Let go before the pointer moves back, or that would drag too.
    std::mem::drop(button);
    sleep(Duration::from_millis(60));
    if let Some(p) = home {
        let _ = unsafe { SetCursorPos(p.x, p.y) };
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_holds_keep_holding_until_the_outer_one_ends() {
        let outer = hold_pointer();
        drop(hold_pointer());
        assert!(pointer_home().is_none(), "an inner hold ending must not end the outer one");
        drop(outer);
        assert_eq!(HOLDS.load(std::sync::atomic::Ordering::SeqCst), 0);
    }
}
