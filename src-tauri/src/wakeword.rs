use crate::router;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn default_model() -> String {
    "hey_jarvis".to_string()
}

fn default_threshold() -> f32 {
    0.5
}

fn default_cooldown_ms() -> u64 {
    2000
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WakeWordConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_model")]
    pub model: String,
    #[serde(default = "default_threshold")]
    pub threshold: f32,
    #[serde(default = "default_cooldown_ms")]
    pub cooldown_ms: u64,
    #[serde(default)]
    pub custom_model_path: Option<String>,
}

impl Default for WakeWordConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            model: default_model(),
            threshold: default_threshold(),
            cooldown_ms: default_cooldown_ms(),
            custom_model_path: None,
        }
    }
}

#[derive(Debug, Deserialize)]
struct WakeEvent {
    event: String,
    #[serde(default)]
    message: Option<String>,
}

pub fn wakeword_config_path(config_dir: &Path) -> PathBuf {
    config_dir.join("wakeword.json")
}

fn sanitize_config(mut cfg: WakeWordConfig) -> WakeWordConfig {
    if cfg.model.trim().is_empty() || cfg.model.chars().any(|c| c.is_control()) {
        cfg.model = default_model();
    }
    if !cfg.threshold.is_finite() {
        cfg.threshold = default_threshold();
    } else {
        cfg.threshold = cfg.threshold.clamp(0.05, 0.99);
    }
    cfg.cooldown_ms = cfg.cooldown_ms.clamp(200, 30_000);
    cfg
}

fn resolve_valid_custom_model(cfg: &WakeWordConfig) -> Option<String> {
    let raw = cfg.custom_model_path.as_deref()?.trim();
    if raw.is_empty() {
        return None;
    }
    let path = Path::new(raw);
    let is_onnx = raw.to_ascii_lowercase().ends_with(".onnx");
    if is_onnx && path.is_file() {
        Some(raw.to_string())
    } else {
        eprintln!(
            "wakeword.json: custom_model_path '{}' is missing or not an .onnx file; falling back to '{}'",
            raw, cfg.model
        );
        None
    }
}

pub fn ensure_default_wakeword_config(config_dir: &Path) -> WakeWordConfig {
    if let Err(err) = fs::create_dir_all(config_dir) {
        eprintln!("Failed to create Beck config directory for wakeword.json: {err}");
        return WakeWordConfig::default();
    }

    let path = wakeword_config_path(config_dir);
    if !path.is_file() {
        let default_cfg = WakeWordConfig::default();
        if let Ok(serialized) = serde_json::to_string_pretty(&default_cfg) {
            if let Err(err) = fs::write(&path, format!("{serialized}\n")) {
                eprintln!("Failed to write default wakeword.json: {err}");
            }
        }
        return default_cfg;
    }

    match fs::read_to_string(&path)
        .map_err(|e| format!("Failed to read wakeword.json: {e}"))
        .and_then(|content| {
            serde_json::from_str::<WakeWordConfig>(&content)
                .map_err(|e| format!("Failed to parse wakeword.json: {e}"))
        }) {
        Ok(cfg) => sanitize_config(cfg),
        Err(err) => {
            eprintln!("wakeword.json error (keeping wake word disabled): {err}");
            WakeWordConfig::default()
        }
    }
}

pub fn save_wakeword_config(config_dir: &Path, cfg: &WakeWordConfig) -> Result<(), String> {
    fs::create_dir_all(config_dir)
        .map_err(|e| format!("Failed to create config directory: {e}"))?;
    let serialized = serde_json::to_string_pretty(cfg)
        .map_err(|e| format!("Failed to serialize wakeword.json: {e}"))?;
    fs::write(wakeword_config_path(config_dir), format!("{serialized}\n"))
        .map_err(|e| format!("Failed to write wakeword.json: {e}"))
}

struct ActiveWorker {
    pid: u32,
    stdin: Mutex<Option<ChildStdin>>,
    paused_state: Arc<(Mutex<bool>, Condvar)>,
    alive: Arc<AtomicBool>,
}

impl ActiveWorker {
    fn send_cmd(&self, cmd: &str) -> bool {
        if let Ok(mut guard) = self.stdin.lock() {
            if let Some(stdin) = guard.as_mut() {
                if writeln!(stdin, "{cmd}").is_ok() && stdin.flush().is_ok() {
                    return true;
                }
            }
        }
        false
    }

    fn pause_and_wait(&self, timeout: Duration) {
        if !self.alive.load(Ordering::SeqCst) {
            return;
        }
        {
            let (lock, _) = &*self.paused_state;
            if let Ok(paused) = lock.lock() {
                if *paused {
                    return;
                }
            }
        }

        if !self.send_cmd("PAUSE") {
            return;
        }

        let (lock, cvar) = &*self.paused_state;
        if let Ok(mut paused) = lock.lock() {
            let deadline = Instant::now() + timeout;
            while !*paused && self.alive.load(Ordering::SeqCst) {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                match cvar.wait_timeout(paused, remaining) {
                    Ok((guard, _)) => paused = guard,
                    Err(_) => break,
                }
            }
        }
    }

    fn resume(&self) {
        if self.alive.load(Ordering::SeqCst) {
            let _ = self.send_cmd("RESUME");
        }
    }

    fn stop(&self, wait: bool) {
        let _ = self.send_cmd("STOP");
        if let Ok(mut guard) = self.stdin.lock() {
            let _ = guard.take();
        }

        let start = Instant::now();
        while self.alive.load(Ordering::SeqCst) && start.elapsed() < Duration::from_millis(150) {
            thread::sleep(Duration::from_millis(15));
        }

        if self.alive.load(Ordering::SeqCst) {
            router::kill_process_tree(self.pid, wait);
        }
    }
}

pub struct WakeWordManager {
    worker: Mutex<Option<Arc<ActiveWorker>>>,
    resume_gen: AtomicU64,
}

impl Default for WakeWordManager {
    fn default() -> Self {
        Self {
            worker: Mutex::new(None),
            resume_gen: AtomicU64::new(0),
        }
    }
}

impl WakeWordManager {
    pub fn start(
        &self,
        config_dir: &Path,
        cfg: &WakeWordConfig,
        on_wake: impl Fn() + Send + Sync + 'static,
    ) -> Result<(), String> {
        self.stop(false);

        let script_path = router::wake_word_script_path()?;
        let models_dir = config_dir.join("wakeword_models");
        let custom_model = resolve_valid_custom_model(cfg);

        let mut cmd = Command::new("uv");
        cmd.args(["run", "--python", "3.12"])
            .arg(&script_path)
            .args(["--model", &cfg.model])
            .arg("--models-dir")
            .arg(&models_dir)
            .args(["--threshold", &format!("{:.3}", cfg.threshold)])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());

        if let Some(custom) = custom_model {
            cmd.arg("--custom-model").arg(custom);
        }

        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("Failed to spawn wake word worker: {e}"))?;

        let pid = child.id();
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "Failed to capture wake word worker stdin".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "Failed to capture wake word worker stdout".to_string())?;

        let paused_state = Arc::new((Mutex::new(false), Condvar::new()));
        let alive = Arc::new(AtomicBool::new(true));

        let active = Arc::new(ActiveWorker {
            pid,
            stdin: Mutex::new(Some(stdin)),
            paused_state: Arc::clone(&paused_state),
            alive: Arc::clone(&alive),
        });

        if let Ok(mut slot) = self.worker.lock() {
            *slot = Some(Arc::clone(&active));
        }

        let on_wake = Arc::new(on_wake);
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        match serde_json::from_str::<WakeEvent>(trimmed) {
                            Ok(evt) => match evt.event.as_str() {
                                "ready" => {}
                                "paused" => {
                                    let (lock, cvar) = &*paused_state;
                                    if let Ok(mut guard) = lock.lock() {
                                        *guard = true;
                                        cvar.notify_all();
                                    }
                                }
                                "resumed" => {
                                    let (lock, cvar) = &*paused_state;
                                    if let Ok(mut guard) = lock.lock() {
                                        *guard = false;
                                        cvar.notify_all();
                                    }
                                }
                                "wake" => {
                                    let (lock, cvar) = &*paused_state;
                                    if let Ok(mut guard) = lock.lock() {
                                        *guard = true;
                                        cvar.notify_all();
                                    }
                                    on_wake();
                                }
                                "error" => {
                                    eprintln!(
                                        "Wake word worker error: {}",
                                        evt.message.as_deref().unwrap_or("unknown error")
                                    );
                                }
                                _ => {}
                            },
                            Err(err) => {
                                eprintln!("Wake word worker non-JSON output: {err}");
                            }
                        }
                    }
                    Err(err) => {
                        eprintln!("Wake word worker stdout read error: {err}");
                        break;
                    }
                }
            }

            let _ = child.wait();
            alive.store(false, Ordering::SeqCst);
            let (lock, cvar) = &*paused_state;
            if let Ok(mut guard) = lock.lock() {
                *guard = true;
                cvar.notify_all();
            }
        });

        Ok(())
    }

    pub fn cancel_pending_resume(&self) {
        self.resume_gen.fetch_add(1, Ordering::SeqCst);
    }

    pub fn next_resume_gen(&self) -> u64 {
        self.resume_gen.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub fn current_resume_gen(&self) -> u64 {
        self.resume_gen.load(Ordering::SeqCst)
    }

    pub fn pause_and_wait(&self, timeout: Duration) {
        self.cancel_pending_resume();
        let active = self.worker.lock().ok().and_then(|g| g.clone());
        if let Some(worker) = active {
            worker.pause_and_wait(timeout);
        }
    }

    pub fn resume_now(&self) {
        let active = self.worker.lock().ok().and_then(|g| g.clone());
        if let Some(worker) = active {
            worker.resume();
        }
    }

    pub fn stop(&self, wait: bool) {
        self.cancel_pending_resume();
        let active = self.worker.lock().ok().and_then(|mut g| g.take());
        if let Some(worker) = active {
            worker.stop(wait);
        }
    }
}
