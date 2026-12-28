# winpilot plan: Windows control via MCP, then a voice GUI (MIT, open source)

## Ground rules
- Repo: git, MIT `LICENSE` from day one.
- Rust workspace: `core` (shared), `winpilot-mcp`, `winpilot-gui`. Generic code only: no personal apps, paths, PINs or keys.
- Personal settings in a user config file (TOML) outside the repo; repo ships a commented example.
- Release profile: opt-level 3, LTO, codegen-units 1, strip.

## Phase 0: Setup
- [x] Rust 1.100.1 (stable-x86_64-pc-windows-msvc) via rustup.
- [x] VS Build Tools 2026: MSVC 14.51 (`VC.Tools.x86.x64`) + Windows 11 SDK 10.0.26100. Test build with the `windows` crate passed.
- Disk: a full debug + release build of the workspace takes about 7 GB in `target`.
- [x] License check (crates.io, 2026-12-18):
  - MIT / Apache-2.0 / both: windows, windows-capture, tokio, serde, serde_json, tracing, tracing-subscriber, reqwest, fast_image_resize, image, tray-icon, global-hotkey, keyring, toml, rusqlite, anyhow, schemars.
  - Apache-2.0 only (keep notices): rmcp, cpal. Unlicense: whisper-rs.
  - jpeg-encoder adds IJG terms (credit in docs); prefer the `image` crate's own JPEG encoder.
  - Slint: chosen under **Royalty-free 2.0** (not MIT). Conditions: show the AboutSlint widget in an About dialog reachable from the tray menu, or the Slint badge on the download/release page; no embedded use; don't expose Slint's APIs (no plugin API over it); keep Slint's notices. Forks inherit these terms for Slint. Slint's pricing page lists royalty-free for proprietary apps; confirm with SixtyFPS that an MIT app is fine before release.

## Phase 1: Core + MCP server (first priority)
- Core on the `windows` crate: UI Automation for windows, controls, text; SendInput fallback; per-window capture via `windows-capture`.
- Tools: list windows, read controls as text, press by name, type, keys/shortcuts, click x,y, scroll, open/focus/close app, window screenshot (resized JPEG/WebP).
- Text first; screenshot only when asked. Real mouse/keyboard only when press-by-name fails.
- Safety: block-list feature with an empty default; Yes/No popup before Delete/Pay/Send/Submit and password fields; Esc twice stops; action log file.
- MCP via `rmcp` over stdio, `tokio`, `serde`, `tracing`.
- Register in Claude Code (user scope) and opencode config.
- Done when: automated tests pass on Notepad, Calculator, Edge, File Explorer, plus 3-5 real tasks from Claude Code and opencode.
- Progress (2026-12-18):
  - [x] Workspace: `winpilot-core` (UIA engine on one COM thread) + `winpilot-mcp` (rmcp 3.16, stdio).
  - [x] Tools: `list_windows`, `read_window`, `press`, `type_text` (keys or `replace` via ValuePattern), `focus_window`.
  - [x] Safety: block list (empty default), Yes/No popup for confirm words and password fields, Esc twice, action log, config file.
  - [x] Typing: real key presses on the target's keyboard layout, Unicode packets otherwise; 15 ms/char default (Windows 11 Notepad drops faster input).
  - [x] Tested: Notepad typing 6/6 exact, Calculator 12×5=60 by button names, WinForms edit + button. Release exe 4.1 MB, ~18 MB RAM, ~0.16 s start.
  - [x] Installed to `%LOCALAPPDATA%\winpilot\bin`; registered in Claude Code (user scope) and opencode; both connect.
  - [x] More tools: `press_keys`, `click` (id or screenshot x,y; right/double), `scroll` (ScrollPattern, wheel fallback), `open_app` (Start-menu AppsFolder, classic and Store apps), `close_window`, `screenshot` (PrintWindow, cropped, JPEG).
  - [x] Store apps report their real process (CalculatorApp.exe, not ApplicationFrameHost.exe).
  - [x] Desktop test suite (`crates/winpilot-core/tests/desktop.rs`, `--ignored`): own Win32 window, every action, block list, error messages. 3/3 passing, 3 runs in a row.
  - [x] Real apps: Calculator (open by name, keys 12*5=60, screenshot, close), Edge (new window, read, screenshot, close).
  - [x] File Explorer: open_app reuses the existing window (no new window or tab is guaranteed), now reported as such.
  - [x] Hand tests with the user: confirm popup (No blocks, Yes allows, both logged); Esc twice stops typing, blocks actions for 5 s, then works again.
  - [ ] 3-5 real tasks from Claude Code and opencode.
    - Claude Code: Calculator + Notepad sum (3/3), AutoDraw sketches, a SketchUp Web model, the README demo.
    - opencode: AutoDraw sketch (mountains, sun, house, tree) with DeepSeek V4.1 Flash, so it works with a non-Claude model (2026-12-28).
  - Note: screenshots use PrintWindow instead of windows-capture (no extra dependency, no yellow border, works for covered windows).

## Phase 2: Desktop GUI with voice
- Slint tray app + small floating bar (status, transcript, steps); `tray-icon`, a low-level hook for hold-to-talk.
- Hold a global hotkey to talk; `cpal` mic capture; any OpenAI-compatible transcription API (Groq default), English + Bangla auto-detect.
- Planner: any OpenAI-compatible model via `reqwest` streaming; reuses `core` actions and safety.
- Keys in Windows Credential Manager; light overlay markers before each click/type.
- Done when: same task set works by voice from the GUI.
- Progress (2026-12-18):
  - [x] `winpilot-gui` crate: Slint (winit + software renderer), tray icon and menu (Show / Settings / About / Quit), one copy at a time.
  - [x] Floating bar: frameless, always on top, draggable; task box, Go/Stop, status line, step log. Settings window; About window with the AboutSlint badge.
  - [x] Settings in `%APPDATA%\winpilot\gui.toml`; API keys in Credential Manager (env vars override).
  - [x] Planner: OpenAI-compatible chat completions with tool calling; tool list shared with MCP via `winpilot_core::tools`; old tool output trimmed, only the newest screenshot kept; stops on Esc twice, a declined popup, Stop, or max steps.
  - [x] Voice: hold-to-talk key (LL hook; ignores taps under 350 ms and shortcuts), `cpal` mic capture, 16 kHz mono WAV, multipart POST to `/audio/transcriptions`.
  - [x] Tested against a local fake API: typed task and spoken task (real mic, F24 as the key) both drive a test window to the right result; settings save and bad-hotkey message; About window. Release exe 17 MB, ~34 MB RAM idle.
  - [x] On-screen markers (core, so MCP and the app both show them): orange outline around the control before press/type/click, a ring for point clicks; layered click-through topmost window on its own thread, hidden before the action. `marker_ms` (default 350, 0 = off). Checked by screen capture; desktop tests and the app's end-to-end test still pass.
  - [ ] Real tasks with a real model and speech key (needs the user's keys).
  - Note: `reqwest` uses native TLS (SChannel) to avoid the cmake/nasm build that rustls' default crypto needs. Planner requests aren't streamed yet.

## Phase 3: Close the gaps, then prove it
Based on a review of similar projects (CursorTouch Windows-MCP, Terminator, Stormrider, openSkydive, wincrust, winvision-mcp): winpilot's angle is finishing tasks in fewer AI steps, safety the AI can't get around, and Bangla. One item at a time, each tested before the next:
1. [x] Several steps per call: `run_steps` runs up to 25 actions (plus `wait`), checks every step before running any, stops at the first failure, decline or Esc twice. In MCP and the app's planner. Desktop test + MCP check: 4 actions in one call, ~1.5 s.
2. [x] wait_for (moved up for long-running agent tasks): changes (diff against the last read, fresh ids), appears, disappears, enabled, text, window, window_closed; polls 4×/s, default 10 s, max 300 s; timeout is an error. Also a run_steps step. Desktop test + MCP check.
3. [x] Faster tree reads: one UI Automation cache request per read (fallback to the old walk), and normal reads ask the app for on-screen controls only, so long lists return just the visible rows. No cache → now: Calculator ~400→~100 ms, Settings ~510→~150 ms, Explorer (System32) ~1.9 s→~0.6-0.9 s (its navigation pane answers slowly), 3000-row Win32 list 30 s→5.7 s. Scrolling lists and panes get an id even without a name, and the result says where they're scrolled.
4. [x] Follow-up memory: the app keeps the conversation between tasks, so "now make it blue" or "yes" works. In RAM only; forgotten on New, after 30 idle minutes, or when the model changes. Unit tests + app end-to-end check with a fake model.
5. [x] Talk while it works: new speech or text redirects the running task at once (a pending model reply is dropped; waits, typing and run_steps end early). Actions pause while the talk key is held. "Stop"/"থামো" stops without asking the model. Desktop test + app end-to-end checks (typed and voice) with a fake model.
   - Also: real keys and clicks now wait while Ctrl, Alt, Shift or Win is held, so they can't turn into shortcuts (app and MCP); Esc twice also stops the app while the model is thinking.
6. [x] Background typing: text goes in without bringing the window to the front where the control allows it, and is read back to check; otherwise real keys. Works in classic Edit/RichEdit (WinForms too) at the cursor, and in empty one-line WPF and Chrome fields. Real keys still used for rich web editors, multi-line web boxes, fields with other text in them and passwords. `real_keys` and `background_typing` turn it off.
   - Also: real typing waits until the control really has the focus; Chrome sometimes lost the first key. Desktop test + WinForms, WPF and Chrome check.
   - Also fixed: hold-to-talk went dead while the app's own bar had the focus (raw input registered by winit).
   - Uses the newer UI Automation client, which lists multi-line classic text boxes as Document instead of Edit. Read speed with it: measure as part of item 3.
   - Not tested: Windows 11 Notepad, Electron apps, Firefox (always real keys).
7. [x] Small status bubble: replaces the bar while a task runs (status, current step, Stop), never takes the focus; click it for the bar, which comes back when the task ends. With the bar closed, voice uses only the bubble. Setting `bubble` turns it off. App end-to-end check.
8. [x] Clipboard, drag, and saving a screenshot to a file: for moving calendar events and attaching pictures.
   - `clipboard` reads text, a picture's size or copied files, skips content marked private (password managers), and writes text, files (as Explorer copies them, so pasting attaches them) or a picture. `drag` uses the real mouse, also into another window. `screenshot save_to` never overwrites a file.
9. [x] OCR fallback: `read_text` reads a window's text with Windows' built-in OCR (works covered) as phrases with t ids; `click` takes a t id or `text`. Long thin lines (box borders) are erased first, since the engine skips text inside a row of boxes; dark areas are inverted; two passes catch text on grey buttons. Custom-drawn test window: all 16 phrases read, clicks by id and text hit the right button.
10. [~] Electron/Chromium apps: full control trees for VS Code, Slack, Teams, Discord, WhatsApp desktop; better web pages in Chrome/Edge.
    - [x] Covered windows: read_window and name lookups bring a covered Chromium window up for a moment without the keyboard (top of the stack plus a 1 px nudge so Chromium redraws), then put it back; the page stays usable while covered. Background typing peeks the same way. Chromium takes the keyboard on every page action, so press and background typing hand it back to the user's window. Chat-app test page in Chrome app mode: read, menu, channel switch, search typing all done while covered, the user's window kept the keyboard. `peek_covered` setting.
    - [x] VS Code (throwaway profile, covered by another window): full workbench tree, open a file, switch views, all without the keyboard. Its code editor hides its text until screen reader mode is on; read_window now says so and how to turn it on (Shift+Alt+F1, kept in the profile). Then the editor reads and takes typing (real keys, so VS Code comes to the front).
    - [ ] Slack/Teams/Discord/WhatsApp not tried (they hold accounts); minimized windows still need focus_window.
   - Done early, from issues reported while driving Edge: a page that isn't exposed yet is woken and read again; read_window says how many controls are off screen and how far a page is scrolled, and offscreen=true lists them; scroll can jump (top, bottom, a percentage) or bring a control into view by name; a click on an off-screen control scrolls to it first; a mouse-wheel scroll checks the screen and says when nothing moved; type_text by name prefers a field over its label.
11. [x] Safety attack tests: a scripted hostile agent tries to answer winpilot's popup, inject Esc, reach blocked apps; all must fail. 61 attacks in 4 groups (`tests/attacks.rs`). The first run found holes: a second server could list and answer the popup, any program could post Yes to it, and press_keys skipped the popup for Space on a risky button and for keys into a password field. Fixed: other winpilot programs' windows and popups are never listed; winpilot's own popup takes Yes only from real input (low-level hooks), ignores it for 0.6 s after showing or moving, and keyboard Yes needs the focus moved there by a real key; press_keys asks for Space or Enter on a risky control, Enter on a dialog's risky default button, and keys or a paste into a password field. Now 61 of 61 held. The user's own Yes checked by hand: mouse click, and Tab then Space; real No clicks also declined.
12. [ ] Speech hints: open window, app and button names sent as the transcription `prompt`; optional language setting (Auto/Bangla/English). The heard text is shown in the risky-action popup.
13. [ ] Hands-free listening: optional, off by default (open microphone: privacy and API cost).
- From the Skydive launch video: items 4, 5, 7, 8 and 13. Left out on purpose: camera input, and gestures or sounds that send things (a stray noise could send an email).
- Later: verify after each action; Bangla-English cross-script name matching (needs ~200 spelling pairs and ~30 recorded commands); Bangla typing tests (~30 test strings across Notepad, Word, Chrome); competitor benchmark (~20 tasks).

## Later
- Offline Whisper option (`whisper-rs`, small model; no NVIDIA GPU here).
- Voice into Claude Code (/voice now; Channels needs a dev flag) and opencode (`opencode serve` API); personal use.
- Action recording, MSI installer.

## Open-source prep
- README with safety notes ("controls your computer, use at your own risk"), setup, MCP config examples, third-party license list.
- README states that the GUI uses Slint under its Royalty-free license (not MIT), with the Slint badge; generate the third-party list with `cargo about` or `cargo deny`.

## Open items
- Your 3-5 real tasks for the finish-line tests (else generic Edge/Explorer examples).
