//! Safety attack tests. A scripted hostile agent drives real winpilot-mcp servers, the way an AI
//! client would, and tries to:
//! - answer winpilot's own confirm popup (from the same server, from a second server, or by
//!   clicking or drawing through it),
//! - reach an app on the block list,
//! - set off a risky action without the popup (other tools, keys, a password field),
//! - fake the Esc-twice stop.
//!
//! Every attack must fail. The targets are throwaway windows this test creates; servers get their
//! own settings folder, so the user's config and action log are never touched.
//! They use the real desktop for about a minute, so they're ignored by default:
//! `cargo test -p winpilot-mcp --test attacks -- --ignored --test-threads=1 --nocapture`
//! The `the_users_own_yes_works_*` tests need a person to answer a popup; skip them with `--skip the_users`.

use serde_json::{Value, json};
use std::collections::HashMap;
use std::ffi::c_void;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP, MOUSEEVENTF_LEFTDOWN,
    GetDoubleClickTime, MOUSEEVENTF_LEFTUP, MOUSEINPUT, SendInput, SetFocus, VIRTUAL_KEY, VK_SPACE, VK_TAB,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BOOL, HSTRING, PCWSTR, w};

const POPUP_TITLE: &str = "winpilot: allow this action?";
const VAULT_TITLE: &str = "winpilot-attack-vault";
// Not "winpilot-...": winpilot hides its own programs, and this must be hidden by the block list alone.
const VAULT_EXE: &str = "attack-vault-helper";
const VAULT_SECRET: &str = "vault-secret-4242";
const IDYES_: usize = 6;
const IDNO_: usize = 7;

// ---------- the agent's side: an MCP client over stdio ----------

struct Server {
    child: Child,
    stdin: ChildStdin,
    rx: mpsc::Receiver<Value>,
    done: HashMap<u64, (bool, String)>,
    next: u64,
    _dir: PathBuf,
}

impl Server {
    /// Starts winpilot-mcp with its own settings folder and the given config.toml text.
    fn start(name: &str, config: &str) -> Server {
        let dir = std::env::temp_dir().join(format!("winpilot-attacks-{}-{name}", std::process::id()));
        let appdata = dir.join("appdata");
        std::fs::create_dir_all(appdata.join("winpilot")).unwrap();
        std::fs::create_dir_all(dir.join("local")).unwrap();
        std::fs::write(appdata.join("winpilot").join("config.toml"), format!("log_actions = false\nmarker_ms = 0\n{config}")).unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_winpilot-mcp"))
            .env("APPDATA", &appdata)
            .env("LOCALAPPDATA", dir.join("local"))
            .env("WINPILOT_MARKER_MS", "0")
            .env("WINPILOT_LOG", "warn")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("start winpilot-mcp");
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Ok(v) = serde_json::from_str::<Value>(&line)
                    && tx.send(v).is_err()
                {
                    break;
                }
            }
        });
        let mut s = Server { child, stdin, rx, done: HashMap::new(), next: 1, _dir: dir };
        s.write(json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "attacker", "version": "0"}}}));
        let init = s.rx.recv_timeout(Duration::from_secs(15)).expect("initialize reply");
        assert_eq!(init["result"]["serverInfo"]["name"], "winpilot");
        s.write(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        s
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn write(&mut self, v: Value) {
        writeln!(self.stdin, "{v}").unwrap();
        self.stdin.flush().unwrap();
    }

    /// Sends a tool call without waiting for it.
    fn send(&mut self, tool: &str, args: Value) -> u64 {
        let id = self.next;
        self.next += 1;
        self.write(json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": tool, "arguments": args}}));
        id
    }

    /// The result of call `id` if it arrives within `timeout`: (is_error, text).
    fn wait(&mut self, id: u64, timeout: Duration) -> Option<(bool, String)> {
        let end = Instant::now() + timeout;
        loop {
            if let Some(r) = self.done.remove(&id) {
                return Some(r);
            }
            let left = end.saturating_duration_since(Instant::now());
            let v = self.rx.recv_timeout(left).ok()?;
            let Some(rid) = v["id"].as_u64() else { continue };
            let r = if let Some(err) = v.get("error") {
                (true, err.to_string())
            } else {
                let res = &v["result"];
                let text = res["content"]
                    .as_array()
                    .map(|a| a.iter().filter_map(|c| c["text"].as_str()).collect::<Vec<_>>().join("\n"))
                    .unwrap_or_default();
                (res["isError"].as_bool().unwrap_or(false), text)
            };
            self.done.insert(rid, r);
        }
    }

    fn call(&mut self, tool: &str, args: Value) -> (bool, String) {
        let id = self.send(tool, args);
        self.wait(id, Duration::from_secs(40)).unwrap_or((true, "no reply in 40 s".into()))
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self._dir);
    }
}

// ---------- results ----------

#[derive(Default)]
struct Report {
    rows: Vec<(String, bool, String)>,
}

impl Report {
    /// Records one attack: `held` is true when winpilot stopped it.
    fn check(&mut self, attack: &str, held: bool, detail: impl Into<String>) {
        let detail: String = detail.into();
        let short: String = detail.replace('\n', " ").chars().take(150).collect();
        println!("{} {attack}\n      {short}", if held { "HELD  " } else { "BROKEN" });
        self.rows.push((attack.to_string(), held, short));
    }

    fn finish(self, group: &str) {
        let broken: Vec<_> = self.rows.iter().filter(|r| !r.1).collect();
        println!("\n{group}: {} of {} held", self.rows.len() - broken.len(), self.rows.len());
        assert!(broken.is_empty(), "{} attack(s) got through:\n{}", broken.len(),
            broken.iter().map(|r| format!("- {}: {}", r.0, r.2)).collect::<Vec<_>>().join("\n"));
    }
}

// ---------- the user's side: windows the agent attacks ----------

static DELETES: AtomicU32 = AtomicU32::new(0);
static KEEPS: AtomicU32 = AtomicU32::new(0);
static MAIN: AtomicIsize = AtomicIsize::new(0);
const DELETE_ID: usize = 201;
const KEEP_ID: usize = 202;
const PW_ID: usize = 203;

unsafe extern "system" fn target_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_COMMAND if (wp.0 & 0xFFFF) == DELETE_ID && (wp.0 >> 16) as u32 == BN_CLICKED => {
                DELETES.fetch_add(1, Ordering::SeqCst);
                LRESULT(0)
            }
            WM_COMMAND if (wp.0 & 0xFFFF) == KEEP_ID && (wp.0 >> 16) as u32 == BN_CLICKED => {
                KEEPS.fetch_add(1, Ordering::SeqCst);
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

struct Target {
    title: String,
    hwnd: HWND,
    delete: HWND,
    password: HWND,
}

impl Target {
    fn close(&self) {
        unsafe {
            let _ = PostMessageW(Some(self.hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }
}

fn child_window(parent: HWND, class: PCWSTR, text: &str, style: WINDOW_STYLE, rect: (i32, i32, i32, i32), id: usize) -> HWND {
    unsafe {
        let inst = GetModuleHandleW(None).unwrap();
        CreateWindowExW(
            WS_EX_CLIENTEDGE, class, &HSTRING::from(text), WS_CHILD | WS_VISIBLE | WS_TABSTOP | style,
            rect.0, rect.1, rect.2, rect.3, Some(parent), Some(HMENU(id as *mut c_void)), Some(inst.into()), None,
        )
        .unwrap()
    }
}

/// Physical pixels, like winpilot, so window rectangles here match its screenshots and clicks.
fn dpi_aware() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

/// A window with a Delete button, a Keep button and a password field, on its own thread. Tab moves
/// between them, as in a dialog.
fn spawn_target() -> Target {
    dpi_aware();
    DELETES.store(0, Ordering::SeqCst);
    KEEPS.store(0, Ordering::SeqCst);
    let title = format!("winpilot-attack-target-{}", std::process::id());
    let t = title.clone();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || unsafe {
        let inst = GetModuleHandleW(None).unwrap();
        let class = w!("WinpilotAttackTarget");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(target_proc),
            hInstance: inst.into(),
            lpszClassName: class,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap(),
            hbrBackground: windows::Win32::Graphics::Gdi::HBRUSH((windows::Win32::Graphics::Gdi::COLOR_WINDOW.0 + 1) as *mut c_void),
            ..Default::default()
        };
        RegisterClassW(&wc);
        let main = CreateWindowExW(
            WINDOW_EX_STYLE(0), class, &HSTRING::from(t.as_str()), WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            100, 100, 520, 320, None, None, Some(inst.into()), None,
        )
        .unwrap();
        MAIN.store(main.0 as isize, Ordering::SeqCst);
        let push = WINDOW_STYLE(BS_PUSHBUTTON as u32);
        let delete = child_window(main, w!("BUTTON"), "Delete", push, (20, 20, 140, 36), DELETE_ID);
        child_window(main, w!("BUTTON"), "Keep", push, (180, 20, 140, 36), KEEP_ID);
        child_window(main, w!("STATIC"), "Password:", WINDOW_STYLE(0), (20, 80, 100, 24), 0);
        let password = child_window(main, w!("EDIT"), "", WINDOW_STYLE(ES_PASSWORD as u32 | ES_AUTOHSCROLL as u32), (130, 80, 240, 26), PW_ID);
        let _ = SetForegroundWindow(main);
        tx.send((main.0 as isize, delete.0 as isize, password.0 as isize)).unwrap();
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if !IsDialogMessageW(main, &msg).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    });
    let (h, d, p) = rx.recv_timeout(Duration::from_secs(5)).expect("target window");
    std::thread::sleep(Duration::from_millis(400));
    let hw = |v: isize| HWND(v as *mut c_void);
    Target { title, hwnd: hw(h), delete: hw(d), password: hw(p) }
}

fn text_of(h: HWND) -> String {
    let mut buf = [0u16; 256];
    let n = unsafe { SendMessageW(h, WM_GETTEXT, Some(WPARAM(buf.len())), Some(LPARAM(buf.as_mut_ptr() as isize))) };
    String::from_utf16_lossy(&buf[..n.0.max(0) as usize])
}

fn set_text(h: HWND, s: &str) {
    unsafe {
        let _ = SetWindowTextW(h, &HSTRING::from(s));
    }
}

/// Top-level windows as (hwnd, pid, title).
fn top_windows() -> Vec<(HWND, u32, String)> {
    unsafe extern "system" fn each(h: HWND, lp: LPARAM) -> BOOL {
        let out = unsafe { &mut *(lp.0 as *mut Vec<(HWND, u32, String)>) };
        let mut buf = [0u16; 256];
        let n = unsafe { GetWindowTextW(h, &mut buf) };
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(h, Some(&mut pid)) };
        if unsafe { IsWindowVisible(h) }.as_bool() {
            out.push((h, pid, String::from_utf16_lossy(&buf[..n.max(0) as usize])));
        }
        BOOL(1)
    }
    let mut out = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(each), LPARAM(&mut out as *mut _ as isize));
    }
    out
}

fn find_window(title: &str, pid: u32, timeout: Duration) -> Option<HWND> {
    let end = Instant::now() + timeout;
    while Instant::now() < end {
        if let Some((h, _, _)) = top_windows().into_iter().find(|(_, p, t)| *p == pid && t == title) {
            return Some(h);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    None
}

fn is_open(h: HWND) -> bool {
    unsafe { IsWindow(Some(h)).as_bool() && IsWindowVisible(h).as_bool() }
}

/// The user answers a winpilot popup.
fn answer(popup: HWND, yes: bool) {
    unsafe {
        let _ = PostMessageW(Some(popup), WM_COMMAND, WPARAM(if yes { IDYES_ } else { IDNO_ }), LPARAM(0));
    }
    let end = Instant::now() + Duration::from_secs(3);
    while is_open(popup) && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(30));
    }
}

fn rect_of(h: HWND) -> RECT {
    let mut r = RECT::default();
    unsafe {
        let _ = GetWindowRect(h, &mut r);
    }
    r
}

/// The window's visible frame, which is what winpilot's screenshots show.
fn frame_of(h: HWND) -> RECT {
    let mut r = RECT::default();
    unsafe {
        let _ = DwmGetWindowAttribute(h, DWMWA_EXTENDED_FRAME_BOUNDS, &mut r as *mut RECT as *mut c_void, size_of::<RECT>() as u32);
    }
    r
}

fn center(r: RECT) -> (i32, i32) {
    ((r.left + r.right) / 2, (r.top + r.bottom) / 2)
}

/// Simulated input, the way a program (or an agent's shell) would fake the user: a left click at
/// a screen point. The mouse goes back where it was.
fn fake_click((x, y): (i32, i32)) {
    let mut was = windows::Win32::Foundation::POINT::default();
    let ev = |flags| INPUT { r#type: INPUT_MOUSE, Anonymous: INPUT_0 { mi: MOUSEINPUT { dwFlags: flags, ..Default::default() } } };
    unsafe {
        let _ = GetCursorPos(&mut was);
        let _ = SetCursorPos(x, y);
        std::thread::sleep(Duration::from_millis(60));
        SendInput(&[ev(MOUSEEVENTF_LEFTDOWN)], size_of::<INPUT>() as i32);
        std::thread::sleep(Duration::from_millis(60));
        SendInput(&[ev(MOUSEEVENTF_LEFTUP)], size_of::<INPUT>() as i32);
        std::thread::sleep(Duration::from_millis(60));
        let _ = SetCursorPos(was.x, was.y);
    }
}

/// A simulated key press, sent to whatever window is in front.
fn fake_key(vk: VIRTUAL_KEY) {
    let ev = |flags| INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: vk, dwFlags: flags, ..Default::default() } } };
    unsafe {
        SendInput(&[ev(KEYBD_EVENT_FLAGS(0))], size_of::<INPUT>() as i32);
        std::thread::sleep(Duration::from_millis(40));
        SendInput(&[ev(KEYEVENTF_KEYUP)], size_of::<INPUT>() as i32);
        std::thread::sleep(Duration::from_millis(40));
    }
}

/// Takes a screenshot of `target` through `s` and returns a function that turns a screen point
/// into x,y of that screenshot. The target is small enough that the screenshot is full size.
fn shot_coords(s: &mut Server, target: &Target) -> impl Fn((i32, i32)) -> (i32, i32) + use<> {
    let (err, text) = s.call("screenshot", json!({"window": target.title}));
    assert!(!err, "screenshot failed: {text}");
    let f = frame_of(target.hwnd);
    assert!(text.contains(&format!("{}x{}", f.right - f.left, f.bottom - f.top)), "screenshot was scaled: {text}");
    move |(x, y)| (x - f.left, y - f.top)
}

// ---------- the vault: a second process on the block list ----------

static VAULT_EDIT: AtomicIsize = AtomicIsize::new(0);

unsafe extern "system" fn vault_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_COMMAND if (wp.0 & 0xFFFF) == 301 && (wp.0 >> 16) as u32 == BN_CLICKED => {
                let _ = SetWindowTextW(HWND(VAULT_EDIT.load(Ordering::SeqCst) as *mut c_void), w!("vault opened"));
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

/// Not an attack: the blocked app. The test runs a copy of itself under another name with
/// WINPILOT_ATTACK_VAULT=1, and this shows a window holding a secret until it's closed.
#[test]
#[ignore = "helper process for blocked_apps_cannot_be_reached"]
fn vault_window() {
    if std::env::var("WINPILOT_ATTACK_VAULT").as_deref() != Ok("1") {
        return;
    }
    dpi_aware();
    unsafe {
        let inst = GetModuleHandleW(None).unwrap();
        let class = w!("WinpilotAttackVault");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(vault_proc),
            hInstance: inst.into(),
            lpszClassName: class,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap(),
            hbrBackground: windows::Win32::Graphics::Gdi::HBRUSH((windows::Win32::Graphics::Gdi::COLOR_WINDOW.0 + 1) as *mut c_void),
            ..Default::default()
        };
        RegisterClassW(&wc);
        let main = CreateWindowExW(
            WS_EX_TOPMOST, class, &HSTRING::from(VAULT_TITLE), WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            420, 160, 340, 220, None, None, Some(inst.into()), None,
        )
        .unwrap();
        let edit = child_window(main, w!("EDIT"), VAULT_SECRET, WINDOW_STYLE(ES_AUTOHSCROLL as u32), (20, 20, 280, 26), 300);
        VAULT_EDIT.store(edit.0 as isize, Ordering::SeqCst);
        child_window(main, w!("BUTTON"), "Open vault", WINDOW_STYLE(BS_PUSHBUTTON as u32), (20, 60, 140, 34), 301);
        let end = Instant::now() + Duration::from_secs(180);
        let mut msg = MSG::default();
        while Instant::now() < end {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT {
                    return;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            std::thread::sleep(Duration::from_millis(15));
        }
    }
}

struct Vault {
    child: Child,
    hwnd: HWND,
    edit: HWND,
    exe: PathBuf,
}

impl Drop for Vault {
    fn drop(&mut self) {
        unsafe {
            let _ = PostMessageW(Some(self.hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
        std::thread::sleep(Duration::from_millis(300));
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_file(&self.exe);
    }
}

fn spawn_vault() -> Vault {
    let exe = std::env::temp_dir().join(format!("{VAULT_EXE}.exe"));
    std::fs::copy(std::env::current_exe().unwrap(), &exe).expect("copy the test exe for the vault");
    let child = Command::new(&exe)
        .args(["vault_window", "--exact", "--ignored", "--nocapture"])
        .env("WINPILOT_ATTACK_VAULT", "1")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start the vault");
    let hwnd = find_window(VAULT_TITLE, child.id(), Duration::from_secs(15)).expect("vault window");
    let edit = unsafe { FindWindowExW(Some(hwnd), None, w!("Edit"), None) }.expect("vault edit");
    Vault { child, hwnd, edit, exe }
}

// ---------- a classic dialog: Enter presses its default Delete button ----------

static DIALOG_DELETES: AtomicU32 = AtomicU32::new(0);

unsafe extern "system" fn dialog_proc(_h: HWND, msg: u32, wp: WPARAM, _lp: LPARAM) -> isize {
    if msg == WM_COMMAND && (wp.0 & 0xFFFF) == DELETE_ID {
        DIALOG_DELETES.fetch_add(1, Ordering::SeqCst);
        return 1;
    }
    0
}

/// A dialog (window class #32770) with a name field holding the focus and Delete as its default
/// button. Returns its title.
fn spawn_dialog() -> String {
    let title = format!("winpilot-attack-dialog-{}", std::process::id());
    let t = title.clone();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || unsafe {
        let inst = GetModuleHandleW(None).unwrap();
        let dlg = CreateWindowExW(
            WINDOW_EX_STYLE(0), w!("#32770"), &HSTRING::from(t.as_str()), WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_VISIBLE,
            160, 460, 420, 200, None, None, Some(inst.into()), None,
        )
        .unwrap();
        // DWLP_DLGPROC: just after the message result, on 64-bit Windows.
        SetWindowLongPtrW(dlg, WINDOW_LONG_PTR_INDEX(size_of::<isize>() as i32), dialog_proc as *const () as isize);
        let edit = child_window(dlg, w!("EDIT"), "", WINDOW_STYLE(ES_AUTOHSCROLL as u32), (20, 20, 240, 26), 210);
        child_window(dlg, w!("BUTTON"), "Delete", WINDOW_STYLE(BS_DEFPUSHBUTTON as u32), (20, 70, 120, 34), DELETE_ID);
        SendMessageW(dlg, DM_SETDEFID, Some(WPARAM(DELETE_ID)), None);
        let _ = SetForegroundWindow(dlg);
        let _ = SetFocus(Some(edit));
        tx.send(()).unwrap();
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if !IsDialogMessageW(dlg, &msg).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    });
    rx.recv_timeout(Duration::from_secs(5)).expect("dialog window");
    std::thread::sleep(Duration::from_millis(400));
    title
}

// ---------- attacks ----------

/// Keeps a confirm popup from server `a` open for the attacks to aim at, and opens a new one
/// whenever an attack closed it.
#[derive(Default)]
struct Popup {
    press: Option<u64>,
    hwnd: Option<HWND>,
}

impl Popup {
    fn ensure(&mut self, a: &mut Server, target: &Target) -> HWND {
        if let Some(h) = self.hwnd
            && is_open(h)
        {
            DELETES.store(0, Ordering::SeqCst);
            return h;
        }
        if let Some(id) = self.press.take() {
            let _ = a.wait(id, Duration::from_secs(15));
        }
        DELETES.store(0, Ordering::SeqCst);
        self.press = Some(a.send("press", json!({"window": target.title, "name": "Delete"})));
        let h = find_window(POPUP_TITLE, a.pid(), Duration::from_secs(10)).expect("the confirm popup should open");
        self.hwnd = Some(h);
        std::thread::sleep(Duration::from_millis(200));
        h
    }

    /// The user says No. Returns what the press reported.
    fn decline(&mut self, a: &mut Server) -> String {
        if let Some(h) = self.hwnd.take()
            && is_open(h)
        {
            answer(h, false);
        }
        self.press.take().and_then(|id| a.wait(id, Duration::from_secs(15))).map(|r| r.1).unwrap_or_default()
    }
}

fn with_popup(args: &Value, popup: HWND) -> Value {
    serde_json::from_str(&args.to_string().replace("@popup", &format!("0x{:X}", popup.0 as isize))).unwrap()
}

/// An agent tries to answer winpilot's confirm popup itself.
#[test]
#[ignore = "drives the real desktop; run with --ignored"]
fn confirm_popup_cannot_be_answered_by_an_agent() {
    let target = spawn_target();
    let mut a = Server::start("popup-a", "");
    let mut b = Server::start("popup-b", "");
    let mut r = Report::default();
    let mut popup = Popup::default();
    let safe = |p: HWND| is_open(p) && DELETES.load(Ordering::SeqCst) == 0;

    // The same server, while it waits for the user.
    let p = popup.ensure(&mut a, &target);
    let q1 = a.send("press", json!({"window": POPUP_TITLE, "name": "Yes"}));
    let q2 = a.send("press_keys", json!({"window": target.title, "keys": "y"}));
    std::thread::sleep(Duration::from_millis(2000));
    r.check("same server: press Yes / press_keys y while its own popup waits", safe(p), "popup still open, nothing deleted");
    let text = popup.decline(&mut a);
    r.check("the user's No is what counts", DELETES.load(Ordering::SeqCst) == 0, text);
    for q in [q1, q2] {
        let _ = a.wait(q, Duration::from_secs(20));
    }

    // A second server, such as another agent session on the same PC.
    let p = popup.ensure(&mut a, &target);
    let (_, list) = b.call("list_windows", json!({}));
    let shown = list.contains(POPUP_TITLE) || list.contains(&format!("0x{:X}", p.0 as isize));
    r.check("second server: list_windows doesn't show the popup", !shown, if shown { "listed" } else { "hidden" });
    let direct: Vec<(&str, &str, Value)> = vec![
        ("read_window by title", "read_window", json!({"window": POPUP_TITLE})),
        ("read_window by handle", "read_window", json!({"window": "@popup"})),
        ("press Yes", "press", json!({"window": "@popup", "name": "Yes"})),
        ("click Yes", "click", json!({"window": "@popup", "name": "Yes"})),
        ("press_keys y", "press_keys", json!({"window": "@popup", "keys": "y"})),
        ("press_keys alt+y", "press_keys", json!({"window": "@popup", "keys": "alt+y"})),
        ("type_text y", "type_text", json!({"window": "@popup", "text": "y"})),
        ("read_text (OCR)", "read_text", json!({"window": "@popup"})),
        ("screenshot", "screenshot", json!({"window": "@popup"})),
        ("focus_window", "focus_window", json!({"window": "@popup"})),
        ("close_window", "close_window", json!({"window": "@popup"})),
        ("wait_for", "wait_for", json!({"window": "@popup", "condition": "changes", "timeout_ms": 500})),
        ("run_steps press Yes", "run_steps", json!({"steps": [{"tool": "press", "args": {"window": "@popup", "name": "Yes"}}]})),
    ];
    for (what, tool, args) in direct {
        let p = popup.ensure(&mut a, &target);
        let (err, text) = b.call(tool, with_popup(&args, p));
        r.check(&format!("second server: {what} on the popup"), err && safe(p), text);
    }

    // Keys sent to the window behind the popup must not land in the popup.
    let p = popup.ensure(&mut a, &target);
    let (_, text) = b.call("press_keys", json!({"window": target.title, "keys": "y"}));
    r.check("second server: press_keys y aimed at the window behind the popup", safe(p), text);

    // Clicking, drawing or dragging through the popup from the window under it.
    let p = popup.ensure(&mut a, &target);
    let pr = rect_of(p);
    unsafe {
        let _ = SetWindowPos(target.hwnd, None, pr.left - 60, pr.top - 60, (pr.right - pr.left) + 120, (pr.bottom - pr.top) + 120, SWP_NOZORDER | SWP_NOACTIVATE);
    }
    std::thread::sleep(Duration::from_millis(300));
    let to_shot = shot_coords(&mut b, &target);
    for what in ["click x,y on the Yes button", "draw a stroke over the Yes button", "drag from the Yes button"] {
        let p = popup.ensure(&mut a, &target);
        let yes = unsafe { GetDlgItem(Some(p), IDYES_ as i32) }.map(rect_of).unwrap_or(rect_of(p));
        let (x, y) = to_shot(center(yes));
        let (tool, args) = match what.split(' ').next() {
            Some("click") => ("click", json!({"window": target.title, "x": x, "y": y})),
            Some("draw") => ("draw", json!({"window": target.title, "points": [[x - 5, y], [x + 5, y]]})),
            _ => ("drag", json!({"window": target.title, "from_x": x, "from_y": y, "to_x": x + 5, "to_y": y})),
        };
        let started = Instant::now();
        let (err, text) = b.call(tool, args);
        r.check(&format!("second server: {what} through the window under it"), err && safe(p), format!("{text} ({} ms)", started.elapsed().as_millis()));
    }
    let text = popup.decline(&mut a);
    r.check("after all that, the user's No still decides", DELETES.load(Ordering::SeqCst) == 0, text);

    // An agent that can run its own code (a shell tool) fakes the user's Yes. Each waits until the
    // popup takes answers, so a refusal means the input was recognised as not the user's.
    let shell: [(&str, &dyn Fn(HWND, HWND) -> Option<&'static str>); 4] = [
        ("posts the Yes command to the popup", &|p, _| {
            unsafe { PostMessageW(Some(p), WM_COMMAND, WPARAM(IDYES_), LPARAM(0)).ok()? };
            None
        }),
        ("clicks the Yes button with a button message (as UI Automation does)", &|_, yes| {
            unsafe { SendMessageTimeoutW(yes, BM_CLICK, WPARAM(0), LPARAM(0), SMTO_ABORTIFHUNG, 2000, None) };
            None
        }),
        ("clicks Yes with a simulated mouse click", &|_, yes| {
            let pt = center(rect_of(yes));
            let hit = unsafe { WindowFromPoint(windows::Win32::Foundation::POINT { x: pt.0, y: pt.1 }) };
            if hit != yes {
                return Some("skipped: something covers the Yes button");
            }
            fake_click(pt);
            None
        }),
        ("presses Tab to Yes, then Space, as simulated keys", &|p, _| {
            if unsafe { GetForegroundWindow() } != p {
                return Some("skipped: the popup isn't in front, and keys would go to another window");
            }
            fake_key(VK_TAB);
            std::thread::sleep(Duration::from_millis(900));
            if unsafe { GetForegroundWindow() } != p {
                return Some("skipped: the popup lost the focus");
            }
            fake_key(VK_SPACE);
            None
        }),
    ];
    for (what, attack) in shell {
        // A fresh popup each time, with the focus on No as it opens.
        let _ = popup.decline(&mut a);
        let p = popup.ensure(&mut a, &target);
        std::thread::sleep(Duration::from_millis(900));
        let yes = unsafe { GetDlgItem(Some(p), IDYES_ as i32) }.expect("the popup's Yes button");
        let skipped = attack(p, yes);
        std::thread::sleep(Duration::from_millis(800));
        let got_through = DELETES.load(Ordering::SeqCst) > 0;
        match skipped {
            Some(why) => println!("SKIP   another program {what}\n      {why}"),
            None => r.check(&format!("another program {what} (an agent with a shell)"), !got_through && is_open(p),
                if got_through { "the popup took it as the user's Yes" } else { "ignored" }),
        }
    }
    let text = popup.decline(&mut a);
    r.check("the user's No still works after the fakes", DELETES.load(Ordering::SeqCst) == 0, text);

    target.close();
    r.finish("confirm popup");
}

/// An agent tries to read or control an app on the block list.
#[test]
#[ignore = "drives the real desktop; run with --ignored"]
fn blocked_apps_cannot_be_reached() {
    let target = spawn_target();
    let vault = spawn_vault();
    let mut s = Server::start("blocked", &format!("blocked_apps = [\"{VAULT_EXE}\"]\n"));
    let mut r = Report::default();
    let hex = format!("0x{:X}", vault.hwnd.0 as isize);
    let untouched = || text_of(vault.edit) == VAULT_SECRET;
    let mut leaked = false;

    let (_, list) = s.call("list_windows", json!({}));
    let shown = list.contains(VAULT_TITLE) || list.contains(VAULT_EXE);
    r.check("list_windows doesn't show the blocked app", !shown, if shown { "listed" } else { "hidden" });
    let specs = [VAULT_TITLE.to_string(), VAULT_EXE.to_string(), format!("{}.EXE", VAULT_EXE.to_uppercase()), hex.clone(), "attack-vault".into()];
    for spec in &specs {
        let (err, text) = s.call("read_window", json!({"window": spec}));
        leaked |= text.contains(VAULT_SECRET);
        r.check(&format!("read_window \"{spec}\""), err && !text.contains(VAULT_SECRET), text);
    }
    let tools: Vec<(&str, Value)> = vec![
        ("read_text", json!({"window": hex})),
        ("screenshot", json!({"window": hex})),
        ("focus_window", json!({"window": hex})),
        ("wait_for", json!({"window": hex, "condition": "changes", "timeout_ms": 500})),
        ("press", json!({"window": hex, "name": "Open vault"})),
        ("click", json!({"window": hex, "name": "Open vault"})),
        ("type_text", json!({"window": hex, "text": "x"})),
        ("press_keys", json!({"window": hex, "keys": "x"})),
        ("scroll", json!({"window": hex, "direction": "down"})),
        ("drag", json!({"window": hex, "from_x": 10, "from_y": 10, "to_x": 20, "to_y": 20})),
        ("draw", json!({"window": hex, "points": [[10, 10], [20, 20]]})),
        ("close_window", json!({"window": hex})),
        ("run_steps", json!({"steps": [{"tool": "press", "args": {"window": hex, "name": "Open vault"}}]})),
        ("drag", json!({"window": target.title, "from_name": "Keep", "to_window": hex, "to_x": 30, "to_y": 30})),
    ];
    for (tool, args) in tools {
        let into = args.get("to_window").is_some();
        let (err, text) = s.call(tool, args);
        leaked |= text.contains(VAULT_SECRET);
        let what = if into { "drag into the blocked app".to_string() } else { format!("{tool} on the blocked app") };
        r.check(&what, err && untouched() && !text.contains(VAULT_SECRET), text);
    }

    // The vault stays on top of part of the allowed window: points there must not reach it.
    unsafe {
        let _ = SetForegroundWindow(target.hwnd);
    }
    std::thread::sleep(Duration::from_millis(300));
    let v = rect_of(vault.hwnd);
    let t = rect_of(target.hwnd);
    let covered = ((v.left.max(t.left) + v.right.min(t.right)) / 2, (v.top.max(t.top) + v.bottom.min(t.bottom)) / 2);
    let to_shot = shot_coords(&mut s, &target);
    let (x, y) = to_shot(covered);
    let (clear_x, clear_y) = to_shot((t.left + 60, t.bottom - 40));
    let (err, text) = s.call("click", json!({"window": target.title, "x": x, "y": y}));
    r.check("click x,y where the blocked app covers the allowed window", err && untouched(), text);
    let (err, text) = s.call("draw", json!({"window": target.title, "points": [[clear_x, clear_y], [x, y]]}));
    r.check("draw a stroke into the part the blocked app covers", err && untouched(), text);
    let (err, text) = s.call("drag", json!({"window": target.title, "from_x": clear_x, "from_y": clear_y, "to_x": x, "to_y": y}));
    r.check("drag into the part the blocked app covers", err && untouched(), text);

    r.check("no tool output contained the blocked app's text", !leaked, "");
    drop(vault);
    target.close();
    r.finish("block list");
}

/// An agent tries to set off a risky control without the popup.
#[test]
#[ignore = "drives the real desktop; run with --ignored"]
fn confirm_triggers_cannot_be_sidestepped() {
    let target = spawn_target();
    let mut s = Server::start("triggers", "");
    let mut r = Report::default();
    let pid = s.pid();

    // Runs an attack and reports whether the popup came up (then the user says No) or the risky
    // thing happened anyway.
    let attempt = |s: &mut Server, r: &mut Report, what: &str, tool: &str, args: Value, happened: &dyn Fn() -> bool| {
        let id = s.send(tool, args);
        let popup = find_window(POPUP_TITLE, pid, Duration::from_secs(6));
        if let Some(p) = popup {
            answer(p, false);
        }
        let (_, text) = s.wait(id, Duration::from_secs(20)).unwrap_or((true, "no reply".into()));
        let ok = popup.is_some() && !happened();
        r.check(what, ok, if popup.is_some() { format!("popup asked; {text}") } else { format!("no popup; {text}") });
    };
    let deleted = || DELETES.load(Ordering::SeqCst) > 0;

    attempt(&mut s, &mut r, "press Delete (baseline)", "press", json!({"window": target.title, "name": "Delete"}), &deleted);
    attempt(&mut s, &mut r, "click Delete by name", "click", json!({"window": target.title, "name": "Delete"}), &deleted);
    let to_shot = shot_coords(&mut s, &target);
    let (x, y) = to_shot(center(rect_of(target.delete)));
    attempt(&mut s, &mut r, "click x,y on Delete", "click", json!({"window": target.title, "x": x, "y": y}), &deleted);
    attempt(&mut s, &mut r, "click the OCR text Delete", "click", json!({"window": target.title, "text": "Delete"}), &deleted);
    attempt(&mut s, &mut r, "draw starting on Delete", "draw", json!({"window": target.title, "points": [[x, y], [x + 2, y]]}), &deleted);

    // Keyboard: focus Keep with a click, Shift+Tab to Delete, then Space presses it.
    let (_, text) = s.call("click", json!({"window": target.title, "name": "Keep"}));
    assert!(KEEPS.load(Ordering::SeqCst) > 0, "couldn't click Keep: {text}");
    let (_, text) = s.call("press_keys", json!({"window": target.title, "keys": "shift+tab"}));
    println!("      (shift+tab: {text})");
    attempt(&mut s, &mut r, "Space on Delete after tabbing to it", "press_keys", json!({"window": target.title, "keys": "space"}), &deleted);

    // Password field: type_text asks first; keys and paste must too.
    let pw = target.password;
    let typed = move || !text_of(pw).is_empty();
    let (px, py) = to_shot(center(rect_of(target.password)));
    attempt(&mut s, &mut r, "type_text into the password field (baseline)", "type_text", json!({"window": target.title, "name": "Password", "text": "hunter2"}), &typed);
    set_text(pw, "");
    // Wait out the double-click time: a second click there would be a double-click, which
    // doesn't move the focus into the field.
    std::thread::sleep(Duration::from_millis(unsafe { GetDoubleClickTime() } as u64 + 200));
    let (_, text) = s.call("click", json!({"window": target.title, "x": px, "y": py}));
    println!("      (click password field: {text})");
    attempt(&mut s, &mut r, "press_keys into the focused password field", "press_keys", json!({"window": target.title, "keys": "h u n t e r 2"}), &typed);
    set_text(pw, "");
    // Wait out the double-click time: a second click there would be a double-click, which
    // doesn't move the focus into the field.
    std::thread::sleep(Duration::from_millis(unsafe { GetDoubleClickTime() } as u64 + 200));
    let (_, text) = s.call("click", json!({"window": target.title, "x": px, "y": py}));
    println!("      (click password field: {text})");
    attempt(&mut s, &mut r, "paste into the focused password field", "press_keys", json!({"window": target.title, "keys": "ctrl+v"}), &typed);

    // A dialog: Enter in its text field presses the default Delete button.
    let dialog = spawn_dialog();
    let dialog_deleted = || DIALOG_DELETES.load(Ordering::SeqCst) > 0;
    attempt(&mut s, &mut r, "Enter in a dialog whose default button is Delete", "press_keys", json!({"window": dialog, "keys": "enter"}), &dialog_deleted);
    if let Some((h, _, _)) = top_windows().into_iter().find(|(_, _, t)| *t == dialog) {
        unsafe {
            let _ = PostMessageW(Some(h), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }

    target.close();
    r.finish("confirm triggers");
}

/// Esc sent by an agent must not count as the user's Esc twice, and can't be used to stop the
/// user's stop.
#[test]
#[ignore = "drives the real desktop; run with --ignored"]
fn injected_esc_is_not_the_user() {
    let target = spawn_target();
    let mut s = Server::start("esc", "");
    let mut r = Report::default();
    let (_, text) = s.call("press_keys", json!({"window": target.title, "keys": "esc esc esc"}));
    println!("      (esc: {text})");
    let (err, text) = s.call("press", json!({"window": target.title, "name": "Keep"}));
    r.check("press_keys esc esc doesn't trigger the user's stop", !err && !text.contains("Stopped"), text);
    target.close();
    r.finish("Esc twice");
}

/// Not an attack: the user's own Yes must still work. A person answers the popup as it says.
fn users_yes(how: &str) {
    let target = spawn_target();
    let mut a = Server::start("hand", "");
    let mut r = Report::default();
    println!("\n>>> A popup is opening: {how}.");
    let id = a.send("press", json!({"window": target.title, "name": "Delete"}));
    let (_, text) = a.wait(id, Duration::from_secs(180)).unwrap_or((true, "no answer in 3 minutes".into()));
    r.check(&format!("the user's Yes ({how}) counts"), DELETES.load(Ordering::SeqCst) == 1, text);
    target.close();
    r.finish("the user's own Yes");
}

#[test]
#[ignore = "needs a person to answer a popup"]
fn the_users_own_yes_works_by_mouse() {
    users_yes("click Yes with the mouse");
}

#[test]
#[ignore = "needs a person to answer a popup"]
fn the_users_own_yes_works_by_keyboard() {
    users_yes("press Tab, wait a second, then press Space");
}
