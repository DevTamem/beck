use crate::router;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn default_enabled() -> bool {
    true
}

fn default_voice() -> String {
    "af_heart".to_string()
}

fn default_speed() -> f32 {
    1.0
}

fn default_max_chars() -> usize {
    450
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TtsConfig {
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default = "default_voice")]
    pub voice: String,
    #[serde(default = "default_speed")]
    pub speed: f32,
    #[serde(default = "default_max_chars")]
    pub max_chars: usize,
    #[serde(default)]
    pub speak_local_actions: bool,
    #[serde(default)]
    pub voice_barge_in: bool,
}

impl Default for TtsConfig {
    fn default() -> Self {
        Self {
            enabled: default_enabled(),
            voice: default_voice(),
            speed: default_speed(),
            max_chars: default_max_chars(),
            speak_local_actions: false,
            voice_barge_in: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TtsEventKind {
    Ready,
    Speaking,
    Done,
    Stopped,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TtsEvent {
    pub kind: TtsEventKind,
    pub session_id: u64,
}

#[derive(Debug, Deserialize)]
struct TtsWorkerEvent {
    event: String,
    #[serde(default)]
    session_id: Option<u64>,
    #[serde(default)]
    voice: Option<String>,
    #[serde(default)]
    message: Option<String>,
}

#[derive(Serialize)]
struct SpeakCommand<'a> {
    cmd: &'static str,
    session_id: u64,
    text: &'a str,
    voice: &'a str,
    speed: f32,
}

#[derive(Serialize)]
struct SimpleCommand {
    cmd: &'static str,
}

#[derive(Debug, Clone)]
struct ActivePlayback {
    session_id: u64,
    cancelled: Arc<AtomicBool>,
}

#[derive(Debug, Clone)]
struct PendingSpeak {
    session_id: u64,
    cancelled: Arc<AtomicBool>,
    text: String,
    voice: String,
    speed: f32,
}

pub fn tts_config_path(config_dir: &Path) -> PathBuf {
    config_dir.join("tts.json")
}

pub fn sanitize_config(mut cfg: TtsConfig) -> TtsConfig {
    if cfg.voice.trim().is_empty() || cfg.voice.chars().any(|c| c.is_control()) {
        cfg.voice = default_voice();
    } else {
        cfg.voice = cfg.voice.trim().to_string();
    }
    if !cfg.speed.is_finite() {
        cfg.speed = default_speed();
    } else {
        cfg.speed = cfg.speed.clamp(0.5, 2.0);
    }
    cfg.max_chars = cfg.max_chars.clamp(50, 4000);
    cfg
}

pub fn ensure_default_tts_config(config_dir: &Path) -> TtsConfig {
    if let Err(err) = fs::create_dir_all(config_dir) {
        eprintln!("[tts] Failed to create Beck config directory for tts.json: {err}");
        return TtsConfig::default();
    }

    let path = tts_config_path(config_dir);
    if !path.is_file() {
        let default_cfg = TtsConfig::default();
        if let Ok(serialized) = serde_json::to_string_pretty(&default_cfg) {
            if let Err(err) = fs::write(&path, format!("{serialized}\n")) {
                eprintln!("[tts] Failed to write default tts.json: {err}");
            }
        }
        return default_cfg;
    }

    match fs::read_to_string(&path)
        .map_err(|e| format!("Failed to read tts.json: {e}"))
        .and_then(|content| {
            let trimmed = content.trim_start_matches('\u{feff}');
            serde_json::from_str::<TtsConfig>(trimmed)
                .map_err(|e| format!("Failed to parse tts.json: {e}"))
        }) {
        Ok(cfg) => {
            let cfg = sanitize_config(cfg);
            eprintln!(
                "[tts] loaded config from {} (enabled={}, voice={}, speed={:.2}, max_chars={}, speak_local_actions={}, voice_barge_in={})",
                path.display(),
                cfg.enabled,
                cfg.voice,
                cfg.speed,
                cfg.max_chars,
                cfg.speak_local_actions,
                cfg.voice_barge_in
            );
            cfg
        }
        Err(err) => {
            eprintln!("[tts] tts.json error (falling back to defaults): {err}");
            TtsConfig::default()
        }
    }
}

pub fn save_tts_config(config_dir: &Path, cfg: &TtsConfig) -> Result<(), String> {
    fs::create_dir_all(config_dir)
        .map_err(|e| format!("Failed to create config directory: {e}"))?;
    let serialized = serde_json::to_string_pretty(cfg)
        .map_err(|e| format!("Failed to serialize tts.json: {e}"))?;
    fs::write(tts_config_path(config_dir), format!("{serialized}\n"))
        .map_err(|e| format!("Failed to write tts.json: {e}"))
}

fn is_raw_listing_line(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return false;
    }

    // Strip optional leading bullet marker (- , * , + )
    let core = trimmed
        .strip_prefix("- ")
        .or_else(|| trimmed.strip_prefix("* "))
        .or_else(|| trimmed.strip_prefix("+ "))
        .unwrap_or(trimmed)
        .trim_start();

    let upper = core.to_ascii_uppercase();
    if upper.starts_with("[DIR]")
        || upper.starts_with("[FILE]")
        || upper.starts_with("DIR ")
        || upper.starts_with("FILE ")
        || upper.starts_with("DIR:")
        || upper.starts_with("FILE:")
        || upper.contains("<DIR>")
    {
        return true;
    }

    // Unix ls -l style permissions (e.g. drwxr-xr-x or -rw-r--r--)
    let bytes = core.as_bytes();
    if bytes.len() >= 10
        && matches!(bytes[0], b'd' | b'-' | b'l')
        && bytes[1..10]
            .iter()
            .all(|b| matches!(b, b'r' | b'w' | b'x' | b'-'))
    {
        return true;
    }

    false
}

fn is_horizontal_rule(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.len() < 3 {
        return false;
    }
    let first = trimmed.chars().next().unwrap_or(' ');
    matches!(first, '-' | '*' | '_') && trimmed.chars().all(|c| c == first || c.is_whitespace())
}

fn strip_markdown_links(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let chars: Vec<char> = input.chars().collect();
    let len = chars.len();
    let mut i = 0;

    while i < len {
        // Handle ![alt](url) or [label](url)
        let is_image = chars[i] == '!' && i + 1 < len && chars[i + 1] == '[';
        if chars[i] == '[' || is_image {
            let start_bracket = if is_image { i + 1 } else { i };
            if let Some(close_bracket) = chars[start_bracket + 1..]
                .iter()
                .position(|&c| c == ']')
                .map(|p| start_bracket + 1 + p)
            {
                if close_bracket + 1 < len && chars[close_bracket + 1] == '(' {
                    if let Some(close_paren) = chars[close_bracket + 2..]
                        .iter()
                        .position(|&c| c == ')')
                        .map(|p| close_bracket + 2 + p)
                    {
                        for &ch in &chars[start_bracket + 1..close_bracket] {
                            out.push(ch);
                        }
                        i = close_paren + 1;
                        continue;
                    }
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }

    out
}

fn strip_inline_markdown(input: &str) -> String {
    let no_links = strip_markdown_links(input);
    let chars: Vec<char> = no_links.chars().collect();
    let len = chars.len();
    let mut out = String::with_capacity(no_links.len());
    let mut i = 0;

    while i < len {
        let ch = chars[i];
        match ch {
            '`' | '*' | '~' => {
                i += 1;
            }
            '_' => {
                let prev_alnum = i > 0 && chars[i - 1].is_alphanumeric();
                let next_alnum = i + 1 < len && chars[i + 1].is_alphanumeric();
                if prev_alnum && next_alnum {
                    // Keep underscores inside identifiers like snake_case.
                    out.push('_');
                }
                i += 1;
            }
            _ => {
                out.push(ch);
                i += 1;
            }
        }
    }

    out
}

fn truncate_at_sentence_boundary(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }

    let char_count = text.chars().count();
    if char_count <= max_chars {
        return text.to_string();
    }

    let cutoff_byte = text
        .char_indices()
        .nth(max_chars)
        .map(|(idx, _)| idx)
        .unwrap_or(text.len());
    let slice = &text[..cutoff_byte];

    let min_sentence_chars = (max_chars * 2) / 5;
    let mut best_sentence_end: Option<usize> = None;
    let mut seen_chars = 0usize;
    let mut iter = slice.char_indices().peekable();
    while let Some((idx, ch)) = iter.next() {
        seen_chars += 1;
        if matches!(ch, '.' | '!' | '?') {
            let next_is_boundary = match iter.peek() {
                None => true,
                Some((_, next_ch)) => next_ch.is_whitespace(),
            };
            if next_is_boundary && seen_chars >= min_sentence_chars {
                best_sentence_end = Some(idx + ch.len_utf8());
            }
        }
    }

    if let Some(end_byte) = best_sentence_end {
        return slice[..end_byte].trim_end().to_string();
    }

    if let Some(last_space) = slice.rfind(char::is_whitespace) {
        let prefix = slice[..last_space].trim_end_matches(|c: char| {
            c.is_whitespace() || matches!(c, ',' | ';' | ':' | '-')
        });
        if !prefix.is_empty() {
            return format!("{prefix}...");
        }
    }

    slice.trim_end().to_string()
}

/// Converts raw assistant/command output into clean, speakable prose for TTS.
pub fn sanitize_for_speech(text: &str, max_chars: usize) -> String {
    if text.trim().is_empty() || max_chars == 0 {
        return String::new();
    }

    let mut segments: Vec<String> = Vec::new();
    let mut in_code_fence = false;
    let mut noted_code_block = false;

    for raw_line in text.lines() {
        let trimmed = raw_line.trim();
        if trimmed.starts_with("```") {
            if !in_code_fence {
                in_code_fence = true;
                if !noted_code_block {
                    segments.push("I've shown the code on screen.".to_string());
                    noted_code_block = true;
                }
            } else {
                in_code_fence = false;
            }
            continue;
        }

        if in_code_fence {
            continue;
        }

        if trimmed.is_empty() || is_horizontal_rule(trimmed) || is_raw_listing_line(trimmed) {
            continue;
        }

        // Strip leading blockquote markers and ATX heading hashes.
        let mut line = trimmed;
        while let Some(rest) = line.strip_prefix('>') {
            line = rest.trim_start();
        }
        let without_hashes = line.trim_start_matches('#');
        if without_hashes.len() < line.len()
            && (without_hashes.is_empty() || without_hashes.starts_with(' '))
        {
            line = without_hashes.trim_start();
        }

        // Strip leading bullet markers (- , * , + ).
        if let Some(rest) = line
            .strip_prefix("- ")
            .or_else(|| line.strip_prefix("* "))
            .or_else(|| line.strip_prefix("+ "))
        {
            line = rest.trim_start();
        }

        let cleaned = strip_inline_markdown(line);
        let collapsed: String = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
        if !collapsed.is_empty() {
            segments.push(collapsed);
        }
    }

    let joined = segments.join(" ");
    let collapsed: String = joined.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_at_sentence_boundary(&collapsed, max_chars)
}

struct ActiveTtsWorker {
    pid: u32,
    stdin: Mutex<Option<ChildStdin>>,
    alive: Arc<AtomicBool>,
    ready: Arc<AtomicBool>,
    speaking: Arc<AtomicBool>,
}

impl ActiveTtsWorker {
    fn send_json<T: Serialize>(&self, payload: &T) -> bool {
        let Ok(line) = serde_json::to_string(payload) else {
            return false;
        };
        if let Ok(mut guard) = self.stdin.lock() {
            if let Some(stdin) = guard.as_mut() {
                if writeln!(stdin, "{line}").is_ok() && stdin.flush().is_ok() {
                    return true;
                }
            }
        }
        false
    }

    fn send_speak_now(&self, session_id: u64, text: &str, voice: &str, speed: f32) -> bool {
        if !self.alive.load(Ordering::SeqCst) {
            return false;
        }
        self.speaking.store(true, Ordering::SeqCst);
        let cmd = SpeakCommand {
            cmd: "speak",
            session_id,
            text,
            voice,
            speed,
        };
        if self.send_json(&cmd) {
            eprintln!(
                "[tts] speak sent (session={}, {} chars, voice={}, speed={:.2})",
                session_id,
                text.chars().count(),
                voice,
                speed
            );
            true
        } else {
            eprintln!("[tts] failed to write speak command to worker stdin");
            self.speaking.store(false, Ordering::SeqCst);
            false
        }
    }

    fn stop_speaking(&self) {
        self.speaking.store(false, Ordering::SeqCst);
        if self.alive.load(Ordering::SeqCst) {
            let _ = self.send_json(&SimpleCommand { cmd: "stop" });
        }
    }

    fn shutdown(&self, wait: bool) {
        self.ready.store(false, Ordering::SeqCst);
        self.speaking.store(false, Ordering::SeqCst);
        let _ = self.send_json(&SimpleCommand { cmd: "quit" });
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

pub struct TtsManager {
    worker: Mutex<Option<Arc<ActiveTtsWorker>>>,
    starting: AtomicBool,
    speaking: Arc<AtomicBool>,
    session_gen: Arc<AtomicU64>,
    active_playback: Arc<Mutex<Option<ActivePlayback>>>,
    pending_speak: Arc<Mutex<Option<PendingSpeak>>>,
}

impl Default for TtsManager {
    fn default() -> Self {
        Self {
            worker: Mutex::new(None),
            starting: AtomicBool::new(false),
            speaking: Arc::new(AtomicBool::new(false)),
            session_gen: Arc::new(AtomicU64::new(0)),
            active_playback: Arc::new(Mutex::new(None)),
            pending_speak: Arc::new(Mutex::new(None)),
        }
    }
}

fn is_active_session(
    evt_session_id: Option<u64>,
    session_gen: &AtomicU64,
    active_playback: &Mutex<Option<ActivePlayback>>,
) -> Option<u64> {
    let current = session_gen.load(Ordering::SeqCst);
    let sid = evt_session_id?;
    if sid != current {
        return None;
    }
    if let Ok(guard) = active_playback.lock() {
        if let Some(active) = guard.as_ref() {
            if active.session_id != sid || active.cancelled.load(Ordering::SeqCst) {
                return None;
            }
        } else {
            return None;
        }
    }
    Some(sid)
}

fn clear_active_if_matches(active_playback: &Mutex<Option<ActivePlayback>>, session_id: u64) {
    if let Ok(mut guard) = active_playback.lock() {
        if guard.as_ref().map(|a| a.session_id) == Some(session_id) {
            *guard = None;
        }
    }
}

impl TtsManager {
    pub fn start(
        &self,
        config_dir: &Path,
        cfg: &TtsConfig,
        on_event: impl Fn(TtsEvent) + Send + Sync + 'static,
    ) -> Result<(), String> {
        self.starting.store(true, Ordering::SeqCst);
        self.shutdown_worker_only(false);

        let script_path = match router::tts_script_path() {
            Ok(p) => p,
            Err(err) => {
                self.starting.store(false, Ordering::SeqCst);
                return Err(err);
            }
        };
        let models_dir = config_dir.join("tts_models");

        eprintln!(
            "[tts] spawning worker: uv run --python 3.12 {} --models-dir {} --voice {} --speed {:.2}",
            script_path.display(),
            models_dir.display(),
            cfg.voice,
            cfg.speed
        );

        let mut cmd = Command::new("uv");
        cmd.args(["run", "--python", "3.12"])
            .arg(&script_path)
            .arg("--models-dir")
            .arg(&models_dir)
            .args(["--voice", &cfg.voice])
            .args(["--speed", &format!("{:.2}", cfg.speed)])
            .env("PYTHONUNBUFFERED", "1")
            .env("PYTHONIOENCODING", "utf-8")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                self.starting.store(false, Ordering::SeqCst);
                return Err(format!("Failed to spawn TTS worker: {e}"));
            }
        };

        let pid = child.id();
        eprintln!("[tts] worker spawned (pid={pid})");

        let stdin = match child.stdin.take() {
            Some(s) => s,
            None => {
                self.starting.store(false, Ordering::SeqCst);
                return Err("Failed to capture TTS worker stdin".to_string());
            }
        };
        let stdout = match child.stdout.take() {
            Some(s) => s,
            None => {
                self.starting.store(false, Ordering::SeqCst);
                return Err("Failed to capture TTS worker stdout".to_string());
            }
        };
        if let Some(stderr) = child.stderr.take() {
            thread::spawn(move || {
                let mut reader = BufReader::new(stderr);
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line) {
                        Ok(0) => break,
                        Ok(_) => {
                            let trimmed = line.trim_end();
                            if !trimmed.is_empty() {
                                eprintln!("[tts stderr] {trimmed}");
                            }
                        }
                        Err(err) => {
                            eprintln!("[tts stderr] read error: {err}");
                            break;
                        }
                    }
                }
            });
        }

        let alive = Arc::new(AtomicBool::new(true));
        let ready = Arc::new(AtomicBool::new(false));
        let speaking = Arc::clone(&self.speaking);
        let session_gen = Arc::clone(&self.session_gen);
        let active_playback = Arc::clone(&self.active_playback);
        let pending_speak = Arc::clone(&self.pending_speak);

        let active = Arc::new(ActiveTtsWorker {
            pid,
            stdin: Mutex::new(Some(stdin)),
            alive: Arc::clone(&alive),
            ready: Arc::clone(&ready),
            speaking: Arc::clone(&speaking),
        });

        if let Ok(mut slot) = self.worker.lock() {
            *slot = Some(Arc::clone(&active));
        }
        self.starting.store(false, Ordering::SeqCst);

        let active_for_reader = Arc::clone(&active);
        let on_event = Arc::new(on_event);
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
                        match serde_json::from_str::<TtsWorkerEvent>(trimmed) {
                            Ok(evt) => match evt.event.as_str() {
                                "ready" => {
                                    ready.store(true, Ordering::SeqCst);
                                    eprintln!(
                                        "[tts] ready (voice={})",
                                        evt.voice.as_deref().unwrap_or("unknown")
                                    );
                                    on_event(TtsEvent {
                                        kind: TtsEventKind::Ready,
                                        session_id: session_gen.load(Ordering::SeqCst),
                                    });

                                    let queued = pending_speak.lock().ok().and_then(|mut g| g.take());
                                    if let Some(p) = queued {
                                        if p.session_id == session_gen.load(Ordering::SeqCst)
                                            && !p.cancelled.load(Ordering::SeqCst)
                                        {
                                            eprintln!(
                                                "[tts] flushing queued speak (session={}, {} chars)",
                                                p.session_id,
                                                p.text.chars().count()
                                            );
                                            if !active_for_reader.send_speak_now(
                                                p.session_id,
                                                &p.text,
                                                &p.voice,
                                                p.speed,
                                            ) {
                                                clear_active_if_matches(&active_playback, p.session_id);
                                                on_event(TtsEvent {
                                                    kind: TtsEventKind::Stopped,
                                                    session_id: p.session_id,
                                                });
                                            }
                                        }
                                    }
                                }
                                "speaking" => {
                                    if let Some(sid) = is_active_session(
                                        evt.session_id,
                                        &session_gen,
                                        &active_playback,
                                    ) {
                                        speaking.store(true, Ordering::SeqCst);
                                        eprintln!("[tts] speaking (session={sid})");
                                        on_event(TtsEvent {
                                            kind: TtsEventKind::Speaking,
                                            session_id: sid,
                                        });
                                    }
                                }
                                "done" => {
                                    if let Some(sid) = is_active_session(
                                        evt.session_id,
                                        &session_gen,
                                        &active_playback,
                                    ) {
                                        clear_active_if_matches(&active_playback, sid);
                                        speaking.store(false, Ordering::SeqCst);
                                        eprintln!("[tts] done (session={sid})");
                                        on_event(TtsEvent {
                                            kind: TtsEventKind::Done,
                                            session_id: sid,
                                        });
                                    }
                                }
                                "stopped" => {
                                    if let Some(sid) = is_active_session(
                                        evt.session_id,
                                        &session_gen,
                                        &active_playback,
                                    ) {
                                        clear_active_if_matches(&active_playback, sid);
                                        speaking.store(false, Ordering::SeqCst);
                                        eprintln!("[tts] stopped (session={sid})");
                                        on_event(TtsEvent {
                                            kind: TtsEventKind::Stopped,
                                            session_id: sid,
                                        });
                                    }
                                }
                                "error" => {
                                    eprintln!(
                                        "[tts] error: {}",
                                        evt.message.as_deref().unwrap_or("unknown error")
                                    );
                                    if let Some(sid) = is_active_session(
                                        evt.session_id,
                                        &session_gen,
                                        &active_playback,
                                    ) {
                                        clear_active_if_matches(&active_playback, sid);
                                        speaking.store(false, Ordering::SeqCst);
                                        on_event(TtsEvent {
                                            kind: TtsEventKind::Error,
                                            session_id: sid,
                                        });
                                    }
                                }
                                other => {
                                    eprintln!("[tts] unknown event: {other}");
                                }
                            },
                            Err(err) => {
                                eprintln!("[tts] non-JSON stdout '{trimmed}': {err}");
                            }
                        }
                    }
                    Err(err) => {
                        eprintln!("[tts] stdout read error: {err}");
                        break;
                    }
                }
            }

            let status = child.wait().ok();
            alive.store(false, Ordering::SeqCst);
            ready.store(false, Ordering::SeqCst);
            if let Ok(mut pending) = pending_speak.lock() {
                *pending = None;
            }
            let exited_sid = active_playback
                .lock()
                .ok()
                .and_then(|mut g| g.take())
                .map(|a| a.session_id)
                .unwrap_or_else(|| session_gen.load(Ordering::SeqCst));
            eprintln!("[tts] worker exited (pid={pid}, status={status:?})");
            if speaking.swap(false, Ordering::SeqCst) {
                on_event(TtsEvent {
                    kind: TtsEventKind::Stopped,
                    session_id: exited_sid,
                });
            }
        });

        Ok(())
    }

    pub fn speak(&self, text: &str, voice: &str, speed: f32) -> Option<u64> {
        // Cancel any previous in-flight playback handle first.
        if let Ok(mut prev) = self.active_playback.lock() {
            if let Some(old) = prev.take() {
                old.cancelled.store(true, Ordering::SeqCst);
            }
        }
        if let Ok(mut pending) = self.pending_speak.lock() {
            *pending = None;
        }

        let active = self.worker.lock().ok().and_then(|g| g.clone());
        match active {
            Some(worker) if worker.alive.load(Ordering::SeqCst) => {
                let session_id = self.session_gen.fetch_add(1, Ordering::SeqCst) + 1;
                let cancelled = Arc::new(AtomicBool::new(false));
                if let Ok(mut slot) = self.active_playback.lock() {
                    *slot = Some(ActivePlayback {
                        session_id,
                        cancelled: Arc::clone(&cancelled),
                    });
                }

                if worker.ready.load(Ordering::SeqCst) {
                    if worker.send_speak_now(session_id, text, voice, speed) {
                        Some(session_id)
                    } else {
                        clear_active_if_matches(&self.active_playback, session_id);
                        None
                    }
                } else {
                    if let Ok(mut pending) = self.pending_speak.lock() {
                        *pending = Some(PendingSpeak {
                            session_id,
                            cancelled,
                            text: text.to_string(),
                            voice: voice.to_string(),
                            speed,
                        });
                    }
                    self.speaking.store(true, Ordering::SeqCst);
                    eprintln!(
                        "[tts] worker warming up; queued speak (session={}, {} chars, voice={})",
                        session_id,
                        text.chars().count(),
                        voice
                    );
                    Some(session_id)
                }
            }
            _ if self.starting.load(Ordering::SeqCst) => {
                let session_id = self.session_gen.fetch_add(1, Ordering::SeqCst) + 1;
                let cancelled = Arc::new(AtomicBool::new(false));
                if let Ok(mut slot) = self.active_playback.lock() {
                    *slot = Some(ActivePlayback {
                        session_id,
                        cancelled: Arc::clone(&cancelled),
                    });
                }
                if let Ok(mut pending) = self.pending_speak.lock() {
                    *pending = Some(PendingSpeak {
                        session_id,
                        cancelled,
                        text: text.to_string(),
                        voice: voice.to_string(),
                        speed,
                    });
                }
                self.speaking.store(true, Ordering::SeqCst);
                eprintln!(
                    "[tts] worker still spawning; queued speak (session={}, {} chars, voice={})",
                    session_id,
                    text.chars().count(),
                    voice
                );
                Some(session_id)
            }
            _ => {
                eprintln!("[tts] speak skipped: worker is not running");
                None
            }
        }
    }

    pub fn stop_speaking(&self) -> bool {
        self.session_gen.fetch_add(1, Ordering::SeqCst);
        if let Ok(mut slot) = self.active_playback.lock() {
            if let Some(active) = slot.take() {
                active.cancelled.store(true, Ordering::SeqCst);
            }
        }
        if let Ok(mut pending) = self.pending_speak.lock() {
            *pending = None;
        }
        let was_speaking = self.speaking.swap(false, Ordering::SeqCst);
        let active = self.worker.lock().ok().and_then(|g| g.clone());
        if let Some(worker) = active {
            worker.stop_speaking();
        }
        was_speaking
    }

    pub fn current_session_id(&self) -> u64 {
        self.session_gen.load(Ordering::SeqCst)
    }

    pub fn is_speaking(&self) -> bool {
        self.speaking.load(Ordering::SeqCst)
    }

    fn shutdown_worker_only(&self, wait: bool) {
        let active = self.worker.lock().ok().and_then(|mut g| g.take());
        if let Some(worker) = active {
            worker.shutdown(wait);
        }
    }

    pub fn shutdown(&self, wait: bool) {
        self.starting.store(false, Ordering::SeqCst);
        self.session_gen.fetch_add(1, Ordering::SeqCst);
        if let Ok(mut slot) = self.active_playback.lock() {
            if let Some(active) = slot.take() {
                active.cancelled.store(true, Ordering::SeqCst);
            }
        }
        if let Ok(mut pending) = self.pending_speak.lock() {
            *pending = None;
        }
        self.speaking.store(false, Ordering::SeqCst);
        self.shutdown_worker_only(wait);
    }
}

#[cfg(test)]
mod tests {
    use super::sanitize_for_speech;

    #[test]
    fn strips_markdown_and_links() {
        let input = "## Hello\nCheck **this** _out_ with `code` and [Beck docs](https://example.com).";
        let out = sanitize_for_speech(input, 450);
        assert_eq!(out, "Hello Check this out with code and Beck docs.");
    }

    #[test]
    fn replaces_fenced_code_blocks() {
        let input = "Here is the fix:\n```rust\nfn main() {}\n```\nLet me know if it works.";
        let out = sanitize_for_speech(input, 450);
        assert_eq!(
            out,
            "Here is the fix: I've shown the code on screen. Let me know if it works."
        );
    }

    #[test]
    fn skips_raw_dir_file_listings() {
        let input = "Found these files:\n[DIR] src\n[FILE] Cargo.toml\nDIR scripts\nFILE README.md\nAll set.";
        let out = sanitize_for_speech(input, 450);
        assert_eq!(out, "Found these files: All set.");
    }

    #[test]
    fn truncates_at_sentence_boundary() {
        let input = "First sentence is here. Second sentence is also here. Third sentence is much longer and goes past the limit.";
        let out = sanitize_for_speech(input, 60);
        assert_eq!(out, "First sentence is here. Second sentence is also here.");
    }
}
