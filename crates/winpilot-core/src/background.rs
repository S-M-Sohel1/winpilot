//! Typing into a control without bringing its window to the front or using the keyboard.
//!
//! Only used where the result is the same as typing and can be checked by reading it back.
//! Everything else is left to real key presses.

use crate::uia::{self, Node};
use anyhow::{Result, bail};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::Accessibility::IUIAutomationElement;
use windows::Win32::UI::Controls::EM_REPLACESEL;
use windows::Win32::UI::WindowsAndMessaging::{
    ES_LOWERCASE, ES_MULTILINE, ES_NUMBER, ES_PASSWORD, ES_READONLY, ES_UPPERCASE, GWL_STYLE, GetClassNameW, GetWindowLongW,
    SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_GETTEXT, WM_GETTEXTLENGTH,
};
use windows::core::HSTRING;

const TIMEOUT_MS: u32 = 2_000;
/// Reading back more than this is too slow; such documents are typed into with real keys.
const MAX_EXISTING: usize = 200_000;

pub enum Typed {
    /// Done. Holds the field's new value if it was set through UI Automation, which leaves the
    /// cursor wherever it was.
    Yes(Option<String>),
    /// Nothing changed, so real keys can be used instead.
    NotPossible,
    /// The control changed the text, such as a phone field adding dashes.
    Differs(String),
}

/// Types `text` into `e` if that can be done in the background. `filled` is what an earlier call
/// left in this field, so this one continues after it.
pub fn type_text(e: &IUIAutomationElement, n: &Node, text: &str, filled: Option<&str>) -> Result<Typed> {
    if text.is_empty() || n.password || !n.enabled || text.chars().any(|c| c.is_control() && c != '\n' && c != '\r') {
        return Ok(Typed::NotPossible);
    }
    match native_edit(e) {
        Some((hwnd, style)) => type_native(hwnd, style, text),
        None => type_value(e, n, text, filled),
    }
}

/// The window handle and style of a classic Edit or RichEdit control (also inside WinForms).
fn native_edit(e: &IUIAutomationElement) -> Option<(HWND, i32)> {
    let hwnd = unsafe { e.CurrentNativeWindowHandle() }.ok().filter(|h| !h.0.is_null())?;
    let mut buf = [0u16; 128];
    let len = unsafe { GetClassNameW(hwnd, &mut buf) } as usize;
    let class = String::from_utf16_lossy(&buf[..len]).to_lowercase();
    if class == "edit" || class.contains(".edit.") || class.contains("richedit") {
        Some((hwnd, unsafe { GetWindowLongW(hwnd, GWL_STYLE) }))
    } else {
        None
    }
}

fn send(hwnd: HWND, msg: u32, w: usize, l: isize) -> Option<usize> {
    let mut out = 0usize;
    let ok = unsafe { SendMessageTimeoutW(hwnd, msg, WPARAM(w), LPARAM(l), SMTO_ABORTIFHUNG, TIMEOUT_MS, Some(&mut out)) };
    (ok.0 != 0).then_some(out)
}

fn native_text(hwnd: HWND) -> Option<String> {
    let len = send(hwnd, WM_GETTEXTLENGTH, 0, 0)?;
    if len > MAX_EXISTING {
        return None;
    }
    let mut buf = vec![0u16; len + 1];
    let got = send(hwnd, WM_GETTEXT, buf.len(), buf.as_mut_ptr() as isize)?;
    Some(newlines(&String::from_utf16_lossy(&buf[..got.min(len)])))
}

fn newlines(s: &str) -> String {
    s.replace("\r\n", "\n").replace('\r', "\n")
}

/// Inserts at the cursor, as typing would, with undo.
fn type_native(hwnd: HWND, style: i32, text: &str) -> Result<Typed> {
    let text = newlines(text);
    if style & (ES_READONLY | ES_NUMBER | ES_PASSWORD | ES_UPPERCASE | ES_LOWERCASE) != 0
        || (text.contains('\n') && style & ES_MULTILINE == 0)
    {
        return Ok(Typed::NotPossible);
    }
    let Some(before) = native_text(hwnd) else { return Ok(Typed::NotPossible) };
    let insert = HSTRING::from(text.replace('\n', "\r\n"));
    if send(hwnd, EM_REPLACESEL, 1, insert.as_ptr() as isize).is_none() {
        // It may still happen once the app wakes up, so typing it again could double it.
        bail!("the app didn't answer while typing; read the window to see whether the text arrived");
    }
    let Some(after) = native_text(hwnd) else {
        bail!("typed, but the text couldn't be read back; read the window to check it");
    };
    Ok(if after == before {
        Typed::NotPossible
    } else if after.contains(&text) {
        Typed::Yes(None)
    } else {
        Typed::Differs(uia::clip(&after, 200))
    })
}

/// Fills an empty one-line field through UI Automation, or adds to one it filled before. With other
/// text already there, where typing
/// would land isn't known, so that's left to real keys.
fn type_value(e: &IUIAutomationElement, n: &Node, text: &str, filled: Option<&str>) -> Result<Typed> {
    if !matches!(uia::type_name(n.ctype), "Edit" | "ComboBox") || text.contains(['\n', '\r']) || !plain_field(e) {
        return Ok(Typed::NotPossible);
    }
    let Some(before) = uia::raw_value(e).filter(|v| v.is_empty() || Some(v.as_str()) == filled) else {
        return Ok(Typed::NotPossible);
    };
    let want = format!("{before}{text}");
    if uia::set_value(e, &want).is_err() {
        return Ok(Typed::NotPossible);
    }
    // Browsers update their accessibility tree a little later.
    let t0 = Instant::now();
    loop {
        match uia::raw_value(e) {
            Some(v) if v == want => return Ok(Typed::Yes(Some(v))),
            Some(v) if v != before => return Ok(Typed::Differs(uia::clip(&v, 200))),
            _ if t0.elapsed() > Duration::from_millis(1500) => return Ok(Typed::NotPossible),
            _ => std::thread::sleep(Duration::from_millis(30)),
        }
    }
}

/// Rich editors on web pages (chat boxes in Slack or Discord) keep their own copy of the text and
/// miss a value set from outside. Browsers mark them, and plain text areas, as multi-line.
fn plain_field(e: &IUIAutomationElement) -> bool {
    let framework = unsafe { e.CurrentFrameworkId() }.map(|b| b.to_string()).unwrap_or_default();
    match framework.as_str() {
        "Chrome" => {
            let aria = unsafe { e.CurrentAriaProperties() }.map(|b| b.to_string()).unwrap_or_default();
            !aria.contains("multiline=true")
        }
        "Gecko" => false,
        _ => true,
    }
}
