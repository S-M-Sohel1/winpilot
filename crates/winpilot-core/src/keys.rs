//! Key combos like `ctrl+s`, `alt+f4`, `enter`, sent as real key presses.

use anyhow::{Result, anyhow, bail};
use windows::Win32::UI::Input::KeyboardAndMouse::*;

/// One combo: modifiers held while `key` is pressed.
#[derive(Debug, Clone, PartialEq)]
pub struct Combo {
    pub mods: Vec<VIRTUAL_KEY>,
    pub key: VIRTUAL_KEY,
    /// The key's name as written, for messages and safety checks.
    pub name: String,
}

fn named(k: &str) -> Option<VIRTUAL_KEY> {
    Some(match k {
        "enter" | "return" => VK_RETURN,
        "esc" | "escape" => VK_ESCAPE,
        "tab" => VK_TAB,
        "space" => VK_SPACE,
        "backspace" | "bksp" => VK_BACK,
        "delete" | "del" => VK_DELETE,
        "insert" | "ins" => VK_INSERT,
        "home" => VK_HOME,
        "end" => VK_END,
        "pageup" | "pgup" => VK_PRIOR,
        "pagedown" | "pgdn" => VK_NEXT,
        "up" => VK_UP,
        "down" => VK_DOWN,
        "left" => VK_LEFT,
        "right" => VK_RIGHT,
        "menu" | "apps" | "contextmenu" => VK_APPS,
        "printscreen" | "prtsc" => VK_SNAPSHOT,
        "capslock" => VK_CAPITAL,
        "plus" => VK_OEM_PLUS,
        "minus" => VK_OEM_MINUS,
        _ => {
            if let Some(n) = k.strip_prefix('f').and_then(|n| n.parse::<u16>().ok())
                && (1..=24).contains(&n)
            {
                return Some(VIRTUAL_KEY(VK_F1.0 + n - 1));
            }
            let mut chars = k.chars();
            let (Some(c), None) = (chars.next(), chars.next()) else { return None };
            if c.is_ascii_alphanumeric() {
                return Some(VIRTUAL_KEY(c.to_ascii_uppercase() as u16));
            }
            // Punctuation: whatever key types it on the current layout, without Shift.
            let r = unsafe { VkKeyScanW(c as u16) };
            if r == -1 || (r >> 8) & 0xFF != 0 {
                return None;
            }
            VIRTUAL_KEY((r & 0xFF) as u16)
        }
    })
}

fn modifier(k: &str) -> Option<VIRTUAL_KEY> {
    Some(match k {
        "ctrl" | "control" => VK_CONTROL,
        "shift" => VK_SHIFT,
        "alt" => VK_MENU,
        "win" | "windows" | "meta" | "super" => VK_LWIN,
        _ => return None,
    })
}

/// Parses `"ctrl+a delete"` or `"ctrl+shift+s, enter"` into combos, in order.
pub fn parse(spec: &str) -> Result<Vec<Combo>> {
    let mut out = Vec::new();
    for part in spec.split([' ', ',']).map(str::trim).filter(|s| !s.is_empty()) {
        let lower = part.to_lowercase();
        let pieces: Vec<&str> = lower.split('+').collect();
        // "ctrl++" means Ctrl and the plus key.
        let pieces: Vec<&str> = if lower.ends_with("++") {
            let mut p: Vec<&str> = lower.trim_end_matches('+').split('+').collect();
            p.push("plus");
            p
        } else {
            pieces
        };
        let (last, mod_names) = pieces.split_last().ok_or_else(|| anyhow!("empty key in \"{spec}\""))?;
        let mut mods = Vec::new();
        for m in mod_names {
            mods.push(modifier(m).ok_or_else(|| anyhow!("unknown modifier \"{m}\" in \"{part}\""))?);
        }
        let key = match named(last) {
            Some(k) => k,
            None if modifier(last).is_some() => bail!("\"{part}\" has no main key"),
            None => bail!("unknown key \"{last}\"; use names like enter, tab, esc, f5, ctrl+s, alt+f4"),
        };
        let canon = match *last {
            "del" => "delete",
            "return" => "enter",
            "escape" => "esc",
            "bksp" => "backspace",
            other => other,
        };
        let name = mod_names.iter().copied().chain([canon]).collect::<Vec<_>>().join("+");
        out.push(Combo { mods, key, name });
    }
    if out.is_empty() {
        bail!("no keys given");
    }
    Ok(out)
}

/// Space or Enter: presses the focused button, or a dialog's default button.
pub fn activates(c: &Combo) -> bool {
    matches!(c.key, VK_SPACE | VK_RETURN) && !c.mods.iter().any(|m| matches!(*m, VK_MENU | VK_LWIN))
}

/// The Enter key, with or without modifiers.
pub fn is_enter(c: &Combo) -> bool {
    c.key == VK_RETURN
}

/// Puts text into the focused field: a character key (with or without Shift), or a paste.
pub fn types_text(c: &Combo) -> bool {
    let ctrl = c.mods.contains(&VK_CONTROL);
    let other = c.mods.iter().any(|m| matches!(*m, VK_MENU | VK_LWIN));
    let paste = (ctrl && c.key == VIRTUAL_KEY('V' as u16)) || (c.mods.contains(&VK_SHIFT) && c.key == VK_INSERT);
    let k = c.key.0;
    let character = matches!(k, 0x30..=0x39 | 0x41..=0x5A) || c.key == VK_SPACE || (0xBA..=0xE2).contains(&k);
    paste || (character && !ctrl && !other)
}

fn is_extended(vk: VIRTUAL_KEY) -> bool {
    matches!(
        vk,
        VK_INSERT | VK_DELETE | VK_HOME | VK_END | VK_PRIOR | VK_NEXT | VK_UP | VK_DOWN | VK_LEFT
            | VK_RIGHT | VK_LWIN | VK_RWIN | VK_APPS | VK_SNAPSHOT | VK_DIVIDE | VK_NUMLOCK
    )
}

fn ev(vk: VIRTUAL_KEY, up: bool) -> INPUT {
    let scan = unsafe { MapVirtualKeyW(vk.0 as u32, MAPVK_VK_TO_VSC) } as u16;
    let mut flags = KEYBD_EVENT_FLAGS(0);
    if up {
        flags |= KEYEVENTF_KEYUP;
    }
    if is_extended(vk) {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT { wVk: vk, wScan: scan, dwFlags: flags, time: 0, dwExtraInfo: crate::input::MARK },
        },
    }
}

/// Presses one combo: modifiers down, key down/up, modifiers up (reverse order).
pub fn send(c: &Combo, gap_ms: u64) -> Result<()> {
    let mut seq: Vec<INPUT> = c.mods.iter().map(|m| ev(*m, false)).collect();
    seq.push(ev(c.key, false));
    seq.push(ev(c.key, true));
    seq.extend(c.mods.iter().rev().map(|m| ev(*m, true)));
    for e in &seq {
        crate::input::send(std::slice::from_ref(e))?;
        std::thread::sleep(std::time::Duration::from_millis(gap_ms.min(10)));
    }
    std::thread::sleep(std::time::Duration::from_millis(gap_ms));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_combos_and_sequences() {
        let c = parse("ctrl+shift+s, enter").unwrap();
        assert_eq!(c.len(), 2);
        assert_eq!(c[0].mods, vec![VK_CONTROL, VK_SHIFT]);
        assert_eq!(c[0].key, VIRTUAL_KEY('S' as u16));
        assert_eq!(c[1].key, VK_RETURN);
        assert_eq!(parse("Alt+F4").unwrap()[0].key, VK_F4);
        assert_eq!(parse("ctrl++").unwrap()[0].key, VK_OEM_PLUS);
        assert!(parse("ctrl+").is_err());
        assert!(parse("hyper+x").is_err());
        assert!(parse("").is_err());
    }

    #[test]
    fn sorts_keys_that_type_or_press() {
        let k = |s: &str| parse(s).unwrap().remove(0);
        for s in ["a", "shift+a", "7", "space", "ctrl+v", "shift+insert", ";"] {
            assert!(types_text(&k(s)), "{s} types");
        }
        for s in ["tab", "enter", "ctrl+a", "alt+f4", "backspace", "left"] {
            assert!(!types_text(&k(s)), "{s} doesn't type");
        }
        assert!(activates(&k("space")) && activates(&k("enter")) && activates(&k("ctrl+enter")));
        assert!(!activates(&k("alt+enter")) && !activates(&k("tab")));
    }
}
