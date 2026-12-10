use tauri::menu::{
    CheckMenuItem, CheckMenuItemBuilder, MenuBuilder, MenuItem, MenuItemBuilder,
    PredefinedMenuItem, Submenu, SubmenuBuilder,
};
use tauri::tray::TrayIconBuilder;
use tauri::{Emitter, Manager};

use crate::tts::VoiceInfo;
use crate::AppState;

/// Current ElevenLabs premade voices (available on every account) that read
/// long-form text well with Eleven v4 Turbo. The first entry is the default.
const DEFAULT_VOICES: &[(&str, &str)] = &[
    (crate::tts::DEFAULT_VOICE_ID, "George"),
    ("Xb7hH8MSUJpSbSDYk0k2", "Alice"),
    ("XrExE9yKIg1WjnnlVkGX", "Matilda"),
    ("nPczCjzI2devNBz1zQrb", "Brian"),
    ("cjVigY5qzO86Huf0OWal", "Eric"),
];

pub struct TrayState {
    pub api_key_item: MenuItem<tauri::Wry>,
    pub status_item: MenuItem<tauri::Wry>,
    pub duck_item: CheckMenuItem<tauri::Wry>,
    pub media_item: CheckMenuItem<tauri::Wry>,
    #[allow(dead_code)]
    pub voice_submenu: Submenu<tauri::Wry>,
    pub speed_items: Vec<(f64, CheckMenuItem<tauri::Wry>)>,
}

/// Menu label for a read-aloud speed: 1.0 → "1×", 1.25 → "1.25×".
fn speed_label(speed: f64) -> String {
    format!("{speed}×")
}

/// Returns the tray status-line label for the current overlay activity.
/// `kind` is one of "recording" | "reading" | anything else (treated as idle).
pub fn activity_label(kind: &str) -> String {
    match kind {
        "recording" => "🔴  Recording…".to_string(),
        "reading" => "🔵  Reading aloud…".to_string(),
        _ => "⚪  Idle".to_string(),
    }
}

/// Returns the tray label for the API key item.
/// "Clear API Key: abc12345••••••"  when a key is set
/// "Set up API Key"                 when no key is configured
pub fn api_key_label(key: &str) -> String {
    if key.is_empty() {
        "Set up API Key".to_string()
    } else {
        let prefix: String = key.chars().take(8).collect();
        format!("Clear API Key: {prefix}••••••")
    }
}

pub fn setup_tray(app: &tauri::App) -> tauri::Result<()> {
    let key = app.state::<AppState>().api_key.lock().unwrap().clone();
    let selected_voice = app
        .state::<AppState>()
        .selected_voice_id
        .lock()
        .unwrap()
        .clone();

    let api_key_item = MenuItemBuilder::with_id("api_key", api_key_label(&key)).build(app)?;

    // Non-clickable status line that reflects the overlay's current activity.
    let status_item = MenuItemBuilder::with_id("status", activity_label("idle"))
        .enabled(false)
        .build(app)?;

    let start_scribe_item = MenuItemBuilder::with_id("start_scribe", "Start Recording")
        .accelerator("CmdOrCtrl+Shift+Space")
        .build(app)?;
    let start_readaloud_item = MenuItemBuilder::with_id("start_readaloud", "Read Clipboard Aloud")
        .accelerator("Alt+Shift+Space")
        .build(app)?;

    // Build voice submenu with defaults
    let voice_submenu = build_voice_submenu(app, &selected_voice)?;

    let selected_speed = *app.state::<AppState>().readaloud_speed.lock().unwrap();
    let mut speed_builder = SubmenuBuilder::with_id(app, "speed_menu", "Read Aloud Speed");
    let mut speed_items = Vec::new();
    for speed in crate::tts::READALOUD_SPEEDS {
        let item = CheckMenuItemBuilder::with_id(format!("speed_{speed}"), speed_label(speed))
            .checked(speed == selected_speed)
            .build(app)?;
        speed_builder = speed_builder.item(&item);
        speed_items.push((speed, item));
    }
    let speed_submenu = speed_builder.build()?;

    let duck_item = CheckMenuItemBuilder::with_id("duck_volume", "Duck volume while recording")
        .checked(true)
        .build(app)?;

    let media_item = CheckMenuItemBuilder::with_id("stop_media", "Pause media while recording")
        .checked(false)
        .build(app)?;

    let history_item = MenuItemBuilder::with_id("history", "History").build(app)?;
    let recordings_item =
        MenuItemBuilder::with_id("recordings", "Open Recordings Folder").build(app)?;

    let sep1 = PredefinedMenuItem::separator(app)?;
    let sep2 = PredefinedMenuItem::separator(app)?;
    let sep3 = PredefinedMenuItem::separator(app)?;
    let sep4 = PredefinedMenuItem::separator(app)?;
    let reset_item = MenuItemBuilder::with_id("reset", "Reset / Recover").build(app)?;
    let quit = MenuItemBuilder::with_id("quit", "Quit Wolfbud").build(app)?;

    let status_sep = PredefinedMenuItem::separator(app)?;
    let sep0 = PredefinedMenuItem::separator(app)?;
    let menu = MenuBuilder::new(app)
        .items(&[
            &status_item,
            &status_sep,
            &start_scribe_item,
            &start_readaloud_item,
            &sep0,
            &api_key_item,
            &sep1,
            &history_item,
            &recordings_item,
            &sep2,
            &voice_submenu,
            &speed_submenu,
            &sep3,
            &duck_item,
            &media_item,
            &sep4,
            &reset_item,
            &quit,
        ])
        .build()?;

    app.manage(TrayState {
        api_key_item: api_key_item.clone(),
        status_item: status_item.clone(),
        duck_item: duck_item.clone(),
        media_item: media_item.clone(),
        voice_submenu: voice_submenu.clone(),
        speed_items,
    });

    TrayIconBuilder::new()
        .icon(app.default_window_icon().unwrap().clone())
        .menu(&menu)
        .on_menu_event(|app, event| {
            let app_state = app.state::<AppState>();
            let id = event.id.as_ref();

            if let Some(speed) = id
                .strip_prefix("speed_")
                .and_then(|s| s.parse::<f64>().ok())
            {
                *app_state.readaloud_speed.lock().unwrap() = speed;
                // macOS toggles the clicked item itself; make it a radio group.
                for (item_speed, item) in &app.state::<TrayState>().speed_items {
                    let _ = item.set_checked(*item_speed == speed);
                }
                crate::persist_config_value(app, "readaloud_speed", speed.into());
                // Applies immediately, even to a read-aloud already playing.
                let _ = app.emit("readaloud-speed", speed);
                return;
            }

            // Check if this is a voice selection event
            if let Some(voice_id) = id.strip_prefix("voice_") {
                *app_state.selected_voice_id.lock().unwrap() = voice_id.to_string();
                // Persist to config
                let app = app.clone();
                let voice_id = voice_id.to_string();
                tauri::async_runtime::spawn(async move {
                    if let Ok(config_dir) = app.path().app_config_dir() {
                        let config_path = config_dir.join("config.json");
                        let mut config: serde_json::Value = std::fs::read_to_string(&config_path)
                            .ok()
                            .and_then(|s| serde_json::from_str(&s).ok())
                            .unwrap_or_else(|| serde_json::json!({}));
                        config["selected_voice_id"] = serde_json::Value::String(voice_id);
                        if let Ok(contents) = serde_json::to_string_pretty(&config) {
                            let _ = std::fs::write(&config_path, contents);
                        }
                    }
                });
                return;
            }

            match id {
                "start_scribe" => {
                    let app = app.clone();
                    tauri::async_runtime::spawn(async move {
                        crate::handle_toggle(&app).await;
                    });
                }
                "start_readaloud" => {
                    let app = app.clone();
                    tauri::async_runtime::spawn(async move {
                        crate::handle_readaloud_toggle(&app).await;
                    });
                }
                "history" => {
                    let app = app.clone();
                    tauri::async_runtime::spawn(async move {
                        if let Some(w) = app.get_webview_window("main") {
                            let _ = w.show();
                            let _ = w.set_focus();
                        }
                    });
                }
                "recordings" => {
                    let app = app.clone();
                    tauri::async_runtime::spawn(async move {
                        let _ = crate::commands::open_recordings_dir(app).await;
                    });
                }
                "api_key" => {
                    let has_key = !app_state.api_key.lock().unwrap().is_empty();
                    let app = app.clone();
                    tauri::async_runtime::spawn(async move {
                        if has_key {
                            // Clear the stored key and update the config file.
                            *app.state::<AppState>().api_key.lock().unwrap() = String::new();
                            if let Ok(config_dir) = app.path().app_config_dir() {
                                let config_path = config_dir.join("config.json");
                                let mut config: serde_json::Value =
                                    std::fs::read_to_string(&config_path)
                                        .ok()
                                        .and_then(|s| serde_json::from_str(&s).ok())
                                        .unwrap_or_else(|| serde_json::json!({}));
                                config["elevenlabs_api_key"] =
                                    serde_json::Value::String(String::new());
                                if let Ok(contents) = serde_json::to_string_pretty(&config) {
                                    let _ = std::fs::write(&config_path, contents);
                                }
                            }
                            let _ = app
                                .state::<TrayState>()
                                .api_key_item
                                .set_text("Set up API Key");
                        } else {
                            // Show the overlay setup screen.
                            if let Some(w) = app.get_webview_window("overlay") {
                                if let Ok(Some(monitor)) = w.current_monitor() {
                                    let sw = monitor.size().width as i32;
                                    let sh = monitor.size().height as i32;
                                    if let Ok(outer) = w.outer_size() {
                                        let x = (sw - outer.width as i32) / 2;
                                        let y = sh - outer.height as i32 - 80;
                                        let _ = w.set_position(tauri::PhysicalPosition { x, y });
                                    }
                                }
                                let _ = w.show();
                            }
                            let _ = app.emit("show-setup", ());
                        }
                    });
                }
                "duck_volume" => {
                    let enabled = app
                        .state::<TrayState>()
                        .duck_item
                        .is_checked()
                        .unwrap_or(true);
                    *app_state.duck_volume_enabled.lock().unwrap() = enabled;
                }
                "stop_media" => {
                    let enabled = app
                        .state::<TrayState>()
                        .media_item
                        .is_checked()
                        .unwrap_or(false);
                    *app_state.stop_media_enabled.lock().unwrap() = enabled;
                }
                "reset" => {
                    let app = app.clone();
                    tauri::async_runtime::spawn(async move {
                        crate::reset_app(&app).await;
                    });
                }
                "quit" => app.exit(0),
                _ => {}
            }
        })
        .build(app)?;

    Ok(())
}

fn build_voice_submenu(
    app: &tauri::App,
    selected_voice_id: &str,
) -> tauri::Result<Submenu<tauri::Wry>> {
    let mut builder = SubmenuBuilder::with_id(app, "voice_menu", "Voice");

    // Use cached voices if available, otherwise use defaults
    let state = app.state::<AppState>();
    let cached = state.cached_voices.lock().unwrap();
    let voices: Vec<VoiceInfo> = if cached.is_empty() {
        DEFAULT_VOICES
            .iter()
            .map(|(id, name)| VoiceInfo {
                voice_id: id.to_string(),
                name: name.to_string(),
            })
            .collect()
    } else {
        cached.clone()
    };
    drop(cached);

    for voice in &voices {
        let is_selected = voice.voice_id == selected_voice_id
            || (selected_voice_id.is_empty() && voice.voice_id == DEFAULT_VOICES[0].0);
        let label = if is_selected {
            format!("✓ {}", voice.name)
        } else {
            format!("   {}", voice.name)
        };
        let item_id = format!("voice_{}", voice.voice_id);
        let item = MenuItemBuilder::with_id(item_id, label).build(app)?;
        builder = builder.item(&item);
    }

    builder.build()
}
