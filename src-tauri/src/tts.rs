use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tauri::ipc::{Channel, InvokeResponseBody};
use tauri::{AppHandle, Manager, State};

use crate::AppState;

const API_BASE: &str = "https://api.elevenlabs.io";

/// Eleven v4 Turbo: ElevenLabs' low-latency v4 model. In our benchmarks it
/// starts streaming in ~350-500ms, against ~1.2-1.5s for Multilingual v2.
pub const TTS_MODEL_ID: &str = "eleven_v4_turbo";
const TTS_OUTPUT_FORMAT: &str = "mp3_44100_128";

/// "George": a warm British storyteller premade voice, available on every
/// ElevenLabs account. Used when the user hasn't picked a voice.
pub const DEFAULT_VOICE_ID: &str = "JBFqnCBsd6RMkjVDRZzb";

/// Read-aloud playback speeds offered in the tray menu.
pub const READALOUD_SPEEDS: [f64; 4] = [1.0, 1.25, 1.5, 2.0];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VoiceInfo {
    pub voice_id: String,
    pub name: String,
}

const PREMADE_VOICE_LIMIT: usize = 5;

fn audio_cache_dir(app: &AppHandle) -> Result<PathBuf, String> {
    let config_dir = app.path().app_config_dir().map_err(|e| e.to_string())?;
    let dir = config_dir.join("audio");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir)
}

#[derive(Deserialize)]
struct VoicesResponse {
    voices: Vec<VoiceEntry>,
}

#[derive(Deserialize)]
struct VoiceEntry {
    voice_id: String,
    name: String,
    #[serde(default)]
    category: Option<String>,
}

/// Fetch available voices from ElevenLabs, cache them, return the list.
#[tauri::command]
pub async fn list_voices(state: State<'_, AppState>) -> Result<Vec<VoiceInfo>, String> {
    let key = state.api_key.lock().unwrap().clone();
    if key.is_empty() {
        return Err("No API key configured".to_string());
    }

    let client = reqwest::Client::new();
    let response = client
        .get("https://api.elevenlabs.io/v1/voices")
        .header("xi-api-key", &key)
        .send()
        .await
        .map_err(|e| e.to_string())?;

    if !response.status().is_success() {
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        return Err(format!("ElevenLabs API error {status}: {body}"));
    }

    let data: VoicesResponse = response.json().await.map_err(|e| e.to_string())?;

    let mut premade: Vec<VoiceInfo> = data
        .voices
        .iter()
        .filter(|v| v.category.as_deref() == Some("premade"))
        .take(PREMADE_VOICE_LIMIT)
        .map(|v| VoiceInfo {
            voice_id: v.voice_id.clone(),
            name: v.name.clone(),
        })
        .collect();

    if premade.len() < PREMADE_VOICE_LIMIT {
        let premade_ids: Vec<String> = premade.iter().map(|v| v.voice_id.clone()).collect();
        for v in &data.voices {
            if premade.len() >= PREMADE_VOICE_LIMIT {
                break;
            }
            if !premade_ids.contains(&v.voice_id) {
                premade.push(VoiceInfo {
                    voice_id: v.voice_id.clone(),
                    name: v.name.clone(),
                });
            }
        }
    }

    *state.cached_voices.lock().unwrap() = premade.clone();
    Ok(premade)
}

#[tauri::command]
pub fn get_readaloud_speed(state: State<'_, AppState>) -> f64 {
    *state.readaloud_speed.lock().unwrap()
}

#[tauri::command]
pub fn get_selected_voice(state: State<'_, AppState>) -> String {
    state.selected_voice_id.lock().unwrap().clone()
}

#[tauri::command]
pub async fn set_selected_voice(
    app: AppHandle,
    state: State<'_, AppState>,
    voice_id: String,
) -> Result<(), String> {
    *state.selected_voice_id.lock().unwrap() = voice_id.clone();

    let config_dir = app.path().app_config_dir().map_err(|e| e.to_string())?;
    let config_path = config_dir.join("config.json");
    let mut config: serde_json::Value = std::fs::read_to_string(&config_path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| serde_json::json!({}));

    config["selected_voice_id"] = serde_json::Value::String(voice_id);
    let contents = serde_json::to_string_pretty(&config).map_err(|e| e.to_string())?;
    std::fs::write(&config_path, contents).map_err(|e| e.to_string())?;

    Ok(())
}

/// One HTTP client for the whole app, so TTS requests reuse a pooled HTTP/2
/// connection (no repeated TCP/TLS handshakes between chunks) and skip the
/// CORS preflight a WebView `fetch` would pay on every cold start.
pub fn build_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .tcp_nodelay(true)
        .pool_idle_timeout(Duration::from_secs(300))
        .http2_keep_alive_interval(Duration::from_secs(30))
        .http2_keep_alive_while_idle(true)
        .build()
        .expect("failed to build HTTP client")
}

/// Open (or refresh) a pooled connection to ElevenLabs in the background, so
/// the first TTS request doesn't pay for the TCP + TLS handshake.
pub fn warm_connection(app: &AppHandle) {
    let client = app.state::<AppState>().http.clone();
    tauri::async_runtime::spawn(async move {
        let _ = client.head(API_BASE).send().await;
    });
}

/// Start a new read-aloud session. Any chunk still streaming from an older
/// session notices the id changed and stops.
#[tauri::command]
pub fn begin_tts_session(state: State<'_, AppState>) -> u64 {
    state.tts_session.fetch_add(1, Ordering::SeqCst) + 1
}

/// Cancel the current read-aloud session's in-flight streams.
#[tauri::command]
pub fn cancel_tts(state: State<'_, AppState>) {
    state.tts_session.fetch_add(1, Ordering::SeqCst);
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TtsChunkRequest {
    session: u64,
    audio_id: String,
    chunk_index: usize,
    text: String,
    previous_text: Option<String>,
    next_text: Option<String>,
}

/// Stream one chunk of TTS audio. MP3 bytes go to `on_event` as raw messages
/// the moment they arrive, followed by a `{"done": true}` JSON message. The
/// full chunk is then cached to disk for replay from history.
#[tauri::command]
pub async fn stream_tts_chunk(
    app: AppHandle,
    state: State<'_, AppState>,
    request: TtsChunkRequest,
    on_event: Channel<InvokeResponseBody>,
) -> Result<(), String> {
    let key = state.api_key.lock().unwrap().clone();
    if key.is_empty() {
        return Err("No API key configured".to_string());
    }
    let voice_id = {
        let selected = state.selected_voice_id.lock().unwrap();
        if selected.is_empty() {
            DEFAULT_VOICE_ID.to_string()
        } else {
            selected.clone()
        }
    };
    let is_current = || state.tts_session.load(Ordering::SeqCst) == request.session;

    let mut body = serde_json::json!({
        "text": request.text,
        "model_id": TTS_MODEL_ID,
    });
    if let Some(prev) = request.previous_text.as_deref().filter(|s| !s.is_empty()) {
        body["previous_text"] = prev.into();
    }
    if let Some(next) = request.next_text.as_deref().filter(|s| !s.is_empty()) {
        body["next_text"] = next.into();
    }

    let url =
        format!("{API_BASE}/v1/text-to-speech/{voice_id}/stream?output_format={TTS_OUTPUT_FORMAT}");
    // We keep one chunk prefetched, so two requests can overlap. Accounts with
    // a low concurrency limit get a 429 then; back off briefly and retry.
    let mut attempt = 0;
    let mut response = loop {
        let response = state
            .http
            .post(&url)
            .header("xi-api-key", &key)
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("TTS request failed: {e}"))?;
        if response.status() != reqwest::StatusCode::TOO_MANY_REQUESTS || attempt >= 4 {
            break response;
        }
        attempt += 1;
        tokio::time::sleep(Duration::from_millis(400 * attempt)).await;
        if !is_current() {
            return Ok(());
        }
    };

    if !response.status().is_success() {
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        return Err(format!("ElevenLabs API error {status}: {body}"));
    }

    let mut audio: Vec<u8> = Vec::new();
    while let Some(bytes) = response
        .chunk()
        .await
        .map_err(|e| format!("TTS stream failed: {e}"))?
    {
        // Dropping `response` here aborts the download.
        if !is_current() {
            return Ok(());
        }
        audio.extend_from_slice(&bytes);
        on_event
            .send(InvokeResponseBody::Raw(bytes.to_vec()))
            .map_err(|e| e.to_string())?;
    }
    if !is_current() {
        return Ok(());
    }
    on_event
        .send(InvokeResponseBody::Json(r#"{"done":true}"#.to_string()))
        .map_err(|e| e.to_string())?;

    let dir = audio_cache_dir(&app)?.join(&request.audio_id);
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|e| e.to_string())?;
    tokio::fs::write(
        dir.join(format!("chunk_{}.mp3", request.chunk_index)),
        &audio,
    )
    .await
    .map_err(|e| e.to_string())?;
    Ok(())
}
