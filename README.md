# winpilot

Let AI agents see and control Windows apps. winpilot is a small, fast MCP server written in Rust
that reads windows through Windows UI Automation (the accessibility layer screen readers use)
and acts on them: pressing buttons and menus by name, and typing.

![Claude Code, on the left, asks winpilot to sketch a sunset; on the right, mountains, a sun, a house and a tree appear stroke by stroke on the AutoDraw canvas in Chrome](docs/demo.gif)

*Claude Code sketching on AutoDraw through winpilot's `draw` tool. The real run took about a minute; this GIF is sped up 2-10x.*

> **Warning:** winpilot controls your computer. An agent using it can click, type and press
> buttons in any app you haven't blocked. Watch what it does, and use it at your own risk.

## Status

Early preview. Windows 10/11, x64. The MCP server (Phase 1 of [PLAN.md](PLAN.md)) works; the
desktop app (Phase 2) works with typed and spoken tasks.

## Tools

| Tool | What it does |
|---|---|
| `list_windows` | Open windows, front-most first: handle, process, title, position |
| `read_window` | A window's controls as an indented text outline, each with an id like `e12`; says what's off screen (`offscreen=true` lists it) |
| `press` | Press a button, menu item, checkbox, tab, list item or link, by id or name; if it opens a dialog that waits for an answer, says which window opened |
| `type_text` | Type into a window or a specific field, in the background where the app allows; or replace a field's value directly |
| `press_keys` | Keys and shortcuts: `enter`, `ctrl+s`, `alt+f4`, `ctrl+a delete`, arrows, F-keys |
| `read_text` | The text shown in a window, read by Windows' built-in OCR, as phrases with ids like `t3`; for custom-drawn apps whose controls can't be read; works on covered windows |
| `click` | Real mouse click on a control, on text found by OCR (`text`, or a `t` id), or on x,y from a screenshot; right and double clicks |
| `drag` | Real mouse drag from a control or point to another, also into another window (move a calendar event, a file, a slider) |
| `draw` | Strokes with the real mouse on a canvas: point lists, or circles, ellipses, arcs and smooth curves; up to 200 strokes in one call (sketches, diagrams, a signature) |
| `scroll` | Scroll a list, page or document by steps, or jump `to` top, bottom, a percentage, or a control (`view`); says when nothing moved |
| `open_app` | Open an app by Start-menu name (`Calculator`, `Microsoft Edge`) or program (`notepad.exe`) |
| `close_window` | Close a window like its X button (the app may ask to save) |
| `focus_window` | Bring a window to the front |
| `clipboard` | Read the clipboard (text, picture size, copied files), or write text, files or a picture to paste; content apps mark private isn't read |
| `screenshot` | JPEG of one window, even when covered; shrunk to save tokens; apps that ignore display scaling are scaled to fill the image; `save_to` saves the full-size picture to a file |
| `wait_for` | Wait for a window to change (returns only what's new, with ids), a control to appear, disappear or become enabled, text to show up, or a window to open or close |
| `run_steps` | Up to 25 of the actions above (plus `wait`) in one call; stops at the first failure, decline or Esc twice |

Text first: agents read controls as text, which is fast, cheap in tokens and works with
text-only models. `press` uses UI Automation patterns and never moves your mouse unless a
control has no other way to be pressed.

**Background typing:** when an agent names a field in a window that isn't in front, winpilot tries to
put the text in without bringing the window up, then reads it back to check. This works for most
classic Windows text boxes and for empty one-line fields in other apps and Chromium browsers.
Everything else, including chat boxes and password fields, gets real key presses in the front window.
`background_typing = false` turns it off.

**Covered browser and Electron windows:** Chrome, Edge and Electron apps hide their web page from
UI Automation while the window is covered. winpilot brings such a window up for a moment without
taking the keyboard, reads it, and puts it back where it was. Chromium apps also grab the keyboard
when something on their page is pressed; winpilot hands it straight back to the window you were in.
`peek_covered = false` turns the peeking off.

## Safety

- **Esc twice** (quickly, on your real keyboard) stops typing in progress and blocks actions for 5 seconds.
- **Confirm popup:** pressing a control named Delete, Pay, Send or Submit (or a word starting
  with them), or typing into a password field, shows a Yes/No popup first. Default is No. This
  includes Space or Enter on such a control, Enter that would press a dialog's default button with
  such a name, and keys or a paste into a password field.
- **Only you can say Yes:** the popup takes Yes only from your own mouse click, or from Tab to Yes
  followed by Space or Enter. Clicks and keys sent by programs, including AI agents, are ignored.
  It also ignores Yes for a moment after it appears, so a click meant for something else can't
  land on it. No and closing the popup always work.
- **Other winpilot windows:** winpilot never lists or acts on its own popups or other winpilot
  programs, so one agent can't answer another agent's popup or change your settings.
- **Held keys:** typing and clicks wait while you hold Ctrl, Alt, Shift or Win, so they can't turn into
  shortcuts. After 20 seconds the action fails instead.
- **Markers:** before pressing, typing into or clicking a control, winpilot outlines it in orange
  on screen for 350 ms (a ring for clicks at a point), so you can see what it's about to use.
  The marker can't be clicked and is gone before the action runs. `marker_ms = 0` turns it off.
- **Block list:** apps listed in `blocked_apps` can't be read or controlled. Empty by default.
- **Action log:** every action is appended to `%LOCALAPPDATA%\winpilot\actions.log`.
- Windows running as administrator can't be controlled from a normal process.

What these don't cover:
- Esc twice is a 5-second pause. An agent can try again after it.
- Enter in a chat box can send a message without pressing a Send button, so there's no popup.
  Shortcut keys (such as Alt+D for a Delete button) aren't checked either.
- Programs that click or type for you, such as on-screen keyboards, voice control and some
  remote-desktop apps, can't answer Yes. Use your own mouse or keyboard.
- An agent that can run its own programs (for example through a shell tool) could edit the
  settings file or tamper with winpilot itself. No popup can stop that.

Settings live in `%APPDATA%\winpilot\config.toml`; see [config.example.toml](config.example.toml).

## Desktop app

`winpilot-gui` is a tray app with a small floating bar. Type a task and press Enter, or hold the
talk key (Right Ctrl by default), say the task and let go. An AI model plans the task and drives
the same actions as the MCP server, with the same safety rules. The log under the bar shows each
step. **Stop**, saying "stop", or Esc twice ends a task.

While a task runs, the bar shrinks to a small status bubble at the top of the screen with the current
step and a Stop button. It never takes the focus. Click it to get the bar back; the bar also returns
when the task ends. If you keep the bar closed and only use your voice, the bubble shows the result
for a few seconds. You can turn the bubble off in Settings.

You can talk while it works: hold the talk key, or type in the bar, to change or add to the running
task. Actions pause while you hold the key. Prefer speaking if the task is typing into another
window: where background typing isn't possible, winpilot brings that window to the front.

Tasks can build on each other: after "open Notepad and write a shopping list", just say "add milk".
The app remembers up to 8 recent tasks, in memory only, and sends them to the model along with the
new one. Press **New** to start fresh; it also starts fresh after 30 idle minutes, when you change
the model, or when you quit.

It works with any OpenAI-compatible API:

| Setting | Default | Notes |
|---|---|---|
| AI model base URL | `https://openrouter.ai/api/v1` | The model must support tool calling. |
| AI model | (none) | As your provider spells it. |
| Speech to text base URL | `https://api.groq.com/openai/v1` | Uses `/audio/transcriptions`. |
| Speech model | `whisper-large-v3-turbo` | Detects the language, English and Bangla included. |
| Hold to talk | `right ctrl` | Also `right alt`, `f1`-`f24`, `scroll lock`, `pause`. |

Open **Settings** from the bar or the tray icon. Settings are saved to `%APPDATA%\winpilot\gui.toml`.
API keys go in Windows Credential Manager (`winpilot:llm-api-key`, `winpilot:stt-api-key`), never
in a file. For portable setups, the `WINPILOT_LLM_API_KEY` and `WINPILOT_STT_API_KEY` environment
variables take priority. The app logs to `%LOCALAPPDATA%\winpilot\gui.log`. It never logs keys.

Holding the talk key together with another key (a shortcut such as Ctrl+C) or tapping it briefly
doesn't record anything.

## Tests

```powershell
cargo test --workspace                                        # unit tests
cargo test -p winpilot-core -- --ignored --test-threads=1     # desktop tests
cargo test -p winpilot-mcp --test attacks -- --ignored --test-threads=1 --skip the_users   # safety attacks
```

The desktop tests open their own throwaway window and drive it with every action. They use the
real keyboard and mouse for about 10 seconds, so don't type while they run.

The safety attack tests drive real winpilot servers the way a hostile agent would. They try to
answer the confirm popup, reach a blocked app, skip the popup and fake Esc twice; every attack must
fail. The two `the_users_own_yes_works_*` tests check by hand that your own Yes still works, by
mouse and by keyboard.

## Download

Get `winpilot-mcp-<version>-windows-x64.zip` from [Releases](https://github.com/S-M-Sohel1/winpilot/releases),
unzip it to a folder that stays put, and register `winpilot-mcp.exe` as in [Use with Claude Code](#use-with-claude-code)
or [Use with opencode](#use-with-opencode). The exe isn't code-signed; if Windows blocks it, right-click the zip,
choose Properties, tick Unblock, and unzip again. The desktop app isn't in a release yet; build it from source.

## Build

Needs Rust (MSVC toolchain) and Visual Studio Build Tools with the C++ tools and a Windows SDK.

```powershell
cargo build --release -p winpilot-mcp
cargo build --release -p winpilot-gui
```

The server is `target\release\winpilot-mcp.exe` and the app is `target\release\winpilot-gui.exe`. Copy it somewhere stable before registering it,
so rebuilding doesn't fight a running copy.

## Use with Claude Code

```powershell
claude mcp add --scope user winpilot -- "C:\path\to\winpilot-mcp.exe"
```

## Use with opencode

In `~/.config/opencode/opencode.json`:

```json
{
  "mcp": {
    "winpilot": { "type": "local", "command": ["C:\\path\\to\\winpilot-mcp.exe"], "enabled": true }
  }
}
```

## Other MCP clients

winpilot is a standard MCP server over stdio, so other MCP clients should work too; so far it's tested with
Claude Code and opencode. Register it with the full path to `winpilot-mcp.exe`. For Codex CLI, in `~/.codex/config.toml`:

```toml
[mcp_servers.winpilot]
command = 'C:\path\to\winpilot-mcp.exe'
```

`screenshot` returns an image. With a client or model that can't read images from tool results, use
`read_window` and `read_text`, which return text.

## License

MIT, see [LICENSE](LICENSE).

The desktop app is built with [Slint](https://slint.dev), used under the
[Slint Royalty-free Desktop, Mobile, and Web Applications License](https://slint.dev/terms-and-conditions#royalty-free),
not MIT. The app's About window shows the "Made with Slint" badge that license asks for.
