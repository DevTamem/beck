mod audio;
mod history;
mod macros;
mod mcp;
mod router;
mod timer;
mod tts;
mod wakeword;
mod win32;

use audio::{
    BargeInMonitorHandle, RecordingHandle, RecordingMonitor, MAX_RECORDING_MS, MIN_SPEECH_MS,
    NO_SPEECH_TIMEOUT_MS, SPEECH_RMS_THRESHOLD, TRAILING_SILENCE_MS,
};
use history::{HistoryEntry, HistoryStore, HISTORY_UPDATED_EVENT};
use router::{RouteErrorKind, WhisperWorker};
use timer::{TimerManager, TimerStatePayload};
use tts::{TtsConfig, TtsEvent, TtsEventKind, TtsManager};
use wakeword::{WakeWordConfig, WakeWordManager};
use serde::Serialize;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use tauri::menu::{MenuBuilder, MenuItem, MenuItemBuilder};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{
    AppHandle, Emitter, Manager, PhysicalPosition, PhysicalSize, RunEvent, State, WebviewWindow,
    WindowEvent,
};
use tauri_plugin_autostart::MacosLauncher;
#[cfg(not(debug_assertions))]
use tauri_plugin_autostart::ManagerExt as AutostartExt;
use tauri_plugin_global_shortcut::{Code, GlobalShortcutExt, Modifiers, Shortcut, ShortcutState};
use tauri_plugin_opener::OpenerExt;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UiState {
    pub seq: u64,
    pub status: String,
    pub status_text: Option<String>,
    pub transcript: String,
    pub output: String,
    pub target: String,
    pub route_detail: String,
    pub transcribe_ms: Option<u64>,
    pub action_ms: Option<u64>,
    pub error: Option<String>,
    pub shortcut_registered: bool,
    pub worker_ready: bool,
    pub speaking: bool,
}

impl Default for UiState {
    fn default() -> Self {
        Self {
            seq: 0,
            status: "idle".to_string(),
            status_text: None,
            transcript: String::new(),
            output: String::new(),
            target: String::new(),
            route_detail: String::new(),
            transcribe_ms: None,
            action_ms: None,
            error: None,
            shortcut_registered: false,
            worker_ready: false,
            speaking: false,
        }
    }
}

const TRAY_ICON_ID: &str = "beck-tray";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum TrayIconKind {
    Idle = 0,
    Listening = 1,
    Muted = 2,
    Thinking = 3,
    Error = 4,
}

impl TrayIconKind {
    fn image(self) -> tauri::image::Image<'static> {
        match self {
            Self::Idle | Self::Error => tauri::include_image!("icons/32x32.png"),
            Self::Listening => tauri::include_image!("icons/tray-listening.png"),
            Self::Muted => tauri::include_image!("icons/tray-muted.png"),
            Self::Thinking => tauri::include_image!("icons/tray/tray-thinking.png"),
        }
    }

    fn tooltip(self) -> &'static str {
        match self {
            Self::Idle => "Beck — Idle",
            Self::Listening => "Beck — Listening",
            Self::Muted => "Beck — Muted",
            Self::Thinking => "Beck — Thinking",
            Self::Error => "Beck — Error",
        }
    }
}

struct TrayMenuHandles {
    toggle_visibility: MenuItem<tauri::Wry>,
    toggle_listening: MenuItem<tauri::Wry>,
    toggle_mute: MenuItem<tauri::Wry>,
}

fn ui_status_str(state: &BeckState) -> String {
    state
        .ui
        .lock()
        .map(|ui| ui.status.clone())
        .unwrap_or_default()
}

fn is_wakeword_enabled(state: &BeckState) -> bool {
    state
        .wakeword_cfg
        .lock()
        .map(|cfg| cfg.enabled)
        .unwrap_or(false)
}

fn is_pill_window_visible(app: &AppHandle) -> bool {
    app.get_webview_window("main")
        .and_then(|w| w.is_visible().ok())
        .unwrap_or(false)
}

fn compute_tray_kind(state: &BeckState) -> TrayIconKind {
    if state.muted.load(Ordering::SeqCst) {
        TrayIconKind::Muted
    } else {
        match ui_status_str(state).as_str() {
            "listening" => TrayIconKind::Listening,
            "thinking" | "transcribing" | "running" => TrayIconKind::Thinking,
            "error" => TrayIconKind::Error,
            _ => TrayIconKind::Idle,
        }
    }
}

fn refresh_muted_from_system(app: &AppHandle) -> bool {
    let state = app.state::<BeckState>();
    if let Ok(muted) = win32::is_master_muted() {
        state.muted.store(muted, Ordering::SeqCst);
        muted
    } else {
        state.muted.load(Ordering::SeqCst)
    }
}

fn sync_tray_state_on_main(app: &AppHandle) {
    let state = app.state::<BeckState>();
    let target = compute_tray_kind(&state);
    let muted = state.muted.load(Ordering::SeqCst);
    let wakeword_enabled = is_wakeword_enabled(&state);
    let visible = is_pill_window_visible(app);

    let prev = state.tray_icon_kind.swap(target as u8, Ordering::SeqCst);
    if prev != target as u8 {
        if let Some(tray) = app.tray_by_id(TRAY_ICON_ID) {
            if let Err(err) = tray.set_icon(Some(target.image())) {
                state.tray_icon_kind.store(prev, Ordering::SeqCst);
                eprintln!("Failed to set tray icon to {target:?}: {err}");
            }
            if let Err(err) = tray.set_tooltip(Some(target.tooltip())) {
                eprintln!("Failed to set tray tooltip to {:?}: {err}", target.tooltip());
            }
        } else {
            state.tray_icon_kind.store(prev, Ordering::SeqCst);
            eprintln!("Failed to update tray state: tray handle '{TRAY_ICON_ID}' not available");
        }
    }

    if let Ok(guard) = state.tray_menu.lock() {
        if let Some(menu) = guard.as_ref() {
            let _ = menu
                .toggle_visibility
                .set_text(if visible { "Hide Beck" } else { "Show Beck" });
            let _ = menu.toggle_listening.set_text(if wakeword_enabled {
                "Pause Listening"
            } else {
                "Resume Listening"
            });
            let _ = menu
                .toggle_mute
                .set_text(if muted { "Unmute" } else { "Mute" });
        }
    }
}

fn sync_tray_state(app: &AppHandle) {
    let app_handle = app.clone();
    if let Err(err) = app.run_on_main_thread(move || {
        sync_tray_state_on_main(&app_handle);
    }) {
        eprintln!("Failed to dispatch tray state sync to main thread: {err}");
    }
}

const ASSISTANT_WINDOW_WIDTH: f64 = 520.0;
const ASSISTANT_WINDOW_HEIGHT: f64 = 420.0;
const COMPACT_TIMER_DEFAULT_WIDTH: f64 = 240.0;
const COMPACT_TIMER_DEFAULT_HEIGHT: f64 = 52.0;
const HISTORY_WINDOW_LABEL: &str = "history";
const HISTORY_WINDOW_WIDTH: f64 = 380.0;
const HISTORY_WINDOW_HEIGHT: f64 = 480.0;
const SETTINGS_WINDOW_LABEL: &str = "settings";
const SETTINGS_WINDOW_WIDTH: f64 = 420.0;
const SETTINGS_WINDOW_HEIGHT: f64 = 520.0;
const SETTINGS_UPDATED_EVENT: &str = "beck:settings-updated";

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsPayload {
    pub wakeword_enabled: bool,
    pub tts_enabled: bool,
    pub tts_voice: String,
    pub tts_speed: f32,
    pub tts_speak_local_actions: bool,
    pub voice_barge_in: bool,
    pub autostart_available: bool,
    pub autostart_enabled: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MacrosPayload {
    pub path: String,
    pub macros: Vec<macros::MacroView>,
}

struct BeckState {
    ui: Mutex<UiState>,
    recorder: Mutex<Option<(u64, RecordingHandle)>>,
    barge_in_monitor: Mutex<Option<BargeInMonitorHandle>>,
    worker: Mutex<Option<WhisperWorker>>,
    active_agy_pid: Mutex<Option<u32>>,
    active_agy_cancel: Mutex<Option<Arc<AtomicBool>>>,
    config_dir: Mutex<Option<PathBuf>>,
    history: HistoryStore,
    wakeword: WakeWordManager,
    wakeword_cfg: Mutex<WakeWordConfig>,
    tts: TtsManager,
    tts_cfg: Mutex<TtsConfig>,
    timer: TimerManager,
    compact_bounds: Mutex<(f64, f64)>,
    tray_menu: Mutex<Option<TrayMenuHandles>>,
    busy: AtomicBool,
    hovered: AtomicBool,
    cursor_ignored: AtomicBool,
    escape_registered: AtomicBool,
    muted: AtomicBool,
    tray_icon_kind: AtomicU8,
    dismiss_gen: AtomicU64,
    run_gen: AtomicU64,
}

impl Default for BeckState {
    fn default() -> Self {
        Self {
            ui: Mutex::new(UiState::default()),
            recorder: Mutex::new(None),
            barge_in_monitor: Mutex::new(None),
            worker: Mutex::new(None),
            active_agy_pid: Mutex::new(None),
            active_agy_cancel: Mutex::new(None),
            config_dir: Mutex::new(None),
            history: HistoryStore::default(),
            wakeword: WakeWordManager::default(),
            wakeword_cfg: Mutex::new(WakeWordConfig::default()),
            tts: TtsManager::default(),
            tts_cfg: Mutex::new(TtsConfig::default()),
            timer: TimerManager::default(),
            compact_bounds: Mutex::new((COMPACT_TIMER_DEFAULT_WIDTH, COMPACT_TIMER_DEFAULT_HEIGHT)),
            tray_menu: Mutex::new(None),
            busy: AtomicBool::new(false),
            hovered: AtomicBool::new(false),
            cursor_ignored: AtomicBool::new(true),
            escape_registered: AtomicBool::new(false),
            muted: AtomicBool::new(false),
            tray_icon_kind: AtomicU8::new(TrayIconKind::Idle as u8),
            dismiss_gen: AtomicU64::new(0),
            run_gen: AtomicU64::new(0),
        }
    }
}

fn escape_shortcut() -> Shortcut {
    Shortcut::new(None, Code::Escape)
}

fn sync_escape_shortcut(app: &AppHandle, enable: bool) {
    let state = app.state::<BeckState>();
    let was_enabled = state.escape_registered.load(Ordering::SeqCst);
    if enable == was_enabled {
        return;
    }

    let app_handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        let state = app_handle.state::<BeckState>();
        let esc = escape_shortcut();
        if enable {
            if !state.escape_registered.swap(true, Ordering::SeqCst) {
                if app_handle.global_shortcut().register(esc).is_err() {
                    state.escape_registered.store(false, Ordering::SeqCst);
                }
            }
        } else if state.escape_registered.swap(false, Ordering::SeqCst) {
            let _ = app_handle.global_shortcut().unregister(esc);
        }
    });
}

fn refresh_escape_shortcut(app: &AppHandle) {
    let state = app.state::<BeckState>();
    let ui_needs_escape = state
        .ui
        .lock()
        .map(|ui| matches!(ui.status.as_str(), "listening" | "thinking" | "running"))
        .unwrap_or(false);
    let want_escape = ui_needs_escape || state.tts.is_speaking() || state.timer.is_finished();
    sync_escape_shortcut(app, want_escape);
}

fn should_keep_pill_visible(state: &BeckState) -> bool {
    let ui_active = state
        .ui
        .lock()
        .map(|ui| ui.status != "idle")
        .unwrap_or(false);
    ui_active || state.timer.is_active()
}

fn emit_timer_state(app: &AppHandle, payload: TimerStatePayload) {
    refresh_escape_shortcut(app);

    let app_for_emit = app.clone();
    if let Err(err) = app.run_on_main_thread(move || {
        let state = app_for_emit.state::<BeckState>();
        let want_visible = should_keep_pill_visible(&state);
        let ui_idle = state
            .ui
            .lock()
            .map(|ui| ui.status == "idle")
            .unwrap_or(true);

        if want_visible && state.cursor_ignored.swap(false, Ordering::SeqCst) {
            if let Some(window) = app_for_emit.get_webview_window("main") {
                if ui_idle {
                    let (w, h) = state
                        .compact_bounds
                        .lock()
                        .map(|b| *b)
                        .unwrap_or((COMPACT_TIMER_DEFAULT_WIDTH, COMPACT_TIMER_DEFAULT_HEIGHT));
                    position_pill_with_size(&window, w, h);
                } else {
                    position_pill_with_size(
                        &window,
                        ASSISTANT_WINDOW_WIDTH,
                        ASSISTANT_WINDOW_HEIGHT,
                    );
                }
                let _ = window.set_ignore_cursor_events(false);
                let _ = window.show();
            }
        }

        if let Err(emit_err) = app_for_emit.emit("timer-state", &payload) {
            eprintln!("Failed to emit timer-state event: {emit_err}");
        }

        if !want_visible && !state.cursor_ignored.swap(true, Ordering::SeqCst) {
            if let Some(window) = app_for_emit.get_webview_window("main") {
                let _ = window.set_ignore_cursor_events(true);
                let _ = window.hide();
            }
        }

        sync_tray_state_on_main(&app_for_emit);
    }) {
        eprintln!("Failed to dispatch timer-state emit to main thread: {err}");
    }
}

fn handle_timer_finished(app: &AppHandle, label: Option<String>) {
    let state = app.state::<BeckState>();
    let tts_cfg = state
        .tts_cfg
        .lock()
        .map(|c| c.clone())
        .unwrap_or_default();
    if tts_cfg.enabled {
        let raw_speech = timer::completion_speech(label.as_deref());
        let spoken = tts::sanitize_for_speech(&raw_speech, tts_cfg.max_chars);
        if !spoken.is_empty()
            && state
                .tts
                .speak(&spoken, &tts_cfg.voice, tts_cfg.speed)
                .is_some()
        {
            refresh_escape_shortcut(app);
        }
    }
}

fn auto_dismiss_delay_ms(ui: &UiState) -> Option<u64> {
    match ui.status.as_str() {
        "result" => {
            if ui.target == "local" {
                match ui.route_detail.as_str() {
                    "blocked" => Some(8000),
                    "time" | "date" | "hint" | "info" => Some(3500),
                    "timer" => Some(2500),
                    _ => Some(1500),
                }
            } else {
                Some(8000)
            }
        }
        "error" => Some(8000),
        _ => None,
    }
}

fn schedule_auto_dismiss(app: &AppHandle, delay_ms: u64) {
    let state = app.state::<BeckState>();
    let generation = state.dismiss_gen.fetch_add(1, Ordering::SeqCst) + 1;
    if state.hovered.load(Ordering::SeqCst) {
        return;
    }

    let app_handle = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let mut start = Instant::now();
        let target = Duration::from_millis(delay_ms);
        while start.elapsed() < target {
            let state = app_handle.state::<BeckState>();
            if state.dismiss_gen.load(Ordering::SeqCst) != generation {
                return;
            }
            if state.hovered.load(Ordering::SeqCst) {
                return;
            }
            if state.tts.is_speaking() {
                start = Instant::now();
            }
            thread::sleep(Duration::from_millis(50));
        }

        let state = app_handle.state::<BeckState>();
        if state.dismiss_gen.load(Ordering::SeqCst) != generation
            || state.hovered.load(Ordering::SeqCst)
            || state.tts.is_speaking()
        {
            return;
        }
        dismiss_internal(&app_handle);
    });
}

fn update_and_emit(app: &AppHandle, mutate: impl FnOnce(&mut UiState)) {
    let snapshot = {
        let state = app.state::<BeckState>();
        state.dismiss_gen.fetch_add(1, Ordering::SeqCst);
        let Ok(mut ui) = state.ui.lock() else {
            return;
        };
        mutate(&mut ui);
        ui.seq = ui.seq.wrapping_add(1);
        ui.clone()
    };

    let state_ref = app.state::<BeckState>();
    let want_escape = matches!(
        snapshot.status.as_str(),
        "listening" | "thinking" | "running"
    ) || state_ref.tts.is_speaking()
        || state_ref.timer.is_finished();
    sync_escape_shortcut(app, want_escape);

    if snapshot.status == "idle" || snapshot.status == "listening" {
        state_ref.hovered.store(false, Ordering::SeqCst);
    }

    let app_for_emit = app.clone();
    let payload = snapshot.clone();
    if let Err(err) = app.run_on_main_thread(move || {
        let state = app_for_emit.state::<BeckState>();
        let want_visible = should_keep_pill_visible(&state);
        let ui_active = payload.status != "idle";

        if ui_active {
            if let Some(window) = app_for_emit.get_webview_window("main") {
                position_pill_with_size(&window, ASSISTANT_WINDOW_WIDTH, ASSISTANT_WINDOW_HEIGHT);
            }
        }

        if want_visible && state.cursor_ignored.swap(false, Ordering::SeqCst) {
            if let Some(window) = app_for_emit.get_webview_window("main") {
                if ui_active {
                    position_pill_with_size(
                        &window,
                        ASSISTANT_WINDOW_WIDTH,
                        ASSISTANT_WINDOW_HEIGHT,
                    );
                } else {
                    let (w, h) = state
                        .compact_bounds
                        .lock()
                        .map(|b| *b)
                        .unwrap_or((COMPACT_TIMER_DEFAULT_WIDTH, COMPACT_TIMER_DEFAULT_HEIGHT));
                    position_pill_with_size(&window, w, h);
                }
                let _ = window.set_ignore_cursor_events(false);
                let _ = window.show();
            }
        }

        if let Err(emit_err) = app_for_emit.emit("beck:state", &payload) {
            eprintln!("Failed to emit beck:state event: {emit_err}");
        }

        if !want_visible && !state.cursor_ignored.swap(true, Ordering::SeqCst) {
            if let Some(window) = app_for_emit.get_webview_window("main") {
                let _ = window.set_ignore_cursor_events(true);
                let _ = window.hide();
            }
        }

        sync_tray_state_on_main(&app_for_emit);
    }) {
        eprintln!("Failed to dispatch beck:state emit to main thread: {err}");
    }

    if let Some(delay_ms) = auto_dismiss_delay_ms(&snapshot) {
        schedule_auto_dismiss(app, delay_ms);
    }
}

fn position_pill(window: &WebviewWindow) {
    position_pill_with_size(window, ASSISTANT_WINDOW_WIDTH, ASSISTANT_WINDOW_HEIGHT);
}

fn position_pill_with_size(window: &WebviewWindow, logical_w: f64, logical_h: f64) {
    let monitor = window
        .primary_monitor()
        .ok()
        .flatten()
        .or_else(|| window.current_monitor().ok().flatten());

    let Some(monitor) = monitor else {
        return;
    };

    let scale = monitor.scale_factor();
    let work = monitor.work_area();
    let clamped_w = logical_w.clamp(120.0, ASSISTANT_WINDOW_WIDTH);
    let clamped_h = logical_h.clamp(36.0, ASSISTANT_WINDOW_HEIGHT);
    let phys_w = (clamped_w * scale).ceil() as u32;
    let phys_h = (clamped_h * scale).ceil() as u32;

    let bottom_margin = (48.0 * scale).round() as i32;
    let x = work.position.x + ((work.size.width as i32 - phys_w as i32) / 2);
    let y = (work.position.y + work.size.height as i32 - phys_h as i32 - bottom_margin)
        .max(work.position.y);

    #[cfg(windows)]
    if let Ok(hwnd) = window.hwnd() {
        if win32::set_window_bounds_no_activate(
            hwnd.0 as isize,
            x,
            y,
            phys_w as i32,
            phys_h as i32,
        ) {
            return;
        }
    }

    let _ = window.set_size(PhysicalSize::new(phys_w, phys_h));
    let _ = window.set_position(PhysicalPosition::new(x, y));
}

fn emit_history_updated(app: &AppHandle, entries: Vec<HistoryEntry>) {
    if let Err(err) = app.emit(HISTORY_UPDATED_EVENT, &entries) {
        eprintln!("Failed to emit {HISTORY_UPDATED_EVENT} event: {err}");
    }
}

fn position_bottom_right_window(window: &WebviewWindow, logical_w: f64, logical_h: f64) {
    let monitor = window
        .primary_monitor()
        .ok()
        .flatten()
        .or_else(|| window.current_monitor().ok().flatten());

    let Some(monitor) = monitor else {
        return;
    };

    let scale = monitor.scale_factor();
    let work = monitor.work_area();
    let phys_w = (logical_w * scale).ceil() as u32;
    let phys_h = (logical_h * scale).ceil() as u32;
    let margin = (16.0 * scale).round() as i32;

    let x = (work.position.x + work.size.width as i32 - phys_w as i32 - margin).max(work.position.x);
    let y =
        (work.position.y + work.size.height as i32 - phys_h as i32 - margin).max(work.position.y);

    let _ = window.set_size(PhysicalSize::new(phys_w, phys_h));
    let _ = window.set_position(PhysicalPosition::new(x, y));
}

fn position_history_window(window: &WebviewWindow) {
    position_bottom_right_window(window, HISTORY_WINDOW_WIDTH, HISTORY_WINDOW_HEIGHT);
}

fn position_settings_window(window: &WebviewWindow) {
    position_bottom_right_window(window, SETTINGS_WINDOW_WIDTH, SETTINGS_WINDOW_HEIGHT);
}

fn toggle_settings_window(app: &AppHandle) {
    let app_handle = app.clone();
    if let Err(err) = app.run_on_main_thread(move || {
        let Some(window) = app_handle.get_webview_window(SETTINGS_WINDOW_LABEL) else {
            eprintln!("[settings] toggle: window '{SETTINGS_WINDOW_LABEL}' not found");
            return;
        };

        if window.is_visible().unwrap_or(false) {
            if let Err(err) = window.hide() {
                eprintln!("[settings] toggle: failed to hide window: {err}");
            }
        } else {
            position_settings_window(&window);
            if let Err(err) = window.show() {
                eprintln!("[settings] toggle: failed to show window: {err}");
                return;
            }
            if let Err(err) = window.set_focus() {
                eprintln!("[settings] toggle: failed to focus window: {err}");
            }
        }
    }) {
        eprintln!("[settings] toggle: failed to dispatch to main thread: {err}");
    }
}

fn build_settings_payload(app: &AppHandle) -> SettingsPayload {
    let state = app.state::<BeckState>();
    let wakeword_enabled = is_wakeword_enabled(&state);
    let tts_cfg = state
        .tts_cfg
        .lock()
        .map(|c| c.clone())
        .unwrap_or_default();

    #[cfg(not(debug_assertions))]
    let (autostart_available, autostart_enabled) = (
        true,
        app.autolaunch().is_enabled().unwrap_or(false),
    );
    #[cfg(debug_assertions)]
    let (autostart_available, autostart_enabled) = (false, false);

    SettingsPayload {
        wakeword_enabled,
        tts_enabled: tts_cfg.enabled,
        tts_voice: tts_cfg.voice,
        tts_speed: tts_cfg.speed,
        tts_speak_local_actions: tts_cfg.speak_local_actions,
        voice_barge_in: tts_cfg.voice_barge_in,
        autostart_available,
        autostart_enabled,
    }
}

fn emit_settings_updated(app: &AppHandle) {
    let payload = build_settings_payload(app);
    if let Err(err) = app.emit(SETTINGS_UPDATED_EVENT, &payload) {
        eprintln!("[settings] Failed to emit {SETTINGS_UPDATED_EVENT} event: {err}");
    }
}

fn toggle_history_window(app: &AppHandle) {
    let app_handle = app.clone();
    if let Err(err) = app.run_on_main_thread(move || {
        let Some(window) = app_handle.get_webview_window(HISTORY_WINDOW_LABEL) else {
            eprintln!("[history] toggle: window '{HISTORY_WINDOW_LABEL}' not found");
            return;
        };

        if window.is_visible().unwrap_or(false) {
            if let Err(err) = window.hide() {
                eprintln!("[history] toggle: failed to hide window: {err}");
            }
        } else {
            position_history_window(&window);
            if let Err(err) = window.show() {
                eprintln!("[history] toggle: failed to show window: {err}");
                return;
            }
            if let Err(err) = window.set_focus() {
                eprintln!("[history] toggle: failed to focus window: {err}");
            }
        }
    }) {
        eprintln!("[history] toggle: failed to dispatch to main thread: {err}");
    }
}

fn take_active_recorder(app: &AppHandle, expected_session: Option<u64>) -> Option<RecordingHandle> {
    let state = app.state::<BeckState>();
    let mut guard = state.recorder.lock().ok()?;
    match expected_session {
        Some(expected) => {
            if guard.as_ref().map(|(sid, _)| *sid) == Some(expected) {
                guard.take().map(|(_, handle)| handle)
            } else {
                None
            }
        }
        None => guard.take().map(|(_, handle)| handle),
    }
}

fn abort_active_agy(app: &AppHandle, wait: bool) {
    let state = app.state::<BeckState>();
    if let Ok(mut guard) = state.active_agy_cancel.lock() {
        if let Some(flag) = guard.take() {
            flag.store(true, Ordering::SeqCst);
        }
    }
    let pid = state
        .active_agy_pid
        .lock()
        .ok()
        .and_then(|mut guard| guard.take());

    if let Some(pid) = pid {
        router::kill_process_tree(pid, wait);
    }
}

fn schedule_wake_resume(app: &AppHandle) {
    let state = app.state::<BeckState>();
    let (enabled, cooldown_ms) = state
        .wakeword_cfg
        .lock()
        .map(|cfg| (cfg.enabled, cfg.cooldown_ms))
        .unwrap_or((false, 2000));

    if !enabled {
        return;
    }

    let generation = state.wakeword.next_resume_gen();
    let app_handle = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let start = Instant::now();
        let target = Duration::from_millis(cooldown_ms);
        while start.elapsed() < target {
            let state = app_handle.state::<BeckState>();
            if state.wakeword.current_resume_gen() != generation {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }

        let state = app_handle.state::<BeckState>();
        if state.wakeword.current_resume_gen() != generation {
            return;
        }
        let still_enabled = state
            .wakeword_cfg
            .lock()
            .map(|c| c.enabled)
            .unwrap_or(false);
        let is_recording = state
            .recorder
            .lock()
            .map(|r| r.is_some())
            .unwrap_or(true);
        if still_enabled && !state.busy.load(Ordering::SeqCst) && !is_recording {
            state.wakeword.resume_now();
        }
    });
}

fn resume_wake_for_speaking(app: &AppHandle) {
    let state = app.state::<BeckState>();
    let enabled = state
        .wakeword_cfg
        .lock()
        .map(|cfg| cfg.enabled)
        .unwrap_or(false);
    if !enabled {
        return;
    }
    let is_recording = state
        .recorder
        .lock()
        .map(|r| r.is_some())
        .unwrap_or(true);
    if !state.busy.load(Ordering::SeqCst) && !is_recording {
        state.wakeword.cancel_pending_resume();
        state.wakeword.resume_now();
    }
}

fn stop_barge_in_monitor(app: &AppHandle) {
    let handle = app
        .state::<BeckState>()
        .barge_in_monitor
        .lock()
        .ok()
        .and_then(|mut slot| slot.take());
    if let Some(h) = handle {
        h.stop();
    }
}

fn handle_voice_barge_in(app: AppHandle, tts_session_id: u64, pre_roll_16k: Vec<i16>) {
    // Clear the stored monitor handle without blocking the monitor thread.
    if let Ok(mut slot) = app.state::<BeckState>().barge_in_monitor.lock() {
        let _ = slot.take();
    }

    let state = app.state::<BeckState>();
    if !state.tts.is_speaking() || state.tts.current_session_id() != tts_session_id {
        return;
    }

    eprintln!(
        "[barge-in] voice VAD triggered (tts_session={}, pre_roll_samples={})",
        tts_session_id,
        pre_roll_16k.len()
    );
    state.tts.stop_speaking();
    begin_listening_internal(app, Some(pre_roll_16k));
}

fn start_barge_in_monitor_if_enabled(app: &AppHandle, tts_session_id: u64) {
    let state = app.state::<BeckState>();
    let voice_barge_in = state
        .tts_cfg
        .lock()
        .map(|cfg| cfg.voice_barge_in)
        .unwrap_or(false);
    if !voice_barge_in {
        return;
    }

    let app_handle = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_handle.state::<BeckState>();
        let is_recording = state
            .recorder
            .lock()
            .map(|r| r.is_some())
            .unwrap_or(true);
        if !state.tts.is_speaking()
            || state.tts.current_session_id() != tts_session_id
            || state.busy.load(Ordering::SeqCst)
            || is_recording
        {
            return;
        }

        stop_barge_in_monitor(&app_handle);

        let app_for_trigger = app_handle.clone();
        match audio::start_barge_in_monitor(move |pre_roll_16k| {
            let app_for_barge = app_for_trigger.clone();
            tauri::async_runtime::spawn_blocking(move || {
                handle_voice_barge_in(app_for_barge, tts_session_id, pre_roll_16k);
            });
        }) {
            Ok(handle) => {
                let state = app_handle.state::<BeckState>();
                let still_valid = state.tts.is_speaking()
                    && state.tts.current_session_id() == tts_session_id
                    && state.recorder.lock().map(|r| r.is_none()).unwrap_or(false);
                if !still_valid {
                    handle.stop();
                    return;
                }
                if let Ok(mut slot) = state.barge_in_monitor.lock() {
                    if let Some(prev) = slot.replace(handle) {
                        prev.stop();
                    }
                }
            }
            Err(err) => {
                eprintln!("[barge-in] failed to start voice VAD monitor: {err}");
            }
        }
    });
}

fn handle_wake_trigger(app: AppHandle) {
    let state = app.state::<BeckState>();
    if state.busy.load(Ordering::SeqCst) {
        return;
    }
    let is_speaking = state.tts.is_speaking()
        || state.ui.lock().map(|ui| ui.speaking).unwrap_or(false);
    let is_idle = state
        .ui
        .lock()
        .map(|ui| ui.status == "idle")
        .unwrap_or(false);
    let has_recorder = state
        .recorder
        .lock()
        .map(|r| r.is_some())
        .unwrap_or(true);
    if (!is_idle && !is_speaking) || has_recorder {
        return;
    }

    if is_speaking {
        eprintln!("[barge-in] wake word triggered during speaking");
        state.tts.stop_speaking();
    }

    // Ensure the Python mic stream is fully closed before starting cpal capture.
    state.wakeword.pause_and_wait(Duration::from_millis(400));
    begin_listening_internal(app, None);
}

fn start_wakeword_worker_async(app: AppHandle, cfg_dir: PathBuf, cfg: WakeWordConfig) {
    tauri::async_runtime::spawn_blocking(move || {
        let app_for_wake = app.clone();
        let state = app.state::<BeckState>();
        if let Err(err) = state.wakeword.start(&cfg_dir, &cfg, move || {
            handle_wake_trigger(app_for_wake.clone());
        }) {
            eprintln!("Failed to start wake word worker: {err}");
        }
    });
}

fn set_speaking_state(app: &AppHandle, speaking: bool) {
    let changed = app
        .state::<BeckState>()
        .ui
        .lock()
        .map(|ui| ui.speaking != speaking)
        .unwrap_or(false);
    if changed {
        update_and_emit(app, |ui| {
            ui.speaking = speaking;
        });
    }
}

fn handle_tts_event(app: AppHandle, event: TtsEvent) {
    match event.kind {
        TtsEventKind::Ready => {}
        TtsEventKind::Speaking => {
            let state = app.state::<BeckState>();
            if state.tts.current_session_id() != event.session_id || !state.tts.is_speaking() {
                return;
            }
            set_speaking_state(&app, true);
            refresh_escape_shortcut(&app);
            resume_wake_for_speaking(&app);
            start_barge_in_monitor_if_enabled(&app, event.session_id);
        }
        TtsEventKind::Done | TtsEventKind::Stopped | TtsEventKind::Error => {
            let state = app.state::<BeckState>();
            if state.tts.current_session_id() != event.session_id {
                return;
            }
            stop_barge_in_monitor(&app);
            set_speaking_state(&app, false);
            refresh_escape_shortcut(&app);
            schedule_wake_resume(&app);
        }
    }
}

fn start_tts_worker_async(app: AppHandle, cfg_dir: PathBuf, cfg: TtsConfig) {
    tauri::async_runtime::spawn_blocking(move || {
        let app_for_tts = app.clone();
        let state = app.state::<BeckState>();
        if let Err(err) = state.tts.start(&cfg_dir, &cfg, move |evt| {
            handle_tts_event(app_for_tts.clone(), evt);
        }) {
            eprintln!("Failed to start TTS worker: {err}");
        }
    });
}

fn dismiss_internal(app: &AppHandle) {
    let state = app.state::<BeckState>();
    state.run_gen.fetch_add(1, Ordering::SeqCst);
    state.tts.stop_speaking();
    stop_barge_in_monitor(app);
    abort_active_agy(app, false);
    let active_handle = take_active_recorder(app, None);
    state.busy.store(false, Ordering::SeqCst);
    update_and_emit(app, |ui| {
        ui.status = "idle".to_string();
        ui.status_text = None;
        ui.error = None;
        ui.speaking = false;
    });

    if let Some(handle) = active_handle {
        // Drop the cpal stream completely before scheduling wake-word RESUME.
        let app_for_resume = app.clone();
        tauri::async_runtime::spawn_blocking(move || {
            handle.stop_and_discard();
            schedule_wake_resume(&app_for_resume);
        });
    } else {
        schedule_wake_resume(app);
    }
}

fn shutdown_worker(app: &AppHandle) {
    let state = app.state::<BeckState>();
    if state.escape_registered.swap(false, Ordering::SeqCst) {
        let _ = app.global_shortcut().unregister(escape_shortcut());
    }
    state.timer.shutdown();
    state.tts.shutdown(true);
    stop_barge_in_monitor(app);
    state.wakeword.stop(true);
    abort_active_agy(app, true);
    if let Some(handle) = take_active_recorder(app, None) {
        handle.stop_and_discard();
    }
    if let Ok(mut slot) = state.worker.lock() {
        if let Some(mut worker) = slot.take() {
            worker.shutdown();
        }
    }
}

fn prewarm_worker(app: AppHandle) {
    tauri::async_runtime::spawn_blocking(move || {
        let spawn_result = {
            let state = app.state::<BeckState>();
            let mut slot = match state.worker.lock() {
                Ok(guard) => guard,
                Err(_) => return,
            };
            if slot.is_some() {
                Ok(())
            } else {
                match WhisperWorker::spawn() {
                    Ok(worker) => {
                        *slot = Some(worker);
                        Ok(())
                    }
                    Err(err) => Err(err),
                }
            }
        };

        match spawn_result {
            Ok(()) => {
                update_and_emit(&app, |ui| {
                    ui.worker_ready = true;
                });
            }
            Err(err) => {
                update_and_emit(&app, |ui| {
                    ui.worker_ready = false;
                    ui.status = "error".to_string();
                    ui.error = Some(err);
                });
            }
        }
    });
}

fn execute_transcript_for_run(
    app: AppHandle,
    my_run: u64,
    transcript: String,
    transcribe_ms: Option<u64>,
) {
    let cfg_dir = app
        .state::<BeckState>()
        .config_dir
        .lock()
        .ok()
        .and_then(|g| g.clone());
    let (predicted_target, predicted_detail) =
        router::predict_target(&transcript, cfg_dir.as_deref());
    if predicted_target == "agy" {
        update_and_emit(&app, |ui| {
            ui.status = "thinking".to_string();
            ui.status_text = None;
            ui.transcript = transcript.clone();
            ui.transcribe_ms = transcribe_ms;
            ui.action_ms = None;
            ui.target = predicted_target.to_string();
            ui.route_detail = predicted_detail.to_string();
            ui.error = None;
        });
    } else if let Ok(mut ui) = app.state::<BeckState>().ui.lock() {
        ui.transcript = transcript.clone();
        ui.transcribe_ms = transcribe_ms;
    }

    let agy_cancel = Arc::new(AtomicBool::new(false));
    if let Ok(mut guard) = app.state::<BeckState>().active_agy_cancel.lock() {
        *guard = Some(Arc::clone(&agy_cancel));
    }

    let route_result = {
        let state = app.state::<BeckState>();
        router::route_transcript(
            &transcript,
            &state.active_agy_pid,
            &agy_cancel,
            cfg_dir.as_deref(),
            &state.timer,
        )
    };

    if let Ok(mut guard) = app.state::<BeckState>().active_agy_cancel.lock() {
        if guard
            .as_ref()
            .is_some_and(|existing| Arc::ptr_eq(existing, &agy_cancel))
        {
            *guard = None;
        }
    }

    if let Err(ref route_err) = route_result {
        if route_err.kind == RouteErrorKind::Cancelled {
            let route = history::classify_route(predicted_target, predicted_detail);
            let entries = app.state::<BeckState>().history.record(
                &transcript,
                route,
                route_err.kind.as_history_status(),
                Some(&route_err.message),
                Some(route_err.elapsed_ms),
            );
            emit_history_updated(&app, entries);
            return;
        }
    }

    if app.state::<BeckState>().run_gen.load(Ordering::SeqCst) != my_run {
        return;
    }

    let mut started_tts = false;
    match route_result {
        Ok(outcome) => {
            if !(outcome.target == "local" && outcome.detail == "ignored") {
                let route = history::classify_route(&outcome.target, &outcome.detail);
                let entries = app.state::<BeckState>().history.record(
                    &transcript,
                    route,
                    "ok",
                    Some(&outcome.output),
                    Some(outcome.elapsed_ms as u64),
                );
                emit_history_updated(&app, entries);
            }

            if outcome.detail == "volume" || outcome.detail == "macro" {
                refresh_muted_from_system(&app);
            }
            let target_for_tts = outcome.target.clone();
            let output_for_tts = outcome.output.clone();

            update_and_emit(&app, |ui| {
                ui.status = "result".to_string();
                ui.status_text = None;
                ui.target = outcome.target;
                ui.route_detail = outcome.detail;
                ui.output = outcome.output;
                ui.action_ms = Some(outcome.elapsed_ms as u64);
                ui.error = None;
            });

            let tts_cfg = app
                .state::<BeckState>()
                .tts_cfg
                .lock()
                .map(|c| c.clone())
                .unwrap_or_default();

            let should_speak =
                tts_cfg.enabled && (target_for_tts != "local" || tts_cfg.speak_local_actions);
            if !tts_cfg.enabled {
                eprintln!("[tts] skipped speak: disabled in tts.json");
            } else if !should_speak {
                eprintln!(
                    "[tts] skipped speak: target='{target_for_tts}' with speak_local_actions=false"
                );
            } else {
                let spoken = tts::sanitize_for_speech(&output_for_tts, tts_cfg.max_chars);
                if spoken.is_empty() {
                    eprintln!(
                        "[tts] skipped speak: sanitize_for_speech returned empty string (raw_chars={})",
                        output_for_tts.chars().count()
                    );
                } else if app
                    .state::<BeckState>()
                    .tts
                    .speak(&spoken, &tts_cfg.voice, tts_cfg.speed)
                    .is_some()
                {
                    started_tts = true;
                    refresh_escape_shortcut(&app);
                }
            }
        }
        Err(route_err) => {
            let route = history::classify_route(predicted_target, predicted_detail);
            let entries = app.state::<BeckState>().history.record(
                &transcript,
                route,
                route_err.kind.as_history_status(),
                Some(&route_err.message),
                Some(route_err.elapsed_ms),
            );
            emit_history_updated(&app, entries);

            update_and_emit(&app, |ui| {
                ui.status = "error".to_string();
                ui.status_text = None;
                ui.action_ms = Some(route_err.elapsed_ms);
                ui.error = Some(route_err.message);
            });
        }
    }

    if app.state::<BeckState>().run_gen.load(Ordering::SeqCst) == my_run {
        app.state::<BeckState>().busy.store(false, Ordering::SeqCst);
        if started_tts {
            resume_wake_for_speaking(&app);
        } else {
            schedule_wake_resume(&app);
        }
    }
}

fn finish_recording_and_transcribe(app: AppHandle, handle: RecordingHandle) {
    let state = app.state::<BeckState>();
    state.busy.store(true, Ordering::SeqCst);
    let my_run = state.run_gen.fetch_add(1, Ordering::SeqCst) + 1;
    update_and_emit(&app, |ui| {
        ui.status = "transcribing".to_string();
        ui.status_text = None;
        ui.error = None;
    });

    tauri::async_runtime::spawn_blocking(move || {
        let wav_path = match handle.stop() {
            Ok(path) => path,
            Err(err) => {
                let state = app.state::<BeckState>();
                if state.run_gen.load(Ordering::SeqCst) == my_run {
                    update_and_emit(&app, |ui| {
                        ui.status = "error".to_string();
                        ui.error = Some(err);
                    });
                    state.busy.store(false, Ordering::SeqCst);
                    schedule_wake_resume(&app);
                }
                return;
            }
        };

        let transcribe_res = {
            let state = app.state::<BeckState>();
            match state.worker.lock() {
                Ok(mut slot) => router::transcribe_with_worker(&mut slot, &wav_path),
                Err(_) => Err("Failed to lock Whisper worker".to_string()),
            }
        };
        let _ = fs::remove_file(&wav_path);

        if app.state::<BeckState>().run_gen.load(Ordering::SeqCst) != my_run {
            return;
        }

        let (transcript, transcribe_ms) = match transcribe_res {
            Ok(res) => res,
            Err(err) => {
                update_and_emit(&app, |ui| {
                    ui.status = "error".to_string();
                    ui.worker_ready = false;
                    ui.error = Some(err);
                });
                app.state::<BeckState>().busy.store(false, Ordering::SeqCst);
                schedule_wake_resume(&app);
                return;
            }
        };

        if let Ok(mut ui) = app.state::<BeckState>().ui.lock() {
            ui.worker_ready = true;
        }

        execute_transcript_for_run(app, my_run, transcript, Some(transcribe_ms as u64));
    });
}

fn cancel_no_speech_session(app: AppHandle, session_id: u64) {
    let Some(handle) = take_active_recorder(&app, Some(session_id)) else {
        return;
    };

    let state = app.state::<BeckState>();
    state.run_gen.fetch_add(1, Ordering::SeqCst);
    state.busy.store(false, Ordering::SeqCst);
    update_and_emit(&app, |ui| {
        ui.status = "idle".to_string();
        ui.status_text = None;
        ui.error = None;
    });

    // Drop cpal stream completely before resuming wake_word.py.
    handle.stop_and_discard();
    schedule_wake_resume(&app);
}

fn spawn_silence_watcher(
    app: AppHandle,
    session_id: u64,
    monitor: RecordingMonitor,
    pre_armed: bool,
) {
    const SPEECH_DIP_RESET_MS: u64 = 250;

    tauri::async_runtime::spawn_blocking(move || {
        let started = Instant::now();
        let mut last_audio_tick = started;
        let mut speech_ms: u64 = if pre_armed { MIN_SPEECH_MS } else { 0 };
        let mut quiet_ms_before_arm: u64 = 0;
        let mut speech_armed = pre_armed;
        let mut last_speech_at: Option<Instant> = if pre_armed { Some(started) } else { None };

        loop {
            thread::sleep(Duration::from_millis(30));

            if monitor.is_stopped()
                || app.state::<BeckState>().run_gen.load(Ordering::SeqCst) != session_id
            {
                return;
            }

            let now = Instant::now();

            if let Some(rms) = monitor.take_peak_rms_if_updated() {
                let dt = now.duration_since(last_audio_tick).as_millis() as u64;
                last_audio_tick = now;

                if rms >= SPEECH_RMS_THRESHOLD {
                    speech_ms = speech_ms.saturating_add(dt);
                    quiet_ms_before_arm = 0;
                    last_speech_at = Some(now);
                    if speech_ms >= MIN_SPEECH_MS {
                        speech_armed = true;
                    }
                } else if !speech_armed && speech_ms > 0 {
                    quiet_ms_before_arm = quiet_ms_before_arm.saturating_add(dt);
                    if quiet_ms_before_arm > SPEECH_DIP_RESET_MS {
                        speech_ms = 0;
                        quiet_ms_before_arm = 0;
                    }
                }
            }

            let elapsed_ms = started.elapsed().as_millis() as u64;

            if elapsed_ms >= MAX_RECORDING_MS {
                if speech_armed {
                    if let Some(handle) = take_active_recorder(&app, Some(session_id)) {
                        finish_recording_and_transcribe(app, handle);
                    }
                } else {
                    cancel_no_speech_session(app, session_id);
                }
                return;
            }

            if !speech_armed && elapsed_ms >= NO_SPEECH_TIMEOUT_MS {
                cancel_no_speech_session(app, session_id);
                return;
            }

            if speech_armed {
                if let Some(last) = last_speech_at {
                    if now.duration_since(last).as_millis() as u64 >= TRAILING_SILENCE_MS {
                        if let Some(handle) = take_active_recorder(&app, Some(session_id)) {
                            finish_recording_and_transcribe(app, handle);
                        }
                        return;
                    }
                }
            }
        }
    });
}

fn begin_listening_internal(app: AppHandle, pre_roll_16k: Option<Vec<i16>>) {
    let state = app.state::<BeckState>();
    if state
        .busy
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }

    if state.recorder.lock().map(|r| r.is_some()).unwrap_or(true) {
        state.busy.store(false, Ordering::SeqCst);
        return;
    }

    state.tts.stop_speaking();
    stop_barge_in_monitor(&app);
    if state.timer.is_finished() {
        let _ = state.timer.dismiss();
    }
    state.wakeword.cancel_pending_resume();
    let my_run = state.run_gen.fetch_add(1, Ordering::SeqCst) + 1;
    update_and_emit(&app, |ui| {
        ui.status = "listening".to_string();
        ui.status_text = None;
        ui.transcript.clear();
        ui.output.clear();
        ui.target.clear();
        ui.route_detail.clear();
        ui.transcribe_ms = None;
        ui.action_ms = None;
        ui.error = None;
        ui.speaking = false;
    });

    // Pause wake word stream (if active) and start microphone capture off the main UI thread.
    tauri::async_runtime::spawn_blocking(move || {
        app.state::<BeckState>()
            .wakeword
            .pause_and_wait(Duration::from_millis(400));

        if app.state::<BeckState>().run_gen.load(Ordering::SeqCst) != my_run {
            return;
        }

        let pre_roll = pre_roll_16k.unwrap_or_default();
        let pre_armed = !pre_roll.is_empty();
        let start_res = if pre_armed {
            audio::start_recording_with_preroll(pre_roll)
        } else {
            audio::start_recording()
        };

        match start_res {
            Ok(handle) => {
                let state = app.state::<BeckState>();
                if state.run_gen.load(Ordering::SeqCst) != my_run {
                    handle.stop_and_discard();
                    schedule_wake_resume(&app);
                    return;
                }
                let monitor = handle.monitor();
                let stale_prev = state
                    .recorder
                    .lock()
                    .ok()
                    .and_then(|mut recorder| recorder.replace((my_run, handle)));
                if let Some((_, prev_handle)) = stale_prev {
                    prev_handle.stop_and_discard();
                }
                state.busy.store(false, Ordering::SeqCst);
                spawn_silence_watcher(app.clone(), my_run, monitor, pre_armed);
            }
            Err(err) => {
                let state = app.state::<BeckState>();
                if state.run_gen.load(Ordering::SeqCst) == my_run {
                    update_and_emit(&app, |ui| {
                        ui.status = "error".to_string();
                        ui.error = Some(err);
                    });
                    state.busy.store(false, Ordering::SeqCst);
                    schedule_wake_resume(&app);
                }
            }
        }
    });
}

fn toggle_recording_internal(app: AppHandle) {
    if let Some(handle) = take_active_recorder(&app, None) {
        finish_recording_and_transcribe(app, handle);
        return;
    }

    // Pressing the activation hotkey while in `thinking` cancels the in-flight agy call
    // and transitions immediately to `listening`.
    let is_thinking = app
        .state::<BeckState>()
        .ui
        .lock()
        .map(|ui| ui.status == "thinking")
        .unwrap_or(false);
    if is_thinking {
        let state = app.state::<BeckState>();
        state.run_gen.fetch_add(1, Ordering::SeqCst);
        abort_active_agy(&app, false);
        state.busy.store(false, Ordering::SeqCst);
    }

    begin_listening_internal(app, None);
}

fn toggle_window_visibility(app: &AppHandle) {
    let visible = is_pill_window_visible(app);
    if visible {
        let state = app.state::<BeckState>();
        let ui_active = state
            .ui
            .lock()
            .map(|ui| ui.status != "idle")
            .unwrap_or(false);
        if ui_active {
            dismiss_internal(app);
        }
        let app_handle = app.clone();
        let _ = app.run_on_main_thread(move || {
            let state = app_handle.state::<BeckState>();
            state.cursor_ignored.store(true, Ordering::SeqCst);
            if let Some(window) = app_handle.get_webview_window("main") {
                let _ = window.set_ignore_cursor_events(true);
                let _ = window.hide();
            }
            sync_tray_state_on_main(&app_handle);
        });
    } else {
        let state = app.state::<BeckState>();
        let ui_idle = state
            .ui
            .lock()
            .map(|ui| ui.status == "idle")
            .unwrap_or(true);
        if ui_idle && state.timer.is_active() {
            let app_handle = app.clone();
            let _ = app.run_on_main_thread(move || {
                let state = app_handle.state::<BeckState>();
                state.cursor_ignored.store(false, Ordering::SeqCst);
                if let Some(window) = app_handle.get_webview_window("main") {
                    let (w, h) = state
                        .compact_bounds
                        .lock()
                        .map(|b| *b)
                        .unwrap_or((COMPACT_TIMER_DEFAULT_WIDTH, COMPACT_TIMER_DEFAULT_HEIGHT));
                    position_pill_with_size(&window, w, h);
                    let _ = window.set_ignore_cursor_events(false);
                    let _ = window.show();
                    let _ = window.set_focus();
                }
                sync_tray_state_on_main(&app_handle);
            });
        } else {
            toggle_recording_internal(app.clone());
            let app_handle = app.clone();
            let _ = app.run_on_main_thread(move || {
                if let Some(window) = app_handle.get_webview_window("main") {
                    let _ = window.set_focus();
                }
                sync_tray_state_on_main(&app_handle);
            });
        }
    }
}

fn toggle_listening_action(app: &AppHandle) {
    let state = app.state::<BeckState>();
    let wakeword_enabled = is_wakeword_enabled(&state);
    let cfg_dir = state.config_dir.lock().ok().and_then(|g| g.clone());

    if wakeword_enabled {
        let next_cfg = state.wakeword_cfg.lock().ok().map(|mut cfg| {
            cfg.enabled = false;
            cfg.clone()
        });
        if let (Some(dir), Some(cfg)) = (cfg_dir, next_cfg) {
            if let Err(err) = wakeword::save_wakeword_config(&dir, &cfg) {
                eprintln!("Failed to save wakeword.json: {err}");
            }
        }
        let app_for_stop = app.clone();
        tauri::async_runtime::spawn_blocking(move || {
            app_for_stop.state::<BeckState>().wakeword.stop(false);
        });
        let recording_or_listening = state
            .ui
            .lock()
            .map(|ui| ui.status == "listening")
            .unwrap_or(false)
            || state.recorder.lock().map(|r| r.is_some()).unwrap_or(false);
        if recording_or_listening {
            dismiss_internal(app);
        }
    } else {
        let next_cfg = state.wakeword_cfg.lock().ok().map(|mut cfg| {
            cfg.enabled = true;
            cfg.clone()
        });
        if let (Some(dir), Some(cfg)) = (cfg_dir, next_cfg) {
            if let Err(err) = wakeword::save_wakeword_config(&dir, &cfg) {
                eprintln!("Failed to save wakeword.json: {err}");
            }
            start_wakeword_worker_async(app.clone(), dir, cfg);
        }
    }

    sync_tray_state(app);
    emit_settings_updated(app);
}

fn toggle_mute_action(app: &AppHandle) {
    let current = refresh_muted_from_system(app);
    let next_muted = !current;
    match win32::set_master_mute(next_muted) {
        Ok(()) => {
            app.state::<BeckState>()
                .muted
                .store(next_muted, Ordering::SeqCst);
        }
        Err(err) => {
            eprintln!("Failed to toggle system mute from tray: {err}");
        }
    }
    sync_tray_state(app);
}

#[tauri::command]
fn get_settings(app: AppHandle) -> SettingsPayload {
    build_settings_payload(&app)
}

#[tauri::command]
fn update_wakeword_enabled(app: AppHandle, enabled: bool) -> Result<SettingsPayload, String> {
    let state = app.state::<BeckState>();
    let cfg_dir = state
        .config_dir
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .ok_or_else(|| "Config directory not initialized".to_string())?;

    let next_cfg = state
        .wakeword_cfg
        .lock()
        .map_err(|_| "Failed to lock wakeword config".to_string())
        .map(|mut cfg| {
            cfg.enabled = enabled;
            cfg.clone()
        })?;

    wakeword::save_wakeword_config(&cfg_dir, &next_cfg)?;

    if enabled {
        start_wakeword_worker_async(app.clone(), cfg_dir, next_cfg);
    } else {
        let app_for_stop = app.clone();
        tauri::async_runtime::spawn_blocking(move || {
            app_for_stop.state::<BeckState>().wakeword.stop(false);
        });
        let recording_or_listening = state
            .ui
            .lock()
            .map(|ui| ui.status == "listening")
            .unwrap_or(false)
            || state.recorder.lock().map(|r| r.is_some()).unwrap_or(false);
        if recording_or_listening {
            dismiss_internal(&app);
        }
    }

    sync_tray_state(&app);
    emit_settings_updated(&app);
    Ok(build_settings_payload(&app))
}

#[tauri::command]
fn update_tts_settings(
    app: AppHandle,
    enabled: bool,
    voice: String,
    speed: f32,
    speak_local_actions: bool,
    voice_barge_in: bool,
) -> Result<SettingsPayload, String> {
    let state = app.state::<BeckState>();
    let cfg_dir = state
        .config_dir
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .ok_or_else(|| "Config directory not initialized".to_string())?;

    let (was_enabled, next_cfg) = state
        .tts_cfg
        .lock()
        .map_err(|_| "Failed to lock TTS config".to_string())
        .map(|mut cfg| {
            let prev = cfg.enabled;
            let sanitized = tts::sanitize_config(TtsConfig {
                enabled,
                voice,
                speed,
                max_chars: cfg.max_chars,
                speak_local_actions,
                voice_barge_in,
            });
            *cfg = sanitized.clone();
            (prev, sanitized)
        })?;

    tts::save_tts_config(&cfg_dir, &next_cfg)?;

    if !next_cfg.voice_barge_in || !next_cfg.enabled {
        stop_barge_in_monitor(&app);
    } else if state.tts.is_speaking() {
        let sid = state.tts.current_session_id();
        start_barge_in_monitor_if_enabled(&app, sid);
    }

    if next_cfg.enabled && !was_enabled {
        start_tts_worker_async(app.clone(), cfg_dir, next_cfg);
    } else if !next_cfg.enabled && was_enabled {
        let app_for_stop = app.clone();
        tauri::async_runtime::spawn_blocking(move || {
            app_for_stop.state::<BeckState>().tts.shutdown(false);
            stop_barge_in_monitor(&app_for_stop);
            set_speaking_state(&app_for_stop, false);
            refresh_escape_shortcut(&app_for_stop);
            schedule_wake_resume(&app_for_stop);
        });
    }

    emit_settings_updated(&app);
    Ok(build_settings_payload(&app))
}

#[tauri::command]
fn update_autostart_enabled(app: AppHandle, enabled: bool) -> Result<SettingsPayload, String> {
    #[cfg(debug_assertions)]
    {
        let _ = (app, enabled);
        Err("Launch at Startup is only available in release builds".to_string())
    }
    #[cfg(not(debug_assertions))]
    {
        let manager = app.autolaunch();
        if enabled {
            let _ = manager.disable();
            manager
                .enable()
                .map_err(|e| format!("Failed to enable Launch at Startup: {e}"))?;
        } else {
            manager
                .disable()
                .map_err(|e| format!("Failed to disable Launch at Startup: {e}"))?;
        }
        emit_settings_updated(&app);
        Ok(build_settings_payload(&app))
    }
}

#[tauri::command]
fn get_macros(app: AppHandle) -> MacrosPayload {
    let cfg_dir = app
        .state::<BeckState>()
        .config_dir
        .lock()
        .ok()
        .and_then(|g| g.clone());
    let path = cfg_dir
        .as_deref()
        .map(|d| macros::macros_file_path(d).to_string_lossy().to_string())
        .unwrap_or_default();
    let cfg = macros::load_macros(cfg_dir.as_deref());
    let list = cfg.macros.iter().map(macros::MacroDef::to_view).collect();
    MacrosPayload { path, macros: list }
}

#[tauri::command]
fn open_macros_file(app: AppHandle) -> Result<(), String> {
    let cfg_dir = app
        .state::<BeckState>()
        .config_dir
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .ok_or_else(|| "Config directory not initialized".to_string())?;
    let path = macros::ensure_default_macros(&cfg_dir)?;
    app.opener()
        .open_path(path.to_string_lossy().to_string(), None::<&str>)
        .map_err(|e| format!("Failed to open macros.json: {e}"))
}

#[tauri::command]
fn open_config_folder(app: AppHandle) -> Result<(), String> {
    let cfg_dir = app
        .state::<BeckState>()
        .config_dir
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .ok_or_else(|| "Config directory not initialized".to_string())?;
    app.opener()
        .open_path(cfg_dir.to_string_lossy().to_string(), None::<&str>)
        .map_err(|e| format!("Failed to open config folder: {e}"))
}

#[tauri::command]
fn run_macro_by_name(app: AppHandle, name: String) -> Result<(), String> {
    let state = app.state::<BeckState>();
    let cfg_dir = state.config_dir.lock().ok().and_then(|g| g.clone());
    let cfg = macros::load_macros(cfg_dir.as_deref());
    let macro_def = cfg
        .macros
        .into_iter()
        .find(|m| m.name.eq_ignore_ascii_case(name.trim()))
        .ok_or_else(|| format!("Macro '{name}' not found"))?;

    let transcript = macro_def
        .triggers
        .first()
        .cloned()
        .unwrap_or_else(|| macro_def.name.clone());

    if state.busy.load(Ordering::SeqCst) {
        return Err("Beck is currently busy".to_string());
    }

    if let Some(handle) = take_active_recorder(&app, None) {
        handle.stop_and_discard();
    }
    state.tts.stop_speaking();
    stop_barge_in_monitor(&app);
    state.wakeword.cancel_pending_resume();
    state.busy.store(true, Ordering::SeqCst);
    let my_run = state.run_gen.fetch_add(1, Ordering::SeqCst) + 1;

    update_and_emit(&app, |ui| {
        ui.status = "running".to_string();
        ui.status_text = Some(format!("Running {}…", macro_def.name));
        ui.transcript = transcript.clone();
        ui.output.clear();
        ui.target = "local".to_string();
        ui.route_detail = "macro".to_string();
        ui.transcribe_ms = None;
        ui.action_ms = None;
        ui.error = None;
        ui.speaking = false;
    });

    let app_for_run = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        execute_transcript_for_run(app_for_run, my_run, transcript, None);
    });

    Ok(())
}

#[tauri::command]
fn hide_settings_window(app: AppHandle) {
    if let Some(window) = app.get_webview_window(SETTINGS_WINDOW_LABEL) {
        let _ = window.hide();
    }
}

#[tauri::command]
fn get_history(state: State<'_, BeckState>) -> Vec<HistoryEntry> {
    state.history.list()
}

#[tauri::command]
fn clear_history(app: AppHandle) {
    let entries = app.state::<BeckState>().history.clear();
    emit_history_updated(&app, entries);
}

#[tauri::command]
fn hide_history_window(app: AppHandle) {
    if let Some(window) = app.get_webview_window(HISTORY_WINDOW_LABEL) {
        let _ = window.hide();
    }
}

#[tauri::command]
fn rerun_command(app: AppHandle, id: u64) -> Result<(), String> {
    let transcript = app
        .state::<BeckState>()
        .history
        .find_transcript(id)
        .ok_or_else(|| format!("History entry #{id} not found"))?;

    let state = app.state::<BeckState>();
    if state.busy.load(Ordering::SeqCst) {
        return Err("Beck is currently busy".to_string());
    }

    if let Some(handle) = take_active_recorder(&app, None) {
        handle.stop_and_discard();
    }
    state.tts.stop_speaking();
    stop_barge_in_monitor(&app);
    state.wakeword.cancel_pending_resume();
    state.busy.store(true, Ordering::SeqCst);
    let my_run = state.run_gen.fetch_add(1, Ordering::SeqCst) + 1;

    update_and_emit(&app, |ui| {
        ui.status = "running".to_string();
        ui.status_text = Some("Re-running…".to_string());
        ui.transcript = transcript.clone();
        ui.output.clear();
        ui.target.clear();
        ui.route_detail.clear();
        ui.transcribe_ms = None;
        ui.action_ms = None;
        ui.error = None;
        ui.speaking = false;
    });

    let app_for_run = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        execute_transcript_for_run(app_for_run, my_run, transcript, None);
    });

    Ok(())
}

#[tauri::command]
fn get_state(state: State<'_, BeckState>) -> UiState {
    state.ui.lock().map(|ui| ui.clone()).unwrap_or_default()
}

#[tauri::command]
fn toggle_recording(app: AppHandle) {
    toggle_recording_internal(app);
}

#[tauri::command]
fn dismiss(app: AppHandle) {
    dismiss_internal(&app);
}

#[tauri::command]
fn get_timer_state(state: State<'_, BeckState>) -> TimerStatePayload {
    state.timer.snapshot()
}

#[tauri::command]
fn dismiss_timer(app: AppHandle) {
    let state = app.state::<BeckState>();
    if state.timer.is_finished() {
        state.tts.stop_speaking();
        stop_barge_in_monitor(&app);
    }
    let _ = state.timer.dismiss();
}

#[tauri::command]
fn pause_timer(app: AppHandle) {
    let _ = app.state::<BeckState>().timer.pause();
}

#[tauri::command]
fn resume_timer(app: AppHandle) {
    let _ = app.state::<BeckState>().timer.resume();
}

#[tauri::command]
fn cancel_timer(app: AppHandle) {
    let state = app.state::<BeckState>();
    if state.timer.is_finished() {
        state.tts.stop_speaking();
        stop_barge_in_monitor(&app);
    }
    let _ = state.timer.cancel();
}

#[tauri::command]
fn set_pill_bounds(app: AppHandle, width: f64, height: f64) {
    if !width.is_finite() || !height.is_finite() || width <= 0.0 || height <= 0.0 {
        return;
    }
    let clamped_w = width.clamp(120.0, ASSISTANT_WINDOW_WIDTH);
    let clamped_h = height.clamp(36.0, ASSISTANT_WINDOW_HEIGHT);
    let state = app.state::<BeckState>();
    if let Ok(mut bounds) = state.compact_bounds.lock() {
        *bounds = (clamped_w, clamped_h);
    }

    let app_for_resize = app.clone();
    let _ = app.run_on_main_thread(move || {
        let state = app_for_resize.state::<BeckState>();
        let ui_idle = state
            .ui
            .lock()
            .map(|ui| ui.status == "idle")
            .unwrap_or(true);
        if ui_idle && state.timer.is_active() {
            if let Some(window) = app_for_resize.get_webview_window("main") {
                position_pill_with_size(&window, clamped_w, clamped_h);
            }
        }
    });
}

#[tauri::command]
fn set_hovered(app: AppHandle, hovered: bool) {
    let state = app.state::<BeckState>();
    state.hovered.store(hovered, Ordering::SeqCst);
    if hovered {
        state.dismiss_gen.fetch_add(1, Ordering::SeqCst);
    } else {
        let delay = state
            .ui
            .lock()
            .ok()
            .and_then(|ui| auto_dismiss_delay_ms(&ui));
        if let Some(delay_ms) = delay {
            schedule_auto_dismiss(&app, delay_ms);
        }
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let alt_space = Shortcut::new(Some(Modifiers::ALT), Code::Space);
    let esc_key = escape_shortcut();

    let app = tauri::Builder::default()
        .manage(BeckState::default())
        .plugin(tauri_plugin_autostart::init(
            MacosLauncher::LaunchAgent,
            None,
        ))
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(move |app, shortcut, event| {
                    if event.state() != ShortcutState::Pressed {
                        return;
                    }
                    if shortcut == &alt_space {
                        toggle_recording_internal(app.clone());
                    } else if shortcut == &esc_key {
                        let state = app.state::<BeckState>();
                        let ui_idle = state
                            .ui
                            .lock()
                            .map(|ui| ui.status == "idle")
                            .unwrap_or(true);
                        if ui_idle && state.timer.is_finished() {
                            state.tts.stop_speaking();
                            stop_barge_in_monitor(app);
                            let _ = state.timer.dismiss();
                        } else {
                            dismiss_internal(app);
                        }
                    }
                })
                .build(),
        )
        .plugin(tauri_plugin_opener::init())
        .on_window_event(|window, event| {
            if window.label() == HISTORY_WINDOW_LABEL {
                match event {
                    WindowEvent::CloseRequested { api, .. } => {
                        api.prevent_close();
                        let _ = window.hide();
                    }
                    WindowEvent::Focused(false) => {
                        let _ = window.hide();
                    }
                    _ => {}
                }
            } else if window.label() == SETTINGS_WINDOW_LABEL {
                if let WindowEvent::CloseRequested { api, .. } = event {
                    api.prevent_close();
                    let _ = window.hide();
                }
            } else if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                dismiss_internal(window.app_handle());
            }
        })
        .setup(move |app| {
            let handle = app.handle();

            if let Some(window) = app.get_webview_window("main") {
                #[cfg(windows)]
                if let Ok(hwnd) = window.hwnd() {
                    win32::apply_no_activate(hwnd.0 as isize);
                }
                position_pill(&window);
                let _ = window.set_ignore_cursor_events(true);
            }

            if let Some(window) = app.get_webview_window(HISTORY_WINDOW_LABEL) {
                position_history_window(&window);
            } else {
                eprintln!("[history] setup: pre-configured window '{HISTORY_WINDOW_LABEL}' not found");
            }

            if let Some(window) = app.get_webview_window(SETTINGS_WINDOW_LABEL) {
                position_settings_window(&window);
            } else {
                eprintln!("[settings] setup: pre-configured window '{SETTINGS_WINDOW_LABEL}' not found");
            }

            let mut initial_wake_enabled = false;
            if let Ok(cfg_dir) = app.path().app_config_dir() {
                if let Err(err) = router::ensure_default_shortcuts(&cfg_dir) {
                    eprintln!("Failed to initialize shortcuts.json: {err}");
                }
                if let Err(err) = macros::ensure_default_macros(&cfg_dir) {
                    eprintln!("[macros] Failed to initialize macros.json: {err}");
                }
                app.state::<BeckState>().history.load(&cfg_dir);
                let desktop = app.path().desktop_dir().ok();
                let documents = app.path().document_dir().ok();
                if let Err(err) = mcp::ensure_default_mcp_profiles(
                    &cfg_dir,
                    desktop.as_deref(),
                    documents.as_deref(),
                ) {
                    eprintln!("Failed to initialize MCP profiles: {err}");
                }

                let ww_cfg = wakeword::ensure_default_wakeword_config(&cfg_dir);
                initial_wake_enabled = ww_cfg.enabled;
                if let Ok(mut slot) = app.state::<BeckState>().wakeword_cfg.lock() {
                    *slot = ww_cfg.clone();
                }

                let tts_cfg = tts::ensure_default_tts_config(&cfg_dir);
                if let Ok(mut slot) = app.state::<BeckState>().tts_cfg.lock() {
                    *slot = tts_cfg.clone();
                }

                if let Ok(mut slot) = app.state::<BeckState>().config_dir.lock() {
                    *slot = Some(cfg_dir.clone());
                }
                if ww_cfg.enabled {
                    start_wakeword_worker_async(handle.clone(), cfg_dir.clone(), ww_cfg);
                }
                if tts_cfg.enabled {
                    start_tts_worker_async(handle.clone(), cfg_dir, tts_cfg);
                }
            }

            #[cfg(not(debug_assertions))]
            {
                let manager = app.autolaunch();
                if manager.is_enabled().unwrap_or(false) {
                    // Refresh the Registry path so any stale target\debug entry is replaced
                    // with the current release executable.
                    let _ = manager.disable();
                    if let Err(err) = manager.enable() {
                        eprintln!("[autostart] Failed to refresh startup entry: {err}");
                    }
                }
            }

            let initial_muted = win32::is_master_muted().unwrap_or(false);
            let state = app.state::<BeckState>();
            state.muted.store(initial_muted, Ordering::SeqCst);
            let initial_tray_kind = if initial_muted {
                TrayIconKind::Muted
            } else {
                TrayIconKind::Idle
            };
            state
                .tray_icon_kind
                .store(initial_tray_kind as u8, Ordering::SeqCst);

            let toggle_visibility_item =
                MenuItemBuilder::with_id("toggle_visibility", "Show Beck").build(app)?;
            let toggle_listening_item = MenuItemBuilder::with_id(
                "toggle_listening",
                if initial_wake_enabled {
                    "Pause Listening"
                } else {
                    "Resume Listening"
                },
            )
            .build(app)?;
            let toggle_mute_item = MenuItemBuilder::with_id(
                "toggle_mute",
                if initial_muted { "Unmute" } else { "Mute" },
            )
            .build(app)?;
            let history_item = MenuItemBuilder::with_id("history", "History").build(app)?;
            let settings_item = MenuItemBuilder::with_id("settings", "Settings").build(app)?;
            let quit_item = MenuItemBuilder::with_id("quit", "Quit").build(app)?;

            let tray_menu = MenuBuilder::new(app)
                .item(&toggle_visibility_item)
                .item(&toggle_listening_item)
                .item(&toggle_mute_item)
                .item(&history_item)
                .item(&settings_item)
                .separator()
                .item(&quit_item)
                .build()?;

            if let Ok(mut slot) = state.tray_menu.lock() {
                *slot = Some(TrayMenuHandles {
                    toggle_visibility: toggle_visibility_item,
                    toggle_listening: toggle_listening_item,
                    toggle_mute: toggle_mute_item,
                });
            }

            let tray_builder = TrayIconBuilder::with_id(TRAY_ICON_ID)
                .icon(initial_tray_kind.image())
                .tooltip(initial_tray_kind.tooltip())
                .menu(&tray_menu)
                .show_menu_on_left_click(false)
                .on_menu_event(move |app, event| match event.id().as_ref() {
                    "toggle_visibility" => toggle_window_visibility(app),
                    "toggle_listening" => toggle_listening_action(app),
                    "toggle_mute" => toggle_mute_action(app),
                    "history" => toggle_history_window(app),
                    "settings" => toggle_settings_window(app),
                    "quit" => {
                        shutdown_worker(app);
                        app.exit(0);
                    }
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| match event {
                    TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } => {
                        toggle_window_visibility(tray.app_handle());
                    }
                    TrayIconEvent::Click {
                        button: MouseButton::Right,
                        button_state: MouseButtonState::Down,
                        ..
                    } => {
                        let app_handle = tray.app_handle();
                        refresh_muted_from_system(app_handle);
                        sync_tray_state_on_main(app_handle);
                    }
                    _ => {}
                });

            tray_builder.build(app)?;

            match handle.global_shortcut().register(alt_space) {
                Ok(()) => {
                    update_and_emit(handle, |ui| {
                        ui.shortcut_registered = true;
                    });
                }
                Err(err) => {
                    update_and_emit(handle, |ui| {
                        ui.shortcut_registered = false;
                        ui.status = "error".to_string();
                        ui.error = Some(format!(
                            "Failed to register Alt+Space shortcut (another app may own it): {err}"
                        ));
                    });
                }
            }

            let app_for_timer_state = handle.clone();
            let app_for_timer_done = handle.clone();
            app.state::<BeckState>().timer.init(
                move |payload| emit_timer_state(&app_for_timer_state, payload),
                move |label| handle_timer_finished(&app_for_timer_done, label),
            );

            prewarm_worker(handle.clone());
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_state,
            toggle_recording,
            dismiss,
            set_hovered,
            get_timer_state,
            dismiss_timer,
            pause_timer,
            resume_timer,
            cancel_timer,
            set_pill_bounds,
            get_history,
            clear_history,
            rerun_command,
            hide_history_window,
            get_settings,
            update_wakeword_enabled,
            update_tts_settings,
            update_autostart_enabled,
            get_macros,
            open_macros_file,
            open_config_folder,
            run_macro_by_name,
            hide_settings_window
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application");

    app.run(|app_handle, event| {
        if let RunEvent::Exit = event {
            shutdown_worker(app_handle);
        }
    });
}
