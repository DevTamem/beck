mod audio;
mod macros;
mod mcp;
mod router;
mod timer;
mod tts;
mod wakeword;
mod win32;

use audio::{
    RecordingHandle, RecordingMonitor, MAX_RECORDING_MS, MIN_SPEECH_MS, NO_SPEECH_TIMEOUT_MS,
    SPEECH_RMS_THRESHOLD, TRAILING_SILENCE_MS,
};
use router::WhisperWorker;
use timer::{TimerManager, TimerStatePayload};
use tts::{TtsConfig, TtsEventKind, TtsManager};
use wakeword::{WakeWordConfig, WakeWordManager};
use serde::Serialize;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};
use tauri::menu::{CheckMenuItemBuilder, MenuBuilder, MenuItemBuilder};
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
    Thinking = 2,
}

impl TrayIconKind {
    fn from_status(status: &str) -> Self {
        match status {
            "listening" => Self::Listening,
            "transcribing" | "thinking" | "running" => Self::Thinking,
            _ => Self::Idle,
        }
    }

    fn image(self) -> tauri::image::Image<'static> {
        match self {
            Self::Idle => tauri::include_image!("icons/tray/tray-idle.png"),
            Self::Listening => tauri::include_image!("icons/tray/tray-listening.png"),
            Self::Thinking => tauri::include_image!("icons/tray/tray-thinking.png"),
        }
    }
}

fn sync_tray_icon(app: &AppHandle, status: &str) {
    let target = TrayIconKind::from_status(status);
    let state = app.state::<BeckState>();
    let prev = state.tray_icon_kind.swap(target as u8, Ordering::SeqCst);
    if prev == target as u8 {
        return;
    }

    let Some(tray) = app.tray_by_id(TRAY_ICON_ID) else {
        state.tray_icon_kind.store(prev, Ordering::SeqCst);
        eprintln!("Failed to swap tray icon: tray handle '{TRAY_ICON_ID}' not available");
        return;
    };

    if let Err(err) = tray.set_icon(Some(target.image())) {
        state.tray_icon_kind.store(prev, Ordering::SeqCst);
        eprintln!("Failed to set tray icon to {target:?}: {err}");
    }
}

const ASSISTANT_WINDOW_WIDTH: f64 = 520.0;
const ASSISTANT_WINDOW_HEIGHT: f64 = 420.0;
const COMPACT_TIMER_DEFAULT_WIDTH: f64 = 240.0;
const COMPACT_TIMER_DEFAULT_HEIGHT: f64 = 52.0;

struct BeckState {
    ui: Mutex<UiState>,
    recorder: Mutex<Option<(u64, RecordingHandle)>>,
    worker: Mutex<Option<WhisperWorker>>,
    active_agy_pid: Mutex<Option<u32>>,
    config_dir: Mutex<Option<PathBuf>>,
    wakeword: WakeWordManager,
    wakeword_cfg: Mutex<WakeWordConfig>,
    tts: TtsManager,
    tts_cfg: Mutex<TtsConfig>,
    timer: TimerManager,
    compact_bounds: Mutex<(f64, f64)>,
    busy: AtomicBool,
    hovered: AtomicBool,
    cursor_ignored: AtomicBool,
    escape_registered: AtomicBool,
    tray_icon_kind: AtomicU8,
    dismiss_gen: AtomicU64,
    run_gen: AtomicU64,
}

impl Default for BeckState {
    fn default() -> Self {
        Self {
            ui: Mutex::new(UiState::default()),
            recorder: Mutex::new(None),
            worker: Mutex::new(None),
            active_agy_pid: Mutex::new(None),
            config_dir: Mutex::new(None),
            wakeword: WakeWordManager::default(),
            wakeword_cfg: Mutex::new(WakeWordConfig::default()),
            tts: TtsManager::default(),
            tts_cfg: Mutex::new(TtsConfig::default()),
            timer: TimerManager::default(),
            compact_bounds: Mutex::new((COMPACT_TIMER_DEFAULT_WIDTH, COMPACT_TIMER_DEFAULT_HEIGHT)),
            busy: AtomicBool::new(false),
            hovered: AtomicBool::new(false),
            cursor_ignored: AtomicBool::new(true),
            escape_registered: AtomicBool::new(false),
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

        sync_tray_icon(&app_for_emit, &payload.status);

        if !want_visible && !state.cursor_ignored.swap(true, Ordering::SeqCst) {
            if let Some(window) = app_for_emit.get_webview_window("main") {
                let _ = window.set_ignore_cursor_events(true);
                let _ = window.hide();
            }
        }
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
        if still_enabled
            && !state.busy.load(Ordering::SeqCst)
            && !is_recording
            && !state.tts.is_speaking()
        {
            state.wakeword.resume_now();
        }
    });
}

fn handle_wake_trigger(app: AppHandle) {
    let state = app.state::<BeckState>();
    if state.busy.load(Ordering::SeqCst) {
        return;
    }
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
    if !is_idle || has_recorder {
        return;
    }

    // Ensure the Python mic stream is fully closed before starting cpal capture.
    state.wakeword.pause_and_wait(Duration::from_millis(400));
    toggle_recording_internal(app);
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

fn handle_tts_event(app: AppHandle, event: TtsEventKind) {
    match event {
        TtsEventKind::Ready => {}
        TtsEventKind::Speaking => {
            set_speaking_state(&app, true);
            refresh_escape_shortcut(&app);
        }
        TtsEventKind::Done | TtsEventKind::Stopped | TtsEventKind::Error => {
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
                ui.worker_ready = true;
                ui.transcript = transcript.clone();
                ui.transcribe_ms = Some(transcribe_ms as u64);
                ui.action_ms = None;
                ui.target = predicted_target.to_string();
                ui.route_detail = predicted_detail.to_string();
                ui.error = None;
            });
        } else if let Ok(mut ui) = app.state::<BeckState>().ui.lock() {
            ui.worker_ready = true;
            ui.transcript = transcript.clone();
            ui.transcribe_ms = Some(transcribe_ms as u64);
        }

        let route_result = {
            let state = app.state::<BeckState>();
            router::route_transcript(
                &transcript,
                &state.active_agy_pid,
                cfg_dir.as_deref(),
                &state.timer,
            )
        };

        if app.state::<BeckState>().run_gen.load(Ordering::SeqCst) != my_run {
            return;
        }

        let mut started_tts = false;
        match route_result {
            Ok(outcome) => {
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
                    {
                        started_tts = true;
                        refresh_escape_shortcut(&app);
                    }
                }
            }
            Err(err) => {
                update_and_emit(&app, |ui| {
                    ui.status = "error".to_string();
                    ui.status_text = None;
                    ui.error = Some(err);
                });
            }
        }

        if app.state::<BeckState>().run_gen.load(Ordering::SeqCst) == my_run {
            app.state::<BeckState>().busy.store(false, Ordering::SeqCst);
            if !started_tts {
                schedule_wake_resume(&app);
            }
        }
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

fn spawn_silence_watcher(app: AppHandle, session_id: u64, monitor: RecordingMonitor) {
    const SPEECH_DIP_RESET_MS: u64 = 250;

    tauri::async_runtime::spawn_blocking(move || {
        let started = Instant::now();
        let mut last_tick = started;
        let mut speech_ms: u64 = 0;
        let mut quiet_ms_before_arm: u64 = 0;
        let mut speech_armed = false;
        let mut last_speech_at: Option<Instant> = None;

        loop {
            thread::sleep(Duration::from_millis(30));

            if monitor.is_stopped()
                || app.state::<BeckState>().run_gen.load(Ordering::SeqCst) != session_id
            {
                return;
            }

            let now = Instant::now();
            let dt = now.duration_since(last_tick).as_millis() as u64;
            last_tick = now;

            if monitor.take_peak_rms() >= SPEECH_RMS_THRESHOLD {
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

fn toggle_recording_internal(app: AppHandle) {
    if let Some(handle) = take_active_recorder(&app, None) {
        finish_recording_and_transcribe(app, handle);
        return;
    }

    let state = app.state::<BeckState>();
    if state.busy.load(Ordering::SeqCst) {
        return;
    }

    state.tts.stop_speaking();
    state.wakeword.cancel_pending_resume();
    state.busy.store(true, Ordering::SeqCst);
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

        match audio::start_recording() {
            Ok(handle) => {
                let state = app.state::<BeckState>();
                if state.run_gen.load(Ordering::SeqCst) != my_run {
                    handle.stop_and_discard();
                    schedule_wake_resume(&app);
                    return;
                }
                let monitor = handle.monitor();
                if let Ok(mut recorder) = state.recorder.lock() {
                    *recorder = Some((my_run, handle));
                }
                state.busy.store(false, Ordering::SeqCst);
                spawn_silence_watcher(app.clone(), my_run, monitor);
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

fn toggle_tray_action(app: &AppHandle) {
    let is_active = app
        .state::<BeckState>()
        .ui
        .lock()
        .map(|ui| ui.status != "idle")
        .unwrap_or(false);

    if is_active {
        dismiss_internal(app);
    } else {
        toggle_recording_internal(app.clone());
    }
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
            if let WindowEvent::CloseRequested { api, .. } = event {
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

            let mut initial_wake_enabled = false;
            let mut initial_tts_enabled = false;
            if let Ok(cfg_dir) = app.path().app_config_dir() {
                if let Err(err) = router::ensure_default_shortcuts(&cfg_dir) {
                    eprintln!("Failed to initialize shortcuts.json: {err}");
                }
                if let Err(err) = macros::ensure_default_macros(&cfg_dir) {
                    eprintln!("[macros] Failed to initialize macros.json: {err}");
                }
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
                initial_tts_enabled = tts_cfg.enabled;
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
            let autostart_enabled = {
                let manager = app.autolaunch();
                let enabled = manager.is_enabled().unwrap_or(false);
                if enabled {
                    // Refresh the Registry path so any stale target\debug entry is replaced
                    // with the current release executable.
                    let _ = manager.disable();
                    if let Err(err) = manager.enable() {
                        eprintln!("[autostart] Failed to refresh startup entry: {err}");
                    }
                    manager.is_enabled().unwrap_or(enabled)
                } else {
                    false
                }
            };
            #[cfg(debug_assertions)]
            let autostart_enabled = false;

            let toggle_item = MenuItemBuilder::with_id("toggle", "Toggle Beck").build(app)?;
            let open_shortcuts_item =
                MenuItemBuilder::with_id("open_shortcuts", "Open Shortcuts").build(app)?;
            let open_config_folder_item =
                MenuItemBuilder::with_id("open_config_folder", "Open Config Folder").build(app)?;
            let wakeword_item = CheckMenuItemBuilder::with_id("wakeword", "Wake Word")
                .checked(initial_wake_enabled)
                .build(app)?;
            let tts_item = CheckMenuItemBuilder::with_id("tts", "Voice Replies")
                .checked(initial_tts_enabled)
                .build(app)?;
            #[cfg(not(debug_assertions))]
            let autostart_item = CheckMenuItemBuilder::with_id("autostart", "Launch at Startup")
                .checked(autostart_enabled)
                .build(app)?;
            #[cfg(debug_assertions)]
            let autostart_item = CheckMenuItemBuilder::with_id(
                "autostart",
                "Launch at Startup (Release Only)",
            )
            .checked(autostart_enabled)
            .enabled(false)
            .build(app)?;
            let quit_item = MenuItemBuilder::with_id("quit", "Quit").build(app)?;
            let tray_menu = MenuBuilder::new(app)
                .item(&toggle_item)
                .separator()
                .item(&open_shortcuts_item)
                .item(&open_config_folder_item)
                .item(&wakeword_item)
                .item(&tts_item)
                .item(&autostart_item)
                .separator()
                .item(&quit_item)
                .build()?;

            let autostart_item_for_menu = autostart_item.clone();
            let wakeword_item_for_menu = wakeword_item.clone();
            let tts_item_for_menu = tts_item.clone();
            let tray_builder = TrayIconBuilder::with_id(TRAY_ICON_ID)
                .icon(TrayIconKind::Idle.image())
                .tooltip("Beck")
                .menu(&tray_menu)
                .show_menu_on_left_click(false)
                .on_menu_event(move |app, event| match event.id().as_ref() {
                    "toggle" => toggle_tray_action(app),
                    "wakeword" => {
                        let state = app.state::<BeckState>();
                        let cfg_dir = state.config_dir.lock().ok().and_then(|g| g.clone());
                        let next_cfg = state.wakeword_cfg.lock().ok().map(|mut cfg| {
                            cfg.enabled = !cfg.enabled;
                            cfg.clone()
                        });
                        if let (Some(dir), Some(cfg)) = (cfg_dir, next_cfg) {
                            if let Err(err) = wakeword::save_wakeword_config(&dir, &cfg) {
                                eprintln!("Failed to save wakeword.json: {err}");
                            }
                            let _ = wakeword_item_for_menu.set_checked(cfg.enabled);
                            if cfg.enabled {
                                start_wakeword_worker_async(app.clone(), dir, cfg);
                            } else {
                                let app_for_stop = app.clone();
                                tauri::async_runtime::spawn_blocking(move || {
                                    app_for_stop.state::<BeckState>().wakeword.stop(false);
                                });
                            }
                        }
                    }
                    "tts" => {
                        let state = app.state::<BeckState>();
                        let cfg_dir = state.config_dir.lock().ok().and_then(|g| g.clone());
                        let next_cfg = state.tts_cfg.lock().ok().map(|mut cfg| {
                            cfg.enabled = !cfg.enabled;
                            cfg.clone()
                        });
                        if let (Some(dir), Some(cfg)) = (cfg_dir, next_cfg) {
                            if let Err(err) = tts::save_tts_config(&dir, &cfg) {
                                eprintln!("Failed to save tts.json: {err}");
                            }
                            let _ = tts_item_for_menu.set_checked(cfg.enabled);
                            if cfg.enabled {
                                start_tts_worker_async(app.clone(), dir, cfg);
                            } else {
                                let app_for_stop = app.clone();
                                tauri::async_runtime::spawn_blocking(move || {
                                    app_for_stop.state::<BeckState>().tts.shutdown(false);
                                    set_speaking_state(&app_for_stop, false);
                                    refresh_escape_shortcut(&app_for_stop);
                                    schedule_wake_resume(&app_for_stop);
                                });
                            }
                        }
                    }
                    "open_shortcuts" => {
                        let cfg_dir = app
                            .state::<BeckState>()
                            .config_dir
                            .lock()
                            .ok()
                            .and_then(|g| g.clone());
                        if let Some(dir) = cfg_dir {
                            match router::ensure_default_shortcuts(&dir) {
                                Ok(path) => {
                                    if let Err(err) = app
                                        .opener()
                                        .open_path(path.to_string_lossy().to_string(), None::<&str>)
                                    {
                                        eprintln!("Failed to open shortcuts.json: {err}");
                                    }
                                }
                                Err(err) => eprintln!("Failed to prepare shortcuts.json: {err}"),
                            }
                        }
                    }
                    "open_config_folder" => {
                        let cfg_dir = app
                            .state::<BeckState>()
                            .config_dir
                            .lock()
                            .ok()
                            .and_then(|g| g.clone());
                        if let Some(dir) = cfg_dir {
                            let desktop = app.path().desktop_dir().ok();
                            let documents = app.path().document_dir().ok();
                            if let Err(err) = mcp::ensure_default_mcp_profiles(
                                &dir,
                                desktop.as_deref(),
                                documents.as_deref(),
                            ) {
                                eprintln!("Failed to prepare MCP profiles: {err}");
                            }
                            if let Err(err) = app
                                .opener()
                                .open_path(dir.to_string_lossy().to_string(), None::<&str>)
                            {
                                eprintln!("Failed to open config folder: {err}");
                            }
                        }
                    }
                    "autostart" => {
                        #[cfg(debug_assertions)]
                        {
                            eprintln!(
                                "[autostart] Launch at Startup is only available in release builds"
                            );
                            let _ = autostart_item_for_menu.set_checked(false);
                        }
                        #[cfg(not(debug_assertions))]
                        {
                            let manager = app.autolaunch();
                            let currently_enabled = manager.is_enabled().unwrap_or(false);
                            let res = if currently_enabled {
                                manager.disable()
                            } else {
                                // Clear any stale debug/moved path before registering this release binary.
                                let _ = manager.disable();
                                manager.enable()
                            };
                            if let Err(err) = res {
                                eprintln!("[autostart] Failed to toggle Launch at Startup: {err}");
                            }
                            let updated = manager.is_enabled().unwrap_or(currently_enabled);
                            let _ = autostart_item_for_menu.set_checked(updated);
                        }
                    }
                    "quit" => {
                        shutdown_worker(app);
                        app.exit(0);
                    }
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        toggle_tray_action(tray.app_handle());
                    }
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
            set_pill_bounds
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application");

    app.run(|app_handle, event| {
        if let RunEvent::Exit = event {
            shutdown_worker(app_handle);
        }
    });
}
