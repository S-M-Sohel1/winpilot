//! winpilot-gui: a tray app with a small floating bar. Type a task, or hold the hotkey and say it;
//! an AI model plans it and winpilot's actions carry it out.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod agent;
mod hotkey;
mod inbox;
mod memory;
mod secrets;
mod settings;
mod ui;
mod views;
mod voice;

use anyhow::Result;
use settings::Settings;
use slint::ComponentHandle;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use ui::{AboutWindow, Bar, Bubble, SettingsWindow};
use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN};
use windows::core::w;
use winpilot_core::{Config, Engine};

const LOG_LINES: usize = 7;
/// Shorter holds are treated as an accidental tap.
const MIN_HOLD_MS: u64 = 350;

/// A key from the environment (for tests and portable setups), else Credential Manager.
fn api_key(env: &str, key: secrets::Key) -> Option<String> {
    std::env::var(env).ok().filter(|v| !v.is_empty()).or_else(|| secrets::get(key))
}

fn init_logging() {
    let dir = std::env::var_os("LOCALAPPDATA").map(|p| std::path::PathBuf::from(p).join("winpilot"));
    let file = dir.and_then(|d| {
        std::fs::create_dir_all(&d).ok()?;
        std::fs::OpenOptions::new().create(true).append(true).open(d.join("gui.log")).ok()
    });
    let builder = tracing_subscriber::fmt().with_ansi(false).with_env_filter(
        tracing_subscriber::EnvFilter::try_from_env("WINPILOT_LOG").unwrap_or_else(|_| "info".into()),
    );
    match file {
        Some(f) => builder.with_writer(Mutex::new(f)).init(),
        None => builder.with_writer(std::io::stderr).init(),
    }
}

/// A 32x32 tray icon drawn in code: a blue disc with a white dot.
fn tray_icon_image() -> tray_icon::Icon {
    let n = 32u32;
    let mut rgba = Vec::with_capacity((n * n * 4) as usize);
    for y in 0..n {
        for x in 0..n {
            let (dx, dy) = (x as f32 - 15.5, y as f32 - 15.5);
            let d = (dx * dx + dy * dy).sqrt();
            let px = if d < 5.0 {
                [255, 255, 255, 255]
            } else if d < 15.0 {
                [40, 120, 230, 255]
            } else {
                [0, 0, 0, 0]
            };
            rgba.extend_from_slice(&px);
        }
    }
    tray_icon::Icon::from_rgba(rgba, n, n).expect("valid icon")
}

fn fill_settings(win: &SettingsWindow, s: &Settings) {
    win.set_llm_url(s.llm_base_url.clone().into());
    win.set_llm_model(s.llm_model.clone().into());
    win.set_llm_key("".into());
    win.set_llm_key_saved(secrets::get(secrets::Key::Llm).is_some());
    win.set_vision(s.vision);
    win.set_bubble(s.bubble);
    win.set_stt_url(s.stt_base_url.clone().into());
    win.set_stt_model(s.stt_model.clone().into());
    win.set_stt_key("".into());
    win.set_stt_key_saved(secrets::get(secrets::Key::Stt).is_some());
    win.set_hotkey(s.hotkey.clone().into());
    win.set_max_steps(s.max_steps.to_string().into());
    win.set_message("".into());
}

fn main() -> Result<()> {
    // One copy at a time.
    let _single = unsafe { CreateMutexW(None, true, w!("winpilot-gui-single-instance")) }?;
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        return Ok(());
    }
    init_logging();

    let settings = Arc::new(Mutex::new(Settings::load()));
    let (config, warning) = Config::load();
    if let Some(w) = warning {
        tracing::warn!("{w}");
    }
    let engine = Engine::start(config)?;
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;

    let bar = Bar::new()?;
    let bubble = Bubble::new()?;
    let views = views::Views::new(&bar, &bubble, settings.clone());
    let settings_win = SettingsWindow::new()?;
    let about_win = AboutWindow::new()?;
    about_win.set_version(env!("CARGO_PKG_VERSION").into());
    {
        let weak = about_win.as_weak();
        about_win.on_close_window(move || {
            if let Some(w) = weak.upgrade() {
                let _ = w.hide();
            }
        });
    }
    let cancel = Arc::new(AtomicBool::new(false));
    let log = Arc::new(Mutex::new(Vec::<String>::new()));
    let memory = Arc::new(Mutex::new(memory::Memory::default()));
    let inbox = Arc::new(inbox::Inbox::new(engine.control()));

    // Run a task.
    {
        let weak = bar.as_weak();
        let (settings, cancel, log, engine, memory) = (settings.clone(), cancel.clone(), log.clone(), engine.clone(), memory.clone());
        let inbox = inbox.clone();
        let views = views.clone();
        let handle = rt.handle().clone();
        bar.on_run(move |task| {
            let task = task.trim().to_string();
            if task.is_empty() {
                return;
            }
            let Some(bar) = weak.upgrade() else { return };
            bar.set_task("".into());
            if bar.get_busy() {
                if inbox::means_stop(&task) {
                    bar.invoke_stop();
                } else {
                    tracing::info!(text = %task, "said while working");
                    bar.set_status(format!("Got it: {task}").into());
                    inbox.push(task);
                    views.task_running();
                }
                return;
            }
            inbox.take(); // clears an old interrupt
            let s = settings.lock().unwrap().clone();
            cancel.store(false, Ordering::Relaxed);
            log.lock().unwrap().clear();
            bar.set_busy(true);
            views.task_running();
            bar.set_log("".into());
            bar.set_status(format!("Working on: {task}").into());
            let agent = agent::Agent {
                base_url: s.llm_base_url,
                model: s.llm_model,
                api_key: api_key("WINPILOT_LLM_API_KEY", secrets::Key::Llm).unwrap_or_default(),
                vision: s.vision,
                max_steps: s.max_steps,
                engine: engine.clone(),
                cancel: cancel.clone(),
                memory: memory.clone(),
                inbox: inbox.clone(),
            };
            let (weak, log, inbox) = (weak.clone(), log.clone(), inbox.clone());
            handle.spawn(async move {
                tracing::info!(task = %task, "task started");
                agent
                    .run(&task, |event| {
                        let esc = matches!(event, agent::Event::Halted(_));
                        let (status, line, done) = match event {
                            agent::Event::Step(s) => (None, Some(s), false),
                            agent::Event::Done(a) => (Some(a), None, true),
                            agent::Event::Halted(s) => (Some(s), None, true),
                            agent::Event::Heard(t) => (Some(format!("Working on: {t}")), Some(format!("you: {t}")), false),
                            agent::Event::Failed(e) => (Some(format!("Couldn't finish: {e}")), None, true),
                        };
                        if let Some(l) = &line {
                            tracing::info!("step: {l}");
                        }
                        if let Some(s) = &status {
                            tracing::info!("result: {s}");
                        }
                        let text = {
                            let mut lines = log.lock().unwrap();
                            if let Some(l) = line {
                                lines.push(l);
                            }
                            let start = lines.len().saturating_sub(LOG_LINES);
                            lines[start..].join("\n")
                        };
                        let inbox = inbox.clone();
                        let _ = weak.upgrade_in_event_loop(move |bar| {
                            bar.set_log(text.into());
                            if let Some(s) = status {
                                bar.set_status(s.into());
                            }
                            if done {
                                bar.set_busy(false);
                                bar.set_follow_up(true);
                                // Said just as the task ended: that's the next task.
                                if let Some(next) = inbox.take().filter(|_| !esc) {
                                    bar.invoke_run(next.into());
                                }
                            }
                        });
                    })
                    .await;
            });
        });
    }
    {
        let (weak, log) = (bar.as_weak(), log.clone());
        bar.on_new_conversation(move || {
            memory.lock().unwrap().clear();
            log.lock().unwrap().clear();
            if let Some(bar) = weak.upgrade() {
                bar.set_follow_up(false);
                bar.set_log("".into());
                bar.set_status("Fresh start: earlier tasks are forgotten.".into());
            }
        });
    }
    {
        let cancel = cancel.clone();
        let weak = bar.as_weak();
        bar.on_stop(move || {
            cancel.store(true, Ordering::Relaxed);
            inbox.stop();
            if let Some(bar) = weak.upgrade() {
                bar.set_status("Stopping…".into());
            }
        });
    }
    {
        let weak = bar.as_weak();
        bar.on_drag(move |dx, dy| {
            if let Some(bar) = weak.upgrade() {
                let w = bar.window();
                let scale = w.scale_factor();
                let p = w.position();
                w.set_position(slint::PhysicalPosition::new(p.x + (dx * scale) as i32, p.y + (dy * scale) as i32));
            }
        });
    }
    {
        let (weak_s, settings) = (settings_win.as_weak(), settings.clone());
        bar.on_open_settings(move || {
            if let Some(win) = weak_s.upgrade() {
                fill_settings(&win, &settings.lock().unwrap());
                let _ = win.show();
            }
        });
    }
    {
        let (weak_s, settings) = (settings_win.as_weak(), settings.clone());
        settings_win.on_save(move || {
            let Some(win) = weak_s.upgrade() else { return };
            let mut s = settings.lock().unwrap();
            s.llm_base_url = win.get_llm_url().trim().to_string();
            s.llm_model = win.get_llm_model().trim().to_string();
            s.vision = win.get_vision();
            s.bubble = win.get_bubble();
            s.stt_base_url = win.get_stt_url().trim().to_string();
            s.stt_model = win.get_stt_model().trim().to_string();
            let hk = win.get_hotkey().trim().to_lowercase();
            let mut problems = Vec::new();
            match hotkey::parse(&hk) {
                Some(vk) => {
                    s.hotkey = hk.clone();
                    hotkey::set_key(vk);
                }
                None => problems.push(format!("unknown hotkey \"{hk}\" (try right ctrl, right alt, f8)")),
            }
            s.max_steps = win.get_max_steps().trim().parse().unwrap_or(s.max_steps).clamp(1, 200);
            if let Err(e) = s.save() {
                problems.push(format!("settings: {e}"));
            }
            for (key, value) in [(secrets::Key::Llm, win.get_llm_key()), (secrets::Key::Stt, win.get_stt_key())] {
                let v = value.trim();
                if !v.is_empty()
                    && let Err(e) = secrets::set(key, v)
                {
                    problems.push(format!("key: {e}"));
                }
            }
            fill_settings(&win, &s);
            if hotkey::parse(&hk).is_none() {
                win.set_hotkey(hk.into());
            }
            win.set_message(if problems.is_empty() { "Saved.".into() } else { problems.join("; ").into() });
        });
    }
    {
        let weak_s = settings_win.as_weak();
        settings_win.on_close_window(move || {
            if let Some(win) = weak_s.upgrade() {
                let _ = win.hide();
            }
        });
    }

    // Hold to talk: record while the key is down, then transcribe and run the words as a task.
    {
        let vk = hotkey::parse(&settings.lock().unwrap().hotkey).unwrap_or(0);
        let events = hotkey::start(vk);
        let recorder = voice::Recorder::new();
        let control = engine.control();
        let weak = bar.as_weak();
        let (settings, handle) = (settings.clone(), rt.handle().clone());
        std::thread::Builder::new().name("winpilot-voice".into()).spawn(move || {
            // Held from key down until the words are handed over; None when not recording.
            let mut recording = None;
            let set = |weak: &slint::Weak<Bar>, listening: bool, status: Option<String>| {
                let _ = weak.upgrade_in_event_loop(move |bar| {
                    bar.set_listening(listening);
                    if let Some(s) = status {
                        bar.set_status(s.into());
                    }
                });
            };
            for ev in events {
                match ev {
                    hotkey::HotkeyEvent::Down => match recorder.start() {
                        Ok(()) => {
                            recording = Some(control.pause());
                            set(&weak, true, None);
                        }
                        Err(e) => set(&weak, false, Some(format!("Couldn't listen: {e:#}"))),
                    },
                    hotkey::HotkeyEvent::Up { held_ms, chord } => {
                        let Some(pause) = recording.take() else { continue };
                        let clip = recorder.stop();
                        if chord || held_ms < MIN_HOLD_MS {
                            // A shortcut like ctrl+c, or a tap: not speech.
                            set(&weak, false, None);
                            continue;
                        }
                        let clip = match clip {
                            Ok(c) => c,
                            Err(e) => {
                                set(&weak, false, Some(format!("Couldn't record: {e:#}")));
                                continue;
                            }
                        };
                        tracing::info!(seconds = clip.seconds, "recorded");
                        set(&weak, false, Some("Transcribing…".into()));
                        let s = settings.lock().unwrap().clone();
                        let use_bubble = s.bubble;
                        let weak = weak.clone();
                        handle.spawn(async move {
                            let key = api_key("WINPILOT_STT_API_KEY", secrets::Key::Stt).unwrap_or_default();
                            let result = voice::transcribe(&s.stt_base_url, &s.stt_model, &key, clip).await;
                            let _ = weak.upgrade_in_event_loop(move |bar| {
                                match result {
                                    Ok(text) if text.trim().is_empty() => bar.set_status("Didn't catch that. Hold the key and speak.".into()),
                                    Ok(text) => {
                                        tracing::info!(text = %text, "heard");
                                        if !bar.get_busy() && !use_bubble {
                                            bar.invoke_show_bar();
                                        }
                                        bar.invoke_run(text.into());
                                    }
                                    Err(e) => bar.set_status(format!("Couldn't transcribe: {e:#}").into()),
                                }
                                drop(pause); // after the words are in, so no action slips between
                            });
                        });
                    }
                }
            }
        })?;
    }

    // Tray icon and menu.
    let menu = Menu::new();
    let show_item = MenuItem::new("Show bar", true, None);
    let settings_item = MenuItem::new("Settings…", true, None);
    let about_item = MenuItem::new("About", true, None);
    let quit_item = MenuItem::new("Quit winpilot", true, None);
    menu.append(&show_item)?;
    menu.append(&settings_item)?;
    menu.append(&about_item)?;
    menu.append(&PredefinedMenuItem::separator())?;
    menu.append(&quit_item)?;
    let _tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .with_tooltip("winpilot")
        .with_icon(tray_icon_image())
        .build()?;
    {
        let (show_id, settings_id, quit_id) = (show_item.id().clone(), settings_item.id().clone(), quit_item.id().clone());
        let about_id = about_item.id().clone();
        let (weak, weak_s, weak_a) = (bar.as_weak(), settings_win.as_weak(), about_win.as_weak());
        let settings = settings.clone();
        MenuEvent::set_event_handler(Some(Arc::new(move |e: MenuEvent| {
            let id = e.id;
            let (weak, weak_s, weak_a, settings) = (weak.clone(), weak_s.clone(), weak_a.clone(), settings.clone());
            let (show_id, settings_id, quit_id, about_id) =
                (show_id.clone(), settings_id.clone(), quit_id.clone(), about_id.clone());
            let _ = slint::invoke_from_event_loop(move || {
                if id == show_id {
                    if let Some(bar) = weak.upgrade() {
                        bar.invoke_show_bar();
                    }
                } else if id == settings_id {
                    if let Some(win) = weak_s.upgrade() {
                        fill_settings(&win, &settings.lock().unwrap());
                        let _ = win.show();
                    }
                } else if id == about_id {
                    if let Some(w) = weak_a.upgrade() {
                        let _ = w.show();
                    }
                } else if id == quit_id {
                    let _ = slint::quit_event_loop();
                }
            });
        })));
    }
    {
        let weak = bar.as_weak();
        TrayIconEvent::set_event_handler(Some(move |e: TrayIconEvent| {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = e {
                let _ = weak.upgrade_in_event_loop(|bar| bar.invoke_toggle_bar());
            }
        }));
    }

    // Top centre of the primary screen.
    views.prepare()?;
    bar.show()?;
    let screen_w = unsafe { GetSystemMetrics(SM_CXSCREEN) };
    let bar_w = bar.window().size().width as i32;
    bar.window().set_position(slint::PhysicalPosition::new(((screen_w - bar_w) / 2).max(0), 12));
    if api_key("WINPILOT_LLM_API_KEY", secrets::Key::Llm).is_none() {
        bar.set_status("Add an API key for your AI model in Settings to get started.".into());
    }

    if std::env::args().any(|a| a == "--about") {
        about_win.show()?;
    }

    tracing::info!("winpilot-gui started");
    slint::invoke_from_event_loop(hotkey::release_raw_input)?;
    slint::run_event_loop_until_quit()?;
    drop(rt);
    Ok(())
}
