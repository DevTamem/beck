mod audio;
mod router;

use audio::RecordingHandle;
use router::WhisperWorker;
use serde::Serialize;
use std::fs;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};
use tauri::menu::{MenuBuilder, MenuItemBuilder};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{
    AppHandle, Emitter, Manager, PhysicalPosition, PhysicalSize, RunEvent, State, WebviewWindow,
    WindowEvent,
};
use tauri_plugin_global_shortcut::{Code, GlobalShortcutExt, Modifiers, Shortcut, ShortcutState};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UiState {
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
}

impl Default for UiState {
    fn default() -> Self {
        Self {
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
        }
    }
}

struct BeckState {
    ui: Mutex<UiState>,
    recorder: Mutex<Option<RecordingHandle>>,
    worker: Mutex<Option<WhisperWorker>>,
    busy: AtomicBool,
    hovered: AtomicBool,
    dismiss_gen: AtomicU64,
}

impl Default for BeckState {
    fn default() -> Self {
        Self {
            ui: Mutex::new(UiState::default()),
            recorder: Mutex::new(None),
            worker: Mutex::new(None),
            busy: AtomicBool::new(false),
            hovered: AtomicBool::new(false),
            dismiss_gen: AtomicU64::new(0),
        }
    }
}

fn auto_dismiss_delay_ms(ui: &UiState) -> Option<u64> {
    match ui.status.as_str() {
        "result" => {
            if ui.target == "local" && ui.route_detail != "blocked" {
                Some(1500)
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
        let start = Instant::now();
        let target = Duration::from_millis(delay_ms);
        while start.elapsed() < target {
            let state = app_handle.state::<BeckState>();
            if state.dismiss_gen.load(Ordering::SeqCst) != generation {
                return;
            }
            if state.hovered.load(Ordering::SeqCst) {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }

        let state = app_handle.state::<BeckState>();
        if state.dismiss_gen.load(Ordering::SeqCst) != generation
            || state.hovered.load(Ordering::SeqCst)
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
        ui.clone()
    };

    if let Err(err) = app.emit("beck:state", &snapshot) {
        eprintln!("Failed to emit beck:state event: {err}");
    }

    if let Some(delay_ms) = auto_dismiss_delay_ms(&snapshot) {
        schedule_auto_dismiss(app, delay_ms);
    }
}

fn position_pill(window: &WebviewWindow) {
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
    let win_size = window.outer_size().unwrap_or(PhysicalSize::new(
        (520.0 * scale).round() as u32,
        (320.0 * scale).round() as u32,
    ));

    let bottom_margin = (48.0 * scale).round() as i32;
    let x = work.position.x + ((work.size.width as i32 - win_size.width as i32) / 2);
    let y = work.position.y + work.size.height as i32 - win_size.height as i32 - bottom_margin;

    let _ = window.set_position(PhysicalPosition::new(x, y.max(work.position.y)));
}

fn show_pill(app: &AppHandle) {
    app.state::<BeckState>()
        .hovered
        .store(false, Ordering::SeqCst);
    if let Some(window) = app.get_webview_window("main") {
        position_pill(&window);
        let _ = window.show();
        let _ = window.set_focus();
    }
}

fn hide_pill(app: &AppHandle) {
    app.state::<BeckState>()
        .hovered
        .store(false, Ordering::SeqCst);
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.hide();
    }
}

fn cancel_recording_if_active(app: &AppHandle) {
    let state = app.state::<BeckState>();
    let active_handle = state
        .recorder
        .lock()
        .ok()
        .and_then(|mut guard| guard.take());

    if let Some(handle) = active_handle {
        thread::spawn(move || {
            if let Ok(wav_path) = handle.stop() {
                let _ = fs::remove_file(wav_path);
            }
        });
    }
}

fn dismiss_internal(app: &AppHandle) {
    cancel_recording_if_active(app);
    hide_pill(app);
    update_and_emit(app, |ui| {
        ui.status = "idle".to_string();
        ui.status_text = None;
        ui.error = None;
    });
}

fn shutdown_worker(app: &AppHandle) {
    cancel_recording_if_active(app);
    let state = app.state::<BeckState>();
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
                show_pill(&app);
            }
        }
    });
}

fn toggle_recording_internal(app: AppHandle) {
    let state = app.state::<BeckState>();

    let active_handle = {
        let mut recorder = match state.recorder.lock() {
            Ok(guard) => guard,
            Err(_) => return,
        };
        recorder.take()
    };

    if let Some(handle) = active_handle {
        state.busy.store(true, Ordering::SeqCst);
        update_and_emit(&app, |ui| {
            ui.status = "transcribing".to_string();
            ui.error = None;
        });

        tauri::async_runtime::spawn_blocking(move || {
            let wav_path = match handle.stop() {
                Ok(path) => path,
                Err(err) => {
                    update_and_emit(&app, |ui| {
                        ui.status = "error".to_string();
                        ui.error = Some(err);
                    });
                    show_pill(&app);
                    app.state::<BeckState>().busy.store(false, Ordering::SeqCst);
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

            let (transcript, transcribe_ms) = match transcribe_res {
                Ok(res) => res,
                Err(err) => {
                    update_and_emit(&app, |ui| {
                        ui.status = "error".to_string();
                        ui.worker_ready = false;
                        ui.error = Some(err);
                    });
                    show_pill(&app);
                    app.state::<BeckState>().busy.store(false, Ordering::SeqCst);
                    return;
                }
            };

            let (predicted_target, predicted_detail) = router::predict_target(&transcript);
            update_and_emit(&app, |ui| {
                ui.status = "running".to_string();
                ui.status_text = None;
                ui.worker_ready = true;
                ui.transcript = transcript.clone();
                ui.transcribe_ms = Some(transcribe_ms as u64);
                ui.action_ms = None;
                ui.target = predicted_target.to_string();
                ui.route_detail = predicted_detail.to_string();
                ui.error = None;
            });

            match router::route_transcript(&transcript) {
                Ok(outcome) => {
                    update_and_emit(&app, |ui| {
                        ui.status = "result".to_string();
                        ui.status_text = None;
                        ui.target = outcome.target;
                        ui.route_detail = outcome.detail;
                        ui.output = outcome.output;
                        ui.action_ms = Some(outcome.elapsed_ms as u64);
                        ui.error = None;
                    });
                }
                Err(err) => {
                    update_and_emit(&app, |ui| {
                        ui.status = "error".to_string();
                        ui.status_text = None;
                        ui.error = Some(err);
                    });
                }
            }

            app.state::<BeckState>().busy.store(false, Ordering::SeqCst);
        });
        return;
    }

    if state.busy.load(Ordering::SeqCst) {
        return;
    }

    show_pill(&app);

    match audio::start_recording() {
        Ok(handle) => {
            if let Ok(mut recorder) = state.recorder.lock() {
                *recorder = Some(handle);
            }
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
            });
        }
        Err(err) => {
            update_and_emit(&app, |ui| {
                ui.status = "error".to_string();
                ui.error = Some(err);
            });
        }
    }
}

fn toggle_tray_action(app: &AppHandle) {
    let is_visible = app
        .get_webview_window("main")
        .and_then(|w| w.is_visible().ok())
        .unwrap_or(false);

    if is_visible {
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

    let app = tauri::Builder::default()
        .manage(BeckState::default())
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(move |app, shortcut, event| {
                    if shortcut == &alt_space && event.state() == ShortcutState::Pressed {
                        toggle_recording_internal(app.clone());
                    }
                })
                .build(),
        )
        .plugin(tauri_plugin_opener::init())
        .on_window_event(|window, event| match event {
            WindowEvent::CloseRequested { api, .. } => {
                api.prevent_close();
                dismiss_internal(window.app_handle());
            }
            WindowEvent::Focused(false) => {
                let app = window.app_handle();
                let should_hide = app
                    .state::<BeckState>()
                    .ui
                    .lock()
                    .map(|ui| match ui.status.as_str() {
                        "idle" | "error" => true,
                        "result" => ui.route_detail != "open",
                        _ => false,
                    })
                    .unwrap_or(false);
                if should_hide {
                    dismiss_internal(app);
                }
            }
            _ => {}
        })
        .setup(move |app| {
            let handle = app.handle();

            if let Some(window) = app.get_webview_window("main") {
                position_pill(&window);
                let _ = window.hide();
            }

            let toggle_item = MenuItemBuilder::with_id("toggle", "Toggle Beck").build(app)?;
            let quit_item = MenuItemBuilder::with_id("quit", "Quit").build(app)?;
            let tray_menu = MenuBuilder::new(app)
                .item(&toggle_item)
                .separator()
                .item(&quit_item)
                .build()?;

            let mut tray_builder = TrayIconBuilder::new()
                .tooltip("Beck")
                .menu(&tray_menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, event| match event.id().as_ref() {
                    "toggle" => toggle_tray_action(app),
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

            if let Some(icon) = app.default_window_icon().cloned() {
                tray_builder = tray_builder.icon(icon);
            }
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
                    show_pill(handle);
                }
            }

            prewarm_worker(handle.clone());
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_state,
            toggle_recording,
            dismiss,
            set_hovered
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application");

    app.run(|app_handle, event| {
        if let RunEvent::Exit = event {
            shutdown_worker(app_handle);
        }
    });
}
