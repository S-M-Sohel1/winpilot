//! Desktop tests: drive a throwaway window through every Engine action.
//! They use the real keyboard and mouse for a few seconds, so they're ignored by default:
//! `cargo test -p winpilot-core -- --ignored --test-threads=1`

use serde_json::json;
use std::ffi::c_void;
use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering};
use std::sync::mpsc;
use std::time::Duration;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, PCWSTR, w};
use winpilot_core::{Config, Engine, Target, WaitFor};

const BUTTON_ID: usize = 101;
static CLICKS: AtomicU32 = AtomicU32::new(0);
static LABEL: AtomicIsize = AtomicIsize::new(0);

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_COMMAND if (wp.0 & 0xFFFF) == BUTTON_ID => {
                let n = CLICKS.fetch_add(1, Ordering::SeqCst) + 1;
                let text = HSTRING::from(format!("clicked {n}"));
                let _ = SetWindowTextW(HWND(LABEL.load(Ordering::SeqCst) as *mut c_void), &text);
                LRESULT(0)
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

struct TestWindow {
    title: String,
    hwnd: isize,
    button: isize,
}

/// Creates the test window on its own thread with a message loop.
fn spawn_window() -> TestWindow {
    let title = format!("winpilot-selftest-{}", std::process::id());
    let (tx, rx) = mpsc::channel();
    let t = title.clone();
    std::thread::spawn(move || unsafe {
        let inst = GetModuleHandleW(None).unwrap();
        let class = w!("WinpilotSelfTest");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: inst.into(),
            lpszClassName: class,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap(),
            hbrBackground: windows::Win32::Graphics::Gdi::HBRUSH((windows::Win32::Graphics::Gdi::COLOR_WINDOW.0 + 1) as *mut c_void),
            ..Default::default()
        };
        RegisterClassW(&wc);
        let main = CreateWindowExW(
            WINDOW_EX_STYLE(0), class, &HSTRING::from(t.as_str()), WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            120, 120, 520, 420, None, None, Some(inst.into()), None,
        )
        .unwrap();
        let child = |cls: PCWSTR, text: &str, style: WINDOW_STYLE, x, y, cx, cy, id: usize| {
            CreateWindowExW(
                WS_EX_CLIENTEDGE, cls, &HSTRING::from(text), WS_CHILD | WS_VISIBLE | style, x, y, cx, cy,
                Some(main), Some(HMENU(id as *mut c_void)), Some(inst.into()), None,
            )
            .unwrap()
        };
        child(w!("STATIC"), "Notes:", WINDOW_STYLE(0), 10, 10, 80, 22, 0);
        child(w!("EDIT"), "", WINDOW_STYLE((ES_MULTILINE | ES_AUTOVSCROLL) as u32) | WS_VSCROLL, 10, 35, 480, 90, 102);
        let button = child(w!("BUTTON"), "Press me", WINDOW_STYLE(BS_PUSHBUTTON as u32), 10, 135, 120, 30, BUTTON_ID);
        let label = child(w!("STATIC"), "clicked 0", WINDOW_STYLE(0), 150, 140, 200, 22, 0);
        LABEL.store(label.0 as isize, Ordering::SeqCst);
        let list = child(w!("LISTBOX"), "", WINDOW_STYLE(LBS_NOTIFY as u32) | WS_VSCROLL, 10, 175, 480, 180, 103);
        for i in 0..200 {
            let item = HSTRING::from(format!("item {i}"));
            SendMessageW(list, LB_ADDSTRING, Some(WPARAM(0)), Some(LPARAM(item.as_ptr() as isize)));
        }
        let _ = SetForegroundWindow(main);
        tx.send((main.0 as isize, button.0 as isize)).unwrap();
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    });
    let (hwnd, button) = rx.recv_timeout(Duration::from_secs(5)).expect("test window");
    std::thread::sleep(Duration::from_millis(400));
    TestWindow { title, hwnd, button }
}

/// The id of the first listed control whose type and name start with `what`, e.g. `Document` or
/// `Button "Press me"`, in a read_window outline.
fn id_of(outline: &str, what: &str) -> String {
    let ctype = what;
    outline
        .lines()
        .map(str::trim_start)
        .find(|l| l.split_once(' ').is_some_and(|(_, rest)| rest.starts_with(what)))
        .and_then(|l| l.split_whitespace().next())
        .unwrap_or_else(|| panic!("no {ctype} in:\n{outline}"))
        .to_string()
}

fn by_id(id: &str) -> Target {
    Target { id: Some(id.into()), ..Default::default() }
}

fn by_name(name: &str) -> Target {
    Target { name: Some(name.into()), ..Default::default() }
}

#[test]
#[ignore = "drives the real desktop; run with --ignored"]
fn every_action_on_a_test_window() {
    let tw = spawn_window();
    let win = format!("0x{:X}", tw.hwnd);
    let config = Config { log_actions: false, confirm_words: vec![], allow_own_windows: true, ..Config::default() };
    let e = Engine::start(config).expect("engine");

    // list + read
    let list = e.list_windows(Some(tw.title.clone())).unwrap();
    assert!(list.contains(&tw.title), "{list}");
    let outline = e.read_window(win.clone(), None, false).unwrap();
    for want in ["Button \"Press me\"", "Text \"clicked 0\"", "Document", "List"] {
        assert!(outline.contains(want), "missing {want} in:\n{outline}");
    }
    let edit = id_of(&outline, "Document");

    // type, then select-all + backspace + type again
    e.type_text(win.clone(), by_id(&edit), "Hello, World! 123".into(), false, false).unwrap();
    std::thread::sleep(Duration::from_millis(200));
    let o = e.read_window(win.clone(), None, false).unwrap();
    assert!(o.contains("value=\"Hello, World! 123\""), "{o}");
    let edit = id_of(&o, "Document");
    e.type_text(win.clone(), by_id(&edit), String::new(), false, false).unwrap(); // focuses the edit
    // The classic EDIT control has no Ctrl+A; select with Shift+Ctrl+Home instead.
    e.press_keys(win.clone(), "ctrl+end shift+ctrl+home backspace".into(), 1).unwrap();
    e.type_text(win.clone(), Target::default(), "abc\ndef".into(), false, false).unwrap();
    std::thread::sleep(Duration::from_millis(200));
    let o = e.read_window(win.clone(), None, false).unwrap();
    assert!(o.contains("value=\"abc\\ndef\""), "{o}");

    // replace without the keyboard
    let edit = id_of(&o, "Document");
    e.type_text(win.clone(), by_id(&edit), "replaced".into(), true, false).unwrap();
    assert!(e.read_window(win.clone(), None, false).unwrap().contains("value=\"replaced\""));

    // press by name (no mouse), click by id (mouse), click by screenshot pixels (mouse)
    e.press(win.clone(), by_name("Press me")).unwrap();
    std::thread::sleep(Duration::from_millis(150));
    let o = e.read_window(win.clone(), None, false).unwrap();
    assert!(o.contains("\"clicked 1\""), "{o}");
    let button = id_of(&o, "Button \"Press me\"");
    let r = e.click(win.clone(), by_id(&button), None, None, false).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let o = e.read_window(win.clone(), None, false).unwrap();
    let mut br = RECT::default();
    unsafe { GetWindowRect(HWND(tw.button as *mut c_void), &mut br).unwrap() };
    assert!(o.contains("\"clicked 2\""), "click said: {r}\nbutton rect {br:?}\n{o}");

    let shot = e.screenshot(win.clone(), Some(2560), None).unwrap();
    assert_eq!(&shot.jpeg[..2], &[0xFF, 0xD8], "not a JPEG");
    let (mut frame, mut br) = (RECT::default(), RECT::default());
    unsafe {
        DwmGetWindowAttribute(HWND(tw.hwnd as *mut c_void), DWMWA_EXTENDED_FRAME_BOUNDS, &mut frame as *mut RECT as *mut c_void, 16).unwrap();
        GetWindowRect(HWND(tw.button as *mut c_void), &mut br).unwrap();
    }
    let x = ((br.left + br.right) / 2 - frame.left) as f64;
    let y = ((br.top + br.bottom) / 2 - frame.top) as f64;
    e.click(win.clone(), Target::default(), Some((x, y)), None, false).unwrap();
    std::thread::sleep(Duration::from_millis(150));
    let o = e.read_window(win.clone(), None, false).unwrap();
    assert!(o.contains("\"clicked 3\""), "{o}");

    // scroll the 200-item list
    let list_id = id_of(&o, "List");
    let r = e.scroll(win.clone(), by_id(&list_id), Some("down".into()), 20, None).unwrap();
    assert!(r.contains("scrolled") || r.contains("wheel"), "{r}");
    if let Some(p) = r.split("now at ").nth(1) {
        let pct: f64 = p.trim_end_matches(|c: char| !c.is_ascii_digit()).split('%').next().unwrap().parse().unwrap();
        assert!(pct > 0.0, "{r}");
    }

    // focus, then close
    e.focus_window(win.clone()).unwrap();
    let r = e.close_window(win.clone()).unwrap();
    assert!(r.starts_with("closed"), "{r}");
}

#[test]
#[ignore = "drives the real desktop; run with --ignored"]
fn blocked_apps_are_refused() {
    let tw = spawn_window();
    let me = std::env::current_exe().unwrap();
    let exe = me.file_name().unwrap().to_string_lossy().to_string();
    let e = Engine::start(Config { blocked_apps: vec![exe], log_actions: false, allow_own_windows: true, ..Config::default() }).unwrap();
    let win = format!("0x{:X}", tw.hwnd);
    let err = e.read_window(win.clone(), None, false).unwrap_err().to_string();
    assert!(err.contains("block list"), "{err}");
    assert!(!e.list_windows(None).unwrap().contains(&tw.title));
    unsafe {
        let _ = PostMessageW(Some(HWND(tw.hwnd as *mut c_void)), WM_CLOSE, WPARAM(0), LPARAM(0));
    }
}

#[test]
#[ignore = "drives the real desktop; run with --ignored"]
fn bad_input_gives_clear_errors() {
    let e = Engine::start(Config { log_actions: false, allow_own_windows: true, ..Config::default() }).unwrap();
    let err = e.read_window("no-such-window-xyz".into(), None, false).unwrap_err().to_string();
    assert!(err.contains("list_windows"), "{err}");
    let tw = spawn_window();
    let win = format!("0x{:X}", tw.hwnd);
    let err = e.press_keys(win.clone(), "hyper+x".into(), 1).unwrap_err().to_string();
    assert!(err.contains("unknown modifier"), "{err}");
    let err = e.press(win.clone(), by_id("e999")).unwrap_err().to_string();
    assert!(err.contains("read_window"), "{err}");
    let err = e.scroll(win.clone(), Target::default(), Some("sideways".into()), 1, None).unwrap_err().to_string();
    assert!(err.contains("direction"), "{err}");
    e.close_window(win).unwrap();
}

#[test]
#[ignore = "drives the real desktop; run with --ignored"]
fn run_steps_runs_in_order_and_stops_at_the_first_failure() {
    let tw = spawn_window();
    let win = format!("0x{:X}", tw.hwnd);
    let e = Engine::start(Config { log_actions: false, confirm_words: vec![], allow_own_windows: true, ..Config::default() })
        .unwrap();
    let outline = e.read_window(win.clone(), None, false).unwrap();
    let edit = id_of(&outline, "Document");
    let before = CLICKS.load(Ordering::SeqCst);

    // Every step runs, in order, ids from the earlier read still work, and a read at the end sees the result.
    let out = e.run_steps(&json!({ "steps": [
        { "tool": "type_text", "args": { "window": win, "id": edit, "text": "abc" } },
        { "tool": "wait", "args": { "ms": 50 } },
        { "tool": "press", "args": { "window": win, "name": "Press me" } },
        { "tool": "press", "args": { "window": win, "name": "Press me" } },
        { "tool": "read_window", "args": { "window": win } }
    ]}));
    assert!(!out.is_error, "{}", out.text);
    assert!(out.text.contains("All 5 steps done."), "{}", out.text);
    assert_eq!(CLICKS.load(Ordering::SeqCst), before + 2);
    assert!(out.text.contains(&format!("clicked {}", before + 2)), "{}", out.text);
    assert!(out.text.contains("value=\"abc\""), "{}", out.text);

    // A failing step stops the run; the step after it doesn't happen.
    let out = e.run_steps(&json!({ "steps": [
        { "tool": "press", "args": { "window": win, "name": "Press me" } },
        { "tool": "press", "args": { "window": win, "name": "No such button" } },
        { "tool": "press", "args": { "window": win, "name": "Press me" } }
    ]}));
    assert!(out.is_error);
    assert!(out.text.contains("Stopped at step 2 of 3"), "{}", out.text);
    assert_eq!(CLICKS.load(Ordering::SeqCst), before + 3, "step 3 must not run");

    // Bad steps are refused before anything runs.
    let out = e.run_steps(&json!({ "steps": [
        { "tool": "press", "args": { "window": win, "name": "Press me" } },
        { "tool": "screenshot", "args": { "window": win } }
    ]}));
    assert!(out.is_error && out.text.contains("nothing was run"), "{}", out.text);
    let out = e.run_steps(&json!({ "steps": [{ "tool": "run_steps", "args": {} }] }));
    assert!(out.is_error && out.text.contains("can't be used"), "{}", out.text);
    let too_many: Vec<_> = (0..26).map(|_| json!({ "tool": "wait", "args": { "ms": 1 } })).collect();
    assert!(e.run_steps(&json!({ "steps": too_many })).text.contains("too many steps"));
    assert_eq!(CLICKS.load(Ordering::SeqCst), before + 3, "refused runs must not press anything");

    e.close_window(win).unwrap();
}

/// Changes the test window's label from another thread after `ms`, as an app would on its own.
fn set_label_later(text: &'static str, ms: u64) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(ms));
        unsafe {
            let _ = SetWindowTextW(HWND(LABEL.load(Ordering::SeqCst) as *mut c_void), &HSTRING::from(text));
        }
    })
}

#[test]
#[ignore = "drives the real desktop; run with --ignored"]
fn wait_for_sees_changes_text_controls_and_windows() {
    let tw = spawn_window();
    let win = format!("0x{:X}", tw.hwnd);
    let e = Engine::start(Config { log_actions: false, allow_own_windows: true, ..Config::default() }).unwrap();
    let t0 = std::time::Instant::now();

    // changes: compared with the last read; returns only what's new, with an id that works.
    e.read_window(win.clone(), None, false).unwrap();
    let bg = set_label_later("hello from the app", 600);
    let out = e.wait_for(win.clone(), WaitFor::Changes { scope: Target::default(), from_now: false }, Some(5000)).unwrap();
    bg.join().unwrap();
    assert!(t0.elapsed() >= Duration::from_millis(550), "returned before the change");
    // The label and the list (which takes its name from the label) both change.
    assert!(out.contains("2 new, 2 gone"), "{out}");
    assert!(t0.elapsed() < Duration::from_millis(2500), "too slow to notice: {:?}", t0.elapsed());
    let new_line = out.lines().find(|l| l.starts_with("+ e")).unwrap_or_else(|| panic!("{out}"));
    assert!(new_line.contains("hello from the app"), "{out}");
    assert!(!out.contains("Press me"), "unchanged controls must not be listed:\n{out}");
    let id = new_line[2..].split_whitespace().next().unwrap();
    let read = e.read_window(win.clone(), None, false).unwrap();
    assert!(read.contains(&format!("{id} Text \"hello from the app\"")), "{id} not valid:\n{read}");

    // changes from_now: nothing changes, so it times out as an error.
    let err = e
        .wait_for(win.clone(), WaitFor::Changes { scope: Target::default(), from_now: true }, Some(600))
        .unwrap_err()
        .to_string();
    assert!(err.contains("timed out") && err.contains("nothing changed"), "{err}");

    // text shows up later.
    let bg = set_label_later("ready now", 400);
    let out = e.wait_for(win.clone(), WaitFor::Text("READY now".into()), Some(5000)).unwrap();
    bg.join().unwrap();
    assert!(out.contains("ready now"), "{out}");

    // a control that's already there, one that never comes, and one that goes away.
    assert!(e.wait_for(win.clone(), WaitFor::Appears(by_name("Press me")), Some(2000)).unwrap().contains("appeared"));
    assert!(e.wait_for(win.clone(), WaitFor::Enabled(by_name("Press me")), Some(2000)).unwrap().contains("is enabled"));
    let err = e.wait_for(win.clone(), WaitFor::Appears(by_name("Never there")), Some(500)).unwrap_err().to_string();
    assert!(err.contains("timed out"), "{err}");
    let bg = set_label_later("something else", 400);
    let out = e.wait_for(win.clone(), WaitFor::Disappears(by_name("ready now")), Some(5000)).unwrap();
    bg.join().unwrap();
    assert!(out.contains("gone"), "{out}");

    // windows: one that never opens, then ours closing.
    let err = e.wait_for("no-such-window-xyz".into(), WaitFor::Window, Some(400)).unwrap_err().to_string();
    assert!(err.contains("timed out"), "{err}");
    assert!(e.wait_for(win.clone(), WaitFor::Window, Some(1000)).unwrap().contains("window open"));
    let hwnd = tw.hwnd;
    let closer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(400));
        unsafe {
            let _ = PostMessageW(Some(HWND(hwnd as *mut c_void)), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    });
    let out = e.wait_for(win, WaitFor::WindowClosed, Some(5000)).unwrap();
    closer.join().unwrap();
    assert!(out.contains("closed"), "{out}");
}

#[test]
#[ignore = "drives the real desktop; run with --ignored"]
fn held_ctrl_pauses_typing_and_interrupts_end_actions() {
    use windows::Win32::UI::Input::KeyboardAndMouse::{KEYBD_EVENT_FLAGS, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, VK_RCONTROL, keybd_event};
    let ctrl = |up: bool| unsafe {
        let up = if up { KEYEVENTF_KEYUP } else { KEYBD_EVENT_FLAGS(0) };
        keybd_event(VK_RCONTROL.0 as u8, 0, KEYEVENTF_EXTENDEDKEY | up, 0);
    };
    let tw = spawn_window();
    let win = format!("0x{:X}", tw.hwnd);
    let e = Engine::start(Config { log_actions: false, confirm_words: vec![], allow_own_windows: true, ..Config::default() }).unwrap();
    let edit = id_of(&e.read_window(win.clone(), None, false).unwrap(), "Document");
    let text = "the quick brown fox jumps over the lazy dog, then naps";

    // Ctrl goes down partway through: typing waits for it, and every letter still arrives.
    let t0 = std::time::Instant::now();
    let (e2, w2, id2) = (e.clone(), win.clone(), edit.clone());
    // Real keys: background typing sends no key presses, so a held key rightly doesn't pause it.
    let typing = std::thread::spawn(move || e2.type_text(w2, by_id(&id2), text.into(), false, true));
    std::thread::sleep(Duration::from_millis(800));
    ctrl(false);
    std::thread::sleep(Duration::from_millis(1500));
    let finished_while_held = typing.is_finished();
    ctrl(true);
    typing.join().unwrap().unwrap();
    assert!(!finished_while_held, "typing must wait for Ctrl ({:?})", t0.elapsed());
    std::thread::sleep(Duration::from_millis(200));
    let o = e.read_window(win.clone(), None, false).unwrap();
    assert!(o.contains(&format!("value=\"{text}\"")), "{o}");

    // An interrupt ends a long wait and the steps after it, until resume.
    let before = CLICKS.load(Ordering::SeqCst);
    let c = e.control();
    let c2 = c.clone();
    let bg = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(400));
        c2.interrupt();
    });
    let t0 = std::time::Instant::now();
    let out = e.run_steps(&json!({ "steps": [
        { "tool": "wait_for", "args": { "window": win, "condition": "text", "text": "never", "timeout_ms": 20000 } },
        { "tool": "press", "args": { "window": win, "name": "Press me" } }
    ]}));
    bg.join().unwrap();
    assert!(out.is_error && out.text.contains("Interrupted"), "{}", out.text);
    assert!(t0.elapsed() < Duration::from_secs(3), "{:?}", t0.elapsed());
    let press = json!({ "steps": [{ "tool": "press", "args": { "window": win, "name": "Press me" } }] });
    assert!(e.run_steps(&press).is_error);
    assert_eq!(CLICKS.load(Ordering::SeqCst), before);

    // A pause holds the next step back; dropping it lets the step run.
    c.resume();
    let pause = c.pause();
    let e2 = e.clone();
    let run = std::thread::spawn(move || e2.run_steps(&press));
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(CLICKS.load(Ordering::SeqCst), before, "paused steps must not run");
    drop(pause);
    assert!(!run.join().unwrap().is_error);
    assert_eq!(CLICKS.load(Ordering::SeqCst), before + 1);

    e.close_window(win).unwrap();
}

#[test]
#[ignore = "drives the real desktop; run with --ignored"]
fn background_typing_leaves_the_front_window_alone() {
    let front = || unsafe { GetForegroundWindow().0 as isize };
    let a = spawn_window();
    let win = format!("0x{:X}", a.hwnd);
    let b = spawn_window(); // opens in front of the first
    let b_win = format!("0x{:X}", b.hwnd);
    let e = Engine::start(Config { log_actions: false, confirm_words: vec![], allow_own_windows: true, ..Config::default() }).unwrap();
    e.focus_window(b_win.clone()).unwrap();
    let edit = id_of(&e.read_window(win.clone(), None, false).unwrap(), "Document");

    // Two calls, the second without naming the control: both land, in order, at the cursor.
    let out = e.type_text(win.clone(), by_id(&edit), "one\nবাংলা 😀".into(), false, false).unwrap();
    assert!(out.contains("in the background"), "{out}");
    let out = e.type_text(win.clone(), Target::default(), " two".into(), false, false).unwrap();
    assert!(out.contains("in the background"), "{out}");
    assert_eq!(front(), b.hwnd, "the front window must stay in front");
    let o = e.read_window(win.clone(), None, false).unwrap();
    assert!(o.contains("value=\"one\\nবাংলা 😀 two\""), "{o}");

    // Keys after it go to that same control, though it never had focus.
    e.press_keys(win.clone(), "backspace".into(), 4).unwrap();
    assert_eq!(front(), a.hwnd);
    std::thread::sleep(Duration::from_millis(150));
    let o = e.read_window(win.clone(), None, false).unwrap();
    assert!(o.contains("value=\"one\\nবাংলা 😀\""), "{o}");

    // real_keys always uses the front window.
    e.focus_window(b_win.clone()).unwrap();
    let edit = id_of(&o, "Document");
    let out = e.type_text(win.clone(), by_id(&edit), "x".into(), false, true).unwrap();
    assert!(!out.contains("background"), "{out}");
    assert_eq!(front(), a.hwnd);

    e.close_window(win).unwrap();
    e.close_window(b_win).unwrap();
}
