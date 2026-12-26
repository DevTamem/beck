mod audio;
mod router;

use audio::RecordingHandle;
use router::WhisperWorker;
use serde::Serialize;
use std::fs;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::thread;
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_global_shortcut::{Code, GlobalShortcutExt, Modifiers, Shortcut, ShortcutState};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UiState {
    pub status: String,
    pub transcript: String,
    pub output: String,
    pub target: String,
    pub route_detail: String,
    pub transcribe_ms: Option<u128>,
    pub action_ms: Option<u128>,
    pub error: Option<String>,
    pub shortcut_registered: bool,
    pub worker_ready: bool,
}

impl Default for UiState {
    fn default() -> Self {
        Self {
            status: "idle".to_string(),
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
}

impl Default for BeckState {
    fn default() -> Self {
        Self {
            ui: Mutex::new(UiState::default()),
            recorder: Mutex::new(None),
            worker: Mutex::new(None),
            busy: AtomicBool::new(false),
        }
    }
}

fn update_and_emit(app: &AppHandle, mutate: impl FnOnce(&mut UiState)) {
    let state = app.state::<BeckState>();
    if let Ok(mut ui) = state.ui.lock() {
        mutate(&mut ui);
        let _ = app.emit("beck:state", ui.clone());
    }
}

fn prewarm_worker(app: AppHandle) {
    thread::spawn(move || {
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
                    ui.error = Some(err);
                });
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

        thread::spawn(move || {
            let wav_path = match handle.stop() {
                Ok(path) => path,
                Err(err) => {
                    update_and_emit(&app, |ui| {
                        ui.status = "idle".to_string();
                        ui.error = Some(err);
                    });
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
                        ui.status = "idle".to_string();
                        ui.worker_ready = false;
                        ui.error = Some(err);
                    });
                    app.state::<BeckState>().busy.store(false, Ordering::SeqCst);
                    return;
                }
            };

            update_and_emit(&app, |ui| {
                ui.status = "running".to_string();
                ui.worker_ready = true;
                ui.transcript = transcript.clone();
                ui.transcribe_ms = Some(transcribe_ms);
                ui.action_ms = None;
                ui.target.clear();
                ui.route_detail.clear();
                ui.error = None;
            });

            match router::route_transcript(&transcript) {
                Ok(outcome) => {
                    update_and_emit(&app, |ui| {
                        ui.status = "idle".to_string();
                        ui.target = outcome.target;
                        ui.route_detail = outcome.detail;
                        ui.output = outcome.output;
                        ui.action_ms = Some(outcome.elapsed_ms);
                        ui.error = None;
                    });
                }
                Err(err) => {
                    update_and_emit(&app, |ui| {
                        ui.status = "idle".to_string();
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

    match audio::start_recording() {
        Ok(handle) => {
            if let Ok(mut recorder) = state.recorder.lock() {
                *recorder = Some(handle);
            }
            update_and_emit(&app, |ui| {
                ui.status = "listening".to_string();
                ui.error = None;
            });
        }
        Err(err) => {
            update_and_emit(&app, |ui| {
                ui.status = "idle".to_string();
                ui.error = Some(err);
            });
        }
    }
}

#[tauri::command]
fn get_state(state: State<'_, BeckState>) -> UiState {
    state
        .ui
        .lock()
        .map(|ui| ui.clone())
        .unwrap_or_default()
}

#[tauri::command]
fn toggle_recording(app: AppHandle) {
    toggle_recording_internal(app);
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let alt_space = Shortcut::new(Some(Modifiers::ALT), Code::Space);

    tauri::Builder::default()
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
        .setup(move |app| {
            let handle = app.handle();
            match handle.global_shortcut().register(alt_space) {
                Ok(()) => {
                    update_and_emit(handle, |ui| {
                        ui.shortcut_registered = true;
                    });
                }
                Err(err) => {
                    update_and_emit(handle, |ui| {
                        ui.shortcut_registered = false;
                        ui.error = Some(format!(
                            "Failed to register Alt+Space shortcut (another app may own it): {err}"
                        ));
                    });
                }
            }

            prewarm_worker(handle.clone());
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![get_state, toggle_recording])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
