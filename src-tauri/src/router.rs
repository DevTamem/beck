use crate::macros;
use crate::mcp::{self, McpProfile};
use crate::timer::TimerManager;
use crate::win32;
use chrono::Local;
use serde::Deserialize;
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const KILL_ALIASES: &[&str] = &["kill ", "close ", "quit ", "stop "];
const ALLOWED_URI_SCHEMES: &[&str] = &["spotify:"];
pub const DEFAULT_AGY_TIMEOUT_SECS: u64 = 20;

const LEADING_FILLER_PREFIXES: &[&str] = &[
    "hey beck ",
    "hi beck ",
    "ok beck ",
    "okay beck ",
    "beck ",
    "please ",
    "can you ",
    "could you ",
    "would you ",
];

const TRAILING_FILLER_SUFFIXES: &[&str] = &[" thank you", " thanks", " please"];

const FILLER_WORDS: &[&str] = &[
    "you", "thanks", "thank", "uh", "um", "umm", "uhh", "hmm", "hm", "ah", "oh", "huh", "eh",
    "mm", "mhm", "ok", "okay", "yeah", "yep", "yup", "nah", "hey", "hi", "bye", "so", "well",
];

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum OpenTarget {
    Shell(String),
    Executable {
        cmd: String,
        #[serde(default)]
        args: Vec<String>,
    },
}

#[derive(Debug, Clone, Default, Deserialize)]
struct ShortcutsConfig {
    #[serde(default)]
    open: HashMap<String, OpenTarget>,
    #[serde(default)]
    kill_allowlist: HashMap<String, String>,
}

struct ShortcutsCache {
    path: Option<PathBuf>,
    mtime: Option<SystemTime>,
    config: ShortcutsConfig,
}

static SHORTCUTS_CACHE: OnceLock<Mutex<ShortcutsCache>> = OnceLock::new();

#[derive(Debug, Deserialize)]
struct WorkerReady {
    ready: bool,
}

#[derive(Debug, Deserialize)]
struct WorkerResponse {
    text: String,
    error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RouteOutcome {
    pub target: String,
    pub detail: String,
    pub output: String,
    pub elapsed_ms: u128,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteErrorKind {
    Error,
    Timeout,
    Cancelled,
}

impl RouteErrorKind {
    pub fn as_history_status(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Timeout => "timeout",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Debug, Clone)]
pub struct RouteError {
    pub kind: RouteErrorKind,
    pub message: String,
    pub elapsed_ms: u64,
}

impl RouteError {
    fn error(message: impl Into<String>, elapsed_ms: u64) -> Self {
        Self {
            kind: RouteErrorKind::Error,
            message: message.into(),
            elapsed_ms,
        }
    }

    fn timeout(timeout_secs: u64, elapsed_ms: u64) -> Self {
        Self {
            kind: RouteErrorKind::Timeout,
            message: format!("Antigravity timed out after {timeout_secs}s."),
            elapsed_ms,
        }
    }

    fn cancelled(elapsed_ms: u64) -> Self {
        Self {
            kind: RouteErrorKind::Cancelled,
            message: "Cancelled.".to_string(),
            elapsed_ms,
        }
    }
}

pub fn agy_timeout() -> Duration {
    let secs = std::env::var("BECK_AGY_TIMEOUT_SECS")
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .map(|s| s.clamp(5, 300))
        .unwrap_or(DEFAULT_AGY_TIMEOUT_SECS);
    Duration::from_secs(secs)
}

pub struct WhisperWorker {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
}

impl WhisperWorker {
    pub fn spawn() -> Result<Self, String> {
        let script_path = resolve_project_file("scripts/transcribe.py")?;
        let mut cmd = Command::new("uv");
        cmd.args(["run", "--python", "3.12"])
            .arg(&script_path)
            .arg("--serve")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("Failed to spawn uv Whisper worker: {e}"))?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "Failed to capture Whisper worker stdin".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "Failed to capture Whisper worker stdout".to_string())?;
        let mut reader = BufReader::new(stdout);

        let mut ready_line = String::new();
        let bytes = reader
            .read_line(&mut ready_line)
            .map_err(|e| format!("Failed waiting for Whisper worker ready signal: {e}"))?;
        if bytes == 0 {
            let _ = child.kill();
            let _ = child.wait();
            return Err("Whisper worker exited before becoming ready".to_string());
        }

        let ready: WorkerReady = serde_json::from_str(ready_line.trim()).map_err(|e| {
            format!(
                "Unexpected Whisper worker ready message '{}': {e}",
                ready_line.trim()
            )
        })?;

        if !ready.ready {
            let _ = child.kill();
            let _ = child.wait();
            return Err("Whisper worker reported ready=false".to_string());
        }

        Ok(Self {
            child,
            stdin: Some(stdin),
            stdout: reader,
        })
    }

    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    pub fn shutdown(&mut self) {
        if let Some(mut stdin) = self.stdin.take() {
            let _ = writeln!(stdin, "__EXIT__");
            let _ = stdin.flush();
            drop(stdin);
        }

        for _ in 0..10 {
            if !self.is_alive() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }

        kill_process_tree(self.child.id(), true);
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    pub fn transcribe(&mut self, wav_path: &Path) -> Result<(String, u128), String> {
        let started = Instant::now();

        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| "Whisper worker stdin is closed".to_string())?;
        writeln!(stdin, "{}", wav_path.display())
            .map_err(|e| format!("Failed to send audio path to Whisper worker: {e}"))?;
        stdin
            .flush()
            .map_err(|e| format!("Failed to flush Whisper worker stdin: {e}"))?;

        let mut response_line = String::new();
        let bytes = self
            .stdout
            .read_line(&mut response_line)
            .map_err(|e| format!("Failed to read response from Whisper worker: {e}"))?;

        let elapsed_ms = started.elapsed().as_millis();

        if bytes == 0 {
            return Err("Whisper worker closed stdout unexpectedly".to_string());
        }

        let resp: WorkerResponse = serde_json::from_str(response_line.trim()).map_err(|e| {
            format!(
                "Invalid JSON from Whisper worker '{}': {e}",
                response_line.trim()
            )
        })?;

        if let Some(err) = resp.error {
            return Err(format!("Transcription failed: {err}"));
        }

        Ok((resp.text, elapsed_ms))
    }
}

impl Drop for WhisperWorker {
    fn drop(&mut self) {
        self.shutdown();
    }
}

pub fn transcribe_with_worker(
    slot: &mut Option<WhisperWorker>,
    wav_path: &Path,
) -> Result<(String, u128), String> {
    let needs_spawn = match slot.as_mut() {
        Some(worker) => !worker.is_alive(),
        None => true,
    };

    if needs_spawn {
        *slot = Some(WhisperWorker::spawn()?);
    }

    let worker = slot.as_mut().expect("worker initialized");
    match worker.transcribe(wav_path) {
        Ok(res) => Ok(res),
        Err(first_err) => {
            if !worker.is_alive() {
                *slot = Some(WhisperWorker::spawn()?);
                let respawned = slot.as_mut().expect("worker respawned");
                respawned.transcribe(wav_path)
            } else {
                Err(first_err)
            }
        }
    }
}

pub fn kill_process_tree(pid: u32, wait: bool) {
    #[cfg(windows)]
    {
        let pid_str = pid.to_string();
        let mut cmd = new_command("taskkill");
        cmd.args(["/PID", &pid_str, "/T", "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if wait {
            let _ = cmd.status();
        } else {
            let _ = cmd.spawn();
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (pid, wait);
    }
}

fn new_command(program: &str) -> Command {
    let mut cmd = Command::new(program);
    cmd.stdin(Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd
}

fn resolve_project_file(relative: &str) -> Result<PathBuf, String> {
    let mut candidates = Vec::new();

    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join(relative));
        if let Some(parent) = cwd.parent() {
            candidates.push(parent.join(relative));
        }
    }

    if let Ok(exe) = std::env::current_exe() {
        if let Some(exe_dir) = exe.parent() {
            candidates.push(exe_dir.join(relative));
        }
    }

    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    if let Some(workspace_root) = manifest_dir.parent() {
        candidates.push(workspace_root.join(relative));
    }

    for path in &candidates {
        if path.is_file() {
            return Ok(path.clone());
        }
    }

    Err(format!(
        "Could not locate '{relative}' (checked {:?})",
        candidates
    ))
}

fn collapse_repeated_phrase(normalized: &str) -> (String, bool) {
    let words: Vec<&str> = normalized.split_whitespace().collect();
    let n = words.len();

    for phrase_len in 1..=4 {
        if n >= phrase_len * 2 && n % phrase_len == 0 {
            let pattern = &words[..phrase_len];
            if words.chunks(phrase_len).all(|chunk| chunk == pattern) {
                return (pattern.join(" "), true);
            }
        }
    }

    (normalized.to_string(), false)
}

fn normalize_transcript(raw: &str) -> (String, bool) {
    let chars: Vec<char> = raw.trim().chars().collect();
    let mut cleaned = String::with_capacity(raw.len());
    for (i, &c) in chars.iter().enumerate() {
        if c == '\'' || c == '\u{2019}' {
            // Strip apostrophes so "what's" -> "whats" and "today's" -> "todays".
            continue;
        }
        if c == '.'
            && i > 0
            && i + 1 < chars.len()
            && chars[i - 1].is_ascii_digit()
            && chars[i + 1].is_ascii_digit()
        {
            // Preserve decimal points inside numbers (e.g., "1.5", "2.5").
            cleaned.push('.');
            continue;
        }
        if c.is_alphanumeric() || c.is_whitespace() {
            cleaned.push(c.to_ascii_lowercase());
        } else {
            cleaned.push(' ');
        }
    }

    let joined = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    collapse_repeated_phrase(&joined)
}

fn strip_command_fillers(normalized: &str) -> &str {
    let mut s = normalized.trim();
    loop {
        let mut changed = false;
        for prefix in LEADING_FILLER_PREFIXES {
            if let Some(rest) = s.strip_prefix(prefix) {
                let rest = rest.trim_start();
                if !rest.is_empty() {
                    s = rest;
                    changed = true;
                }
            }
        }
        for suffix in TRAILING_FILLER_SUFFIXES {
            if let Some(rest) = s.strip_suffix(suffix) {
                let rest = rest.trim_end();
                if !rest.is_empty() {
                    s = rest;
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }
    s
}

fn is_single_word_filler(normalized: &str) -> bool {
    let mut words = normalized.split_whitespace();
    let Some(first) = words.next() else {
        return true;
    };
    if words.next().is_some() {
        return false;
    }
    first.len() <= 1 || FILLER_WORDS.contains(&first)
}

fn is_allowed_url_or_uri(target: &str) -> bool {
    let lower = target.to_ascii_lowercase();
    if lower.starts_with("https://") || lower.starts_with("http://") {
        return true;
    }
    ALLOWED_URI_SCHEMES.iter().any(|scheme| lower.starts_with(scheme))
}

fn validate_shortcuts_config(cfg: &ShortcutsConfig) -> Result<(), String> {
    for (name, target) in &cfg.open {
        match target {
            OpenTarget::Shell(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() || trimmed.chars().any(|c| c.is_control()) {
                    return Err(format!("Invalid open target for '{name}'"));
                }
                if trimmed.contains(':') && !is_allowed_url_or_uri(trimmed) {
                    return Err(format!(
                        "Disallowed URL/URI scheme in shortcuts.json for '{name}'"
                    ));
                }
            }
            OpenTarget::Executable { cmd, .. } => {
                if cmd.trim().is_empty() || cmd.chars().any(|c| c.is_control()) {
                    return Err(format!("Invalid executable path for '{name}'"));
                }
            }
        }
    }
    Ok(())
}

const DEFAULT_SHORTCUTS_JSON: &str = r#"{
  "open": {
    "spotify": "spotify:",
    "discord": {
      "cmd": "%LOCALAPPDATA%\\Discord\\Update.exe",
      "args": ["--processStart", "Discord.exe"]
    },
    "chrome": "chrome",
    "youtube": "https://www.youtube.com"
  },
  "kill_allowlist": {
    "spotify": "Spotify.exe",
    "discord": "Discord.exe",
    "chrome": "chrome.exe"
  }
}
"#;

pub fn shortcuts_file_path(config_dir: &Path) -> PathBuf {
    config_dir.join("shortcuts.json")
}

pub fn ensure_default_shortcuts(config_dir: &Path) -> Result<PathBuf, String> {
    fs::create_dir_all(config_dir)
        .map_err(|e| format!("Failed to create Beck config directory: {e}"))?;
    let path = shortcuts_file_path(config_dir);
    if !path.is_file() {
        fs::write(&path, DEFAULT_SHORTCUTS_JSON)
            .map_err(|e| format!("Failed to write default shortcuts.json: {e}"))?;
    }
    let _ = load_shortcuts(Some(config_dir));
    Ok(path)
}

pub fn wake_word_script_path() -> Result<PathBuf, String> {
    resolve_project_file("scripts/wake_word.py")
}

pub fn tts_script_path() -> Result<PathBuf, String> {
    resolve_project_file("scripts/tts.py")
}

fn load_shortcuts(config_dir: Option<&Path>) -> Result<ShortcutsConfig, String> {
    let lock = SHORTCUTS_CACHE.get_or_init(|| {
        Mutex::new(ShortcutsCache {
            path: None,
            mtime: None,
            config: ShortcutsConfig::default(),
        })
    });

    let mut cache = lock
        .lock()
        .map_err(|_| "Failed to lock shortcuts cache".to_string())?;

    if let Some(dir) = config_dir {
        let target = shortcuts_file_path(dir);
        if cache.path.as_ref() != Some(&target) {
            cache.path = Some(target);
            cache.mtime = None;
        }
    }

    let path = match &cache.path {
        Some(p) => p.clone(),
        None => {
            let resolved = resolve_project_file("shortcuts.json")?;
            cache.path = Some(resolved.clone());
            resolved
        }
    };

    let current_mtime = fs::metadata(&path)
        .and_then(|m| m.modified())
        .ok();

    if cache.mtime.is_some() && cache.mtime == current_mtime {
        return Ok(cache.config.clone());
    }

    let reload_result = fs::read_to_string(&path)
        .map_err(|e| format!("Failed to read shortcuts.json: {e}"))
        .and_then(|content| {
            serde_json::from_str::<ShortcutsConfig>(&content)
                .map_err(|e| format!("Failed to parse shortcuts.json: {e}"))
        })
        .and_then(|cfg| {
            validate_shortcuts_config(&cfg)?;
            Ok(cfg)
        });

    match reload_result {
        Ok(cfg) => {
            cache.config = cfg.clone();
            cache.mtime = current_mtime;
            Ok(cfg)
        }
        Err(err) => {
            eprintln!("shortcuts.json reload error (keeping previous config): {err}");
            if cache.mtime.is_some() {
                Ok(cache.config.clone())
            } else {
                Err(err)
            }
        }
    }
}

fn find_case_insensitive<'a, V>(map: &'a HashMap<String, V>, key: &str) -> Option<&'a V> {
    map.iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v)
}

fn resolve_localappdata(path: &str) -> Result<String, String> {
    if path.contains("%LOCALAPPDATA%") {
        let local_app_data = std::env::var("LOCALAPPDATA")
            .map_err(|e| format!("Failed to resolve LOCALAPPDATA env var: {e}"))?;
        Ok(path.replace("%LOCALAPPDATA%", &local_app_data))
    } else {
        Ok(path.to_string())
    }
}

fn percent_encode_query(input: &str) -> String {
    let mut encoded = String::with_capacity(input.len() * 3);
    for &b in input.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(b as char);
            }
            _ => {
                encoded.push('%');
                encoded.push(char::from_digit((b >> 4) as u32, 16).unwrap().to_ascii_uppercase());
                encoded.push(char::from_digit((b & 0x0f) as u32, 16).unwrap().to_ascii_uppercase());
            }
        }
    }
    encoded
}

fn spawn_open_target(target: &OpenTarget) -> Result<(), String> {
    match target {
        OpenTarget::Shell(uri_or_name) => {
            let trimmed = uri_or_name.trim();
            if trimmed.contains(':') && !is_allowed_url_or_uri(trimmed) {
                return Err("Disallowed URL/URI scheme".to_string());
            }
            win32::open_url_or_uri(trimmed)
        }
        OpenTarget::Executable { cmd, args } => {
            let resolved = resolve_localappdata(cmd)?;
            new_command(&resolved)
                .args(args)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| format!("Failed to launch '{resolved}': {e}"))?;
            Ok(())
        }
    }
}

fn strip_kill_prefix(normalized: &str) -> Option<&str> {
    for prefix in KILL_ALIASES {
        if let Some(rest) = normalized.strip_prefix(prefix) {
            if !rest.is_empty() {
                return Some(rest);
            }
        }
    }
    None
}

fn parse_spoken_word_unit(word: &str) -> Option<i32> {
    match word {
        "zero" | "oh" => Some(0),
        "one" => Some(1),
        "two" | "to" | "too" => Some(2),
        "three" => Some(3),
        "four" | "for" => Some(4),
        "five" => Some(5),
        "six" => Some(6),
        "seven" => Some(7),
        "eight" => Some(8),
        "nine" => Some(9),
        "ten" => Some(10),
        "eleven" => Some(11),
        "twelve" => Some(12),
        "thirteen" => Some(13),
        "fourteen" => Some(14),
        "fifteen" => Some(15),
        "sixteen" => Some(16),
        "seventeen" => Some(17),
        "eighteen" => Some(18),
        "nineteen" => Some(19),
        _ => None,
    }
}

fn parse_spoken_tens(word: &str) -> Option<i32> {
    match word {
        "twenty" => Some(20),
        "thirty" => Some(30),
        "forty" | "fourty" => Some(40),
        "fifty" => Some(50),
        "sixty" => Some(60),
        "seventy" => Some(70),
        "eighty" => Some(80),
        "ninety" => Some(90),
        _ => None,
    }
}

fn parse_spoken_number(raw: &str) -> Option<i32> {
    let trimmed = raw.trim();
    if let Ok(n) = trimmed.parse::<i32>() {
        return Some(n);
    }

    let words: Vec<&str> = trimmed.split_whitespace().collect();
    match words.as_slice() {
        ["hundred"] => Some(100),
        ["one", "hundred"] | ["a", "hundred"] => Some(100),
        [w] => parse_spoken_word_unit(w).or_else(|| parse_spoken_tens(w)),
        [tens, ones] => {
            let t = parse_spoken_tens(tens)?;
            let o = parse_spoken_word_unit(ones)?;
            if (1..=9).contains(&o) {
                Some(t + o)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn parse_set_volume(normalized: &str) -> Option<u8> {
    let rest = normalized
        .strip_prefix("set the volume to ")
        .or_else(|| normalized.strip_prefix("set volume to "))
        .or_else(|| normalized.strip_prefix("volume "))?;
    let trimmed = rest.trim().strip_suffix("percent").unwrap_or(rest).trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed = parse_spoken_number(trimmed)?;
    Some(parsed.clamp(0, 100) as u8)
}

fn parse_google_query(normalized: &str) -> Option<&str> {
    let rest = normalized
        .strip_prefix("search google for ")
        .or_else(|| normalized.strip_prefix("google "))?;
    let query = rest.trim();
    if query.is_empty() {
        None
    } else {
        Some(query)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TimerCommand {
    Start {
        duration_secs: u64,
        label: Option<String>,
    },
    Pause,
    Resume,
    Cancel,
    Check,
}

fn unit_seconds(unit: &str) -> Option<u64> {
    match unit {
        "s" | "sec" | "secs" | "second" | "seconds" => Some(1),
        "m" | "min" | "mins" | "minute" | "minutes" => Some(60),
        "h" | "hr" | "hrs" | "hour" | "hours" => Some(3600),
        _ => None,
    }
}

fn parse_attached_duration(token: &str) -> Option<u64> {
    let bytes = token.as_bytes();
    if bytes.is_empty() || !bytes[0].is_ascii_digit() {
        return None;
    }

    let mut i = 0;
    let mut total: f64 = 0.0;
    let mut segments = 0;

    while i < bytes.len() {
        let num_start = i;
        let mut seen_dot = false;
        while i < bytes.len() {
            if bytes[i].is_ascii_digit() {
                i += 1;
            } else if bytes[i] == b'.' && !seen_dot && i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit() {
                seen_dot = true;
                i += 1;
            } else {
                break;
            }
        }
        if i == num_start {
            return None;
        }
        let value = token[num_start..i].parse::<f64>().ok()?;
        if !value.is_finite() || value < 0.0 {
            return None;
        }

        let unit_start = i;
        while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
            i += 1;
        }
        if i == unit_start {
            return None;
        }
        let mult = unit_seconds(&token[unit_start..i])? as f64;
        total += value * mult;
        segments += 1;
    }

    if segments > 0 {
        Some(total.round().max(0.0) as u64)
    } else {
        None
    }
}

fn parse_timer_word_unit(word: &str) -> Option<u64> {
    match word {
        "zero" => Some(0),
        "one" => Some(1),
        "two" => Some(2),
        "three" => Some(3),
        "four" => Some(4),
        "five" => Some(5),
        "six" => Some(6),
        "seven" => Some(7),
        "eight" => Some(8),
        "nine" => Some(9),
        "ten" => Some(10),
        "eleven" => Some(11),
        "twelve" => Some(12),
        "thirteen" => Some(13),
        "fourteen" => Some(14),
        "fifteen" => Some(15),
        "sixteen" => Some(16),
        "seventeen" => Some(17),
        "eighteen" => Some(18),
        "nineteen" => Some(19),
        _ => None,
    }
}

fn parse_timer_tens(word: &str) -> Option<u64> {
    match word {
        "twenty" => Some(20),
        "thirty" => Some(30),
        "forty" | "fourty" => Some(40),
        "fifty" => Some(50),
        "sixty" => Some(60),
        "seventy" => Some(70),
        "eighty" => Some(80),
        "ninety" => Some(90),
        _ => None,
    }
}

fn parse_timer_number_tokens(tokens: &[&str]) -> Option<(f64, usize)> {
    let first = *tokens.first()?;
    if let Ok(n) = first.parse::<f64>() {
        if n.is_finite() && n >= 0.0 {
            return Some((n, 1));
        }
    }
    if let Some(tens) = parse_timer_tens(first) {
        if let Some(second) = tokens.get(1) {
            if let Some(ones) = parse_timer_word_unit(second) {
                if (1..=9).contains(&ones) {
                    return Some(((tens + ones) as f64, 2));
                }
            }
        }
        return Some((tens as f64, 1));
    }
    if let Some(u) = parse_timer_word_unit(first) {
        return Some((u as f64, 1));
    }
    None
}

fn parse_duration_segment(tokens: &[&str]) -> Option<(u64, usize)> {
    let first = *tokens.first()?;

    if let Some(secs) = parse_attached_duration(first) {
        return Some((secs, 1));
    }

    // Spoken shorthands: "half an hour", "a half hour", "half hour"
    if tokens.len() >= 3
        && ((tokens[0] == "half" && tokens[1] == "an" && tokens[2] == "hour")
            || (tokens[0] == "a" && tokens[1] == "half" && tokens[2] == "hour"))
    {
        return Some((1800, 3));
    }
    if tokens.len() >= 2 && tokens[0] == "half" && tokens[1] == "hour" {
        return Some((1800, 2));
    }

    // Spoken shorthands: "half a minute", "half minute"
    if tokens.len() >= 3 && tokens[0] == "half" && tokens[1] == "a" && tokens[2] == "minute" {
        return Some((30, 3));
    }

    // Spoken shorthands: "[a] couple [of] <unit>"
    if tokens.len() >= 4 && tokens[0] == "a" && tokens[1] == "couple" && tokens[2] == "of" {
        if let Some(mult) = unit_seconds(tokens[3]) {
            return Some((2u64.saturating_mul(mult), 4));
        }
    }
    if tokens.len() >= 3 && tokens[0] == "a" && tokens[1] == "couple" {
        if let Some(mult) = unit_seconds(tokens[2]) {
            return Some((2u64.saturating_mul(mult), 3));
        }
    }
    if tokens.len() >= 3 && tokens[0] == "couple" && tokens[1] == "of" {
        if let Some(mult) = unit_seconds(tokens[2]) {
            return Some((2u64.saturating_mul(mult), 3));
        }
    }
    if tokens.len() >= 2 && tokens[0] == "couple" {
        if let Some(mult) = unit_seconds(tokens[1]) {
            return Some((2u64.saturating_mul(mult), 2));
        }
    }

    // Spoken shorthands: "a <unit>" / "an <unit>"
    if tokens.len() >= 2 && (tokens[0] == "a" || tokens[0] == "an") {
        if let Some(mult) = unit_seconds(tokens[1]) {
            return Some((mult, 2));
        }
    }

    // Standard "<number> [and a half] <unit>"
    let (value, num_consumed) = parse_timer_number_tokens(tokens)?;
    if tokens.len() >= num_consumed + 4
        && tokens[num_consumed] == "and"
        && tokens[num_consumed + 1] == "a"
        && tokens[num_consumed + 2] == "half"
    {
        if let Some(mult) = unit_seconds(tokens[num_consumed + 3]) {
            let secs = ((value + 0.5) * mult as f64).round().max(0.0) as u64;
            return Some((secs, num_consumed + 4));
        }
    }
    let unit = *tokens.get(num_consumed)?;
    let mult = unit_seconds(unit)?;
    let secs = (value * mult as f64).round().max(0.0) as u64;
    Some((secs, num_consumed + 1))
}

fn parse_duration_tokens(tokens: &[&str]) -> Option<(u64, usize)> {
    let (mut total, mut pos) = parse_duration_segment(tokens)?;

    while pos < tokens.len() {
        let try_pos = if tokens[pos] == "and" { pos + 1 } else { pos };
        if let Some((seg_secs, seg_consumed)) = parse_duration_segment(&tokens[try_pos..]) {
            total = total.saturating_add(seg_secs);
            pos = try_pos + seg_consumed;
        } else {
            break;
        }
    }

    Some((total, pos))
}

fn strip_trailing_timer_filler(normalized: &str) -> &str {
    let mut s = normalized.trim();
    loop {
        if let Some(rest) = s.strip_suffix(" thank you") {
            s = rest.trim_end();
        } else if let Some(rest) = s.strip_suffix(" please") {
            s = rest.trim_end();
        } else if let Some(rest) = s.strip_suffix(" thanks") {
            s = rest.trim_end();
        } else {
            break;
        }
    }
    s
}

fn extract_trailing_label(rest: &[&str], prefixes: &[&str]) -> Option<Option<String>> {
    if rest.is_empty() {
        return Some(None);
    }
    if prefixes.contains(&rest[0]) && rest.len() > 1 {
        return Some(Some(rest[1..].join(" ")));
    }
    None
}

pub fn parse_timer_command(normalized: &str) -> Option<TimerCommand> {
    let s = strip_trailing_timer_filler(normalized);
    if s.is_empty() {
        return None;
    }

    // Pause aliases (never bare "pause").
    if matches!(
        s,
        "pause timer"
            | "pause the timer"
            | "pause time"
            | "pause the time"
            | "pause countdown"
            | "pause the countdown"
            | "hold timer"
            | "hold the timer"
            | "hold time"
            | "hold the time"
            | "freeze timer"
            | "freeze the timer"
            | "freeze time"
            | "freeze the time"
    ) {
        return Some(TimerCommand::Pause);
    }

    // Resume aliases (never bare "resume").
    if matches!(
        s,
        "resume timer"
            | "resume the timer"
            | "resume time"
            | "resume the time"
            | "resume countdown"
            | "resume the countdown"
            | "unpause timer"
            | "unpause the timer"
            | "unpause time"
            | "unpause the time"
            | "continue timer"
            | "continue the timer"
            | "continue time"
            | "continue the time"
    ) {
        return Some(TimerCommand::Resume);
    }

    // Cancel / stop aliases (never bare "stop").
    if matches!(
        s,
        "cancel timer"
            | "cancel the timer"
            | "cancel time"
            | "cancel the time"
            | "cancel countdown"
            | "cancel the countdown"
            | "stop timer"
            | "stop the timer"
            | "stop time"
            | "stop the time"
            | "stop countdown"
            | "stop the countdown"
            | "clear timer"
            | "clear the timer"
            | "clear time"
            | "clear the time"
            | "delete timer"
            | "delete the timer"
            | "delete time"
            | "delete the time"
            | "kill timer"
            | "kill the timer"
            | "kill time"
            | "kill the time"
            | "end timer"
            | "end the timer"
            | "end time"
            | "end the time"
            | "dismiss timer"
            | "dismiss the timer"
            | "dismiss time"
            | "dismiss the time"
            | "reset timer"
            | "reset the timer"
            | "reset time"
            | "reset the time"
    ) {
        return Some(TimerCommand::Cancel);
    }

    // Check remaining aliases (never "what time is it").
    if matches!(
        s,
        "how much time left"
            | "how much time is left"
            | "how much time left on the timer"
            | "how much time is left on the timer"
            | "how long left"
            | "how long is left"
            | "how long left on the timer"
            | "how long is left on the timer"
            | "time left"
            | "time remaining"
            | "check timer"
            | "check the timer"
            | "timer status"
            | "whats the timer"
            | "what is the timer"
            | "whats left on the timer"
            | "what is left on the timer"
    ) {
        return Some(TimerCommand::Check);
    }

    // Start alias: "remind me in <dur> [to/for <label>]"
    if let Some(rest_str) = s.strip_prefix("remind me in ") {
        let tokens: Vec<&str> = rest_str.split_whitespace().collect();
        let (duration_secs, consumed) = parse_duration_tokens(&tokens)?;
        let label = extract_trailing_label(&tokens[consumed..], &["to", "for"])?;
        return Some(TimerCommand::Start {
            duration_secs,
            label,
        });
    }

    // Start aliases:
    // - "(set|sit|sat|said|start) [a|the] (timer|time|countdown) [for|from] <dur> [for/called/named <label>]"
    // - "(timer|countdown) [for|from] <dur> [for/called/named <label>]"
    let tokens: Vec<&str> = s.split_whitespace().collect();
    if let Some(&first) = tokens.first() {
        let after_header: Option<&[&str]> = if matches!(first, "timer" | "countdown") {
            Some(&tokens[1..])
        } else if matches!(first, "set" | "sit" | "sat" | "said" | "start") {
            let mut idx = 1;
            if matches!(tokens.get(idx), Some(&"a" | &"the")) {
                idx += 1;
            }
            if matches!(tokens.get(idx), Some(&"timer" | &"time" | &"countdown")) {
                Some(&tokens[idx + 1..])
            } else {
                None
            }
        } else {
            None
        };

        if let Some(rest) = after_header {
            let start_idx = usize::from(matches!(rest.first(), Some(&"for" | &"from")));
            if let Some((duration_secs, consumed)) = parse_duration_tokens(&rest[start_idx..]) {
                if let Some(label) = extract_trailing_label(
                    &rest[start_idx + consumed..],
                    &["for", "called", "named"],
                ) {
                    return Some(TimerCommand::Start {
                        duration_secs,
                        label,
                    });
                }
            }
        }
    }

    // Start aliases:
    // - "(set|sit|sat|said|start) [a|the] <dur> [label] (timer|time|countdown) [for/called/named <label>]"
    // - "[a|the] <dur> [label] (timer|countdown) [for/called/named <label>]" (e.g., "10 minute timer", "half an hour timer")
    let has_start_verb = matches!(
        tokens.first(),
        Some(&"set" | &"sit" | &"sat" | &"said" | &"start")
    );
    let dur_base = if has_start_verb {
        &tokens[1..]
    } else {
        &tokens[..]
    };
    let parsed = parse_duration_tokens(dur_base).or_else(|| {
        if matches!(dur_base.first(), Some(&"a" | &"the")) {
            parse_duration_tokens(&dur_base[1..]).map(|(dur, c)| (dur, c + 1))
        } else {
            None
        }
    });

    if let Some((duration_secs, consumed)) = parsed {
        let tail = &dur_base[consumed..];
        let is_valid_suffix = |w: &&str| {
            if has_start_verb {
                matches!(*w, "timer" | "time" | "countdown")
            } else {
                matches!(*w, "timer" | "countdown")
            }
        };
        if !tail.is_empty() {
            if tail.last().is_some_and(is_valid_suffix) {
                let mid = &tail[..tail.len() - 1];
                let label = if mid.is_empty() {
                    None
                } else {
                    Some(mid.join(" "))
                };
                return Some(TimerCommand::Start {
                    duration_secs,
                    label,
                });
            }
            if tail.first().is_some_and(is_valid_suffix) {
                let label = extract_trailing_label(&tail[1..], &["for", "called", "named"])?;
                return Some(TimerCommand::Start {
                    duration_secs,
                    label,
                });
            }
        }
    }

    None
}

enum LocalAction<'a> {
    Time,
    Date,
    Timer(TimerCommand),
    MediaPlayPause,
    MediaNext,
    MediaPrev,
    VolumeMute(Option<bool>),
    VolumeUp,
    VolumeDown,
    VolumeSet(u8),
    GoogleSearch(&'a str),
    LockScreen,
    SleepComputer,
}

fn match_builtin_local(normalized: &str) -> Option<LocalAction<'_>> {
    let cmd = strip_command_fillers(normalized);
    match cmd {
        "what time is it" | "what is the time" | "current time" | "whats the time" | "tell me the time" => {
            Some(LocalAction::Time)
        }
        "date"
        | "what date"
        | "what day"
        | "what day is it"
        | "whats the date"
        | "what is the date"
        | "todays date"
        | "today date"
        | "current date"
        | "to days date"
        | "today is date" => Some(LocalAction::Date),
        "play" | "pause" | "paws" | "play pause" | "resume" | "play music" | "pause music" => {
            Some(LocalAction::MediaPlayPause)
        }
        "next" | "next track" | "next song" | "skip" | "skip song" | "skip track" => {
            Some(LocalAction::MediaNext)
        }
        "previous" | "previous track" | "previous song" | "last song" => {
            Some(LocalAction::MediaPrev)
        }
        "mute" | "mute volume" | "mute audio" => Some(LocalAction::VolumeMute(Some(true))),
        "unmute" | "on mute" | "unmute volume" | "unmute audio" => {
            Some(LocalAction::VolumeMute(Some(false)))
        }
        "toggle mute" => Some(LocalAction::VolumeMute(None)),
        "volume up"
        | "turn it up"
        | "turn up volume"
        | "turn up the volume"
        | "increase volume"
        | "raise volume"
        | "louder" => Some(LocalAction::VolumeUp),
        "volume down"
        | "turn it down"
        | "turn down volume"
        | "turn down the volume"
        | "decrease volume"
        | "lower volume"
        | "quieter" => Some(LocalAction::VolumeDown),
        "lock" | "lock screen" | "lock the screen" | "lock computer" | "lock my computer"
        | "lock my pc" => Some(LocalAction::LockScreen),
        "sleep" | "put computer to sleep" | "sleep computer" | "sleep my computer" => {
            Some(LocalAction::SleepComputer)
        }
        _ => {
            if let Some(timer_cmd) = parse_timer_command(cmd) {
                Some(LocalAction::Timer(timer_cmd))
            } else if let Some(level) = parse_set_volume(cmd) {
                Some(LocalAction::VolumeSet(level))
            } else if let Some(query) = parse_google_query(cmd) {
                Some(LocalAction::GoogleSearch(query))
            } else {
                None
            }
        }
    }
}

fn builtin_detail(action: &LocalAction<'_>) -> &'static str {
    match action {
        LocalAction::Time => "time",
        LocalAction::Date => "date",
        LocalAction::Timer(_) => "timer",
        LocalAction::MediaPlayPause | LocalAction::MediaNext | LocalAction::MediaPrev => "media",
        LocalAction::VolumeMute(_)
        | LocalAction::VolumeUp
        | LocalAction::VolumeDown
        | LocalAction::VolumeSet(_) => "volume",
        LocalAction::GoogleSearch(_) => "search",
        LocalAction::LockScreen | LocalAction::SleepComputer => "system",
    }
}

const WEB_DOMAIN_SUFFIXES: &[&str] = &[
    ".com", ".org", ".net", ".io", ".dev", ".ai", ".edu", ".gov",
];

const WEB_PHRASES: &[&str] = &[
    "summarize",
    "fetch",
    "read this page",
    "read the page",
    "check website",
    "check the site",
    "open and read",
    "scrape",
];

const FILE_PHRASES: &[&str] = &[
    "file",
    "files",
    "folder",
    "folders",
    "directory",
    "desktop",
    "documents",
    "list my",
    "read my",
    "find my",
    "search my",
    "notes",
    "note",
];

const FILE_EXTENSIONS: &[&str] = &[".txt", ".md", ".pdf", ".json", ".csv"];

fn has_word_boundary_phrase(haystack: &str, needle: &str) -> bool {
    let bytes = haystack.as_bytes();
    let mut start = 0;
    while let Some(pos) = haystack[start..].find(needle) {
        let abs = start + pos;
        let end = abs + needle.len();
        let left_ok = abs == 0 || !bytes[abs - 1].is_ascii_alphanumeric();
        let right_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

fn has_domain_suffix(raw_lower: &str, suffix: &str) -> bool {
    let bytes = raw_lower.as_bytes();
    let mut start = 0;
    while let Some(pos) = raw_lower[start..].find(suffix) {
        let abs = start + pos;
        let end = abs + suffix.len();
        let left_ok = abs > 0 && bytes[abs - 1].is_ascii_alphanumeric();
        let right_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

fn has_file_extension(raw_lower: &str, ext: &str) -> bool {
    let bytes = raw_lower.as_bytes();
    let mut start = 0;
    while let Some(pos) = raw_lower[start..].find(ext) {
        let abs = start + pos;
        let end = abs + ext.len();
        let right_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if right_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

pub fn classify_mcp_profile(raw_transcript: &str, normalized: &str) -> McpProfile {
    let raw_lower = raw_transcript.to_ascii_lowercase();

    let is_web = raw_lower.contains("http://")
        || raw_lower.contains("https://")
        || raw_lower.contains("www.")
        || WEB_DOMAIN_SUFFIXES
            .iter()
            .any(|s| has_domain_suffix(&raw_lower, s))
        || WEB_PHRASES
            .iter()
            .any(|p| has_word_boundary_phrase(normalized, p));

    let is_files = FILE_PHRASES
        .iter()
        .any(|p| has_word_boundary_phrase(normalized, p))
        || FILE_EXTENSIONS
            .iter()
            .any(|ext| has_file_extension(&raw_lower, ext));

    match (is_web, is_files) {
        (true, true) => McpProfile::BlockedCombo,
        (true, false) => McpProfile::Web,
        (false, true) => McpProfile::Files,
        (false, false) => McpProfile::None,
    }
}

pub fn predict_target(transcript: &str, config_dir: Option<&Path>) -> (&'static str, &'static str) {
    let (normalized, _) = normalize_transcript(transcript);
    if normalized.is_empty() {
        return ("local", "ignored");
    }
    let command = strip_command_fillers(&normalized);
    if let Some(action) = match_builtin_local(command) {
        return ("local", builtin_detail(&action));
    }
    if is_single_word_filler(&normalized) || is_single_word_filler(command) {
        return ("local", "ignored");
    }
    if let Ok(shortcuts) = load_shortcuts(config_dir) {
        if let Some(app) = command.strip_prefix("open ") {
            if find_case_insensitive(&shortcuts.open, app).is_some() {
                return ("local", "open");
            }
        }
        if let Some(app) = strip_kill_prefix(command) {
            if find_case_insensitive(&shortcuts.kill_allowlist, app).is_some() {
                return ("local", "kill");
            }
        }
    }
    if macros::is_list_macros_command(command) {
        return ("local", "info");
    }
    let macro_cfg = macros::load_macros(config_dir);
    if macros::match_macro(command, &macro_cfg).is_some() {
        return ("local", "macro");
    }
    if strip_kill_prefix(command).is_some() {
        return ("local", "blocked");
    }
    match classify_mcp_profile(transcript, command) {
        McpProfile::BlockedCombo => ("local", "blocked"),
        McpProfile::Web => ("agy", "web"),
        McpProfile::Files => ("agy", "files"),
        McpProfile::None => ("agy", ""),
    }
}

pub fn route_transcript(
    transcript: &str,
    active_agy_pid: &Mutex<Option<u32>>,
    cancel_flag: &Arc<AtomicBool>,
    mcp_workspace_dir: Option<&Path>,
    timer: &TimerManager,
) -> Result<RouteOutcome, RouteError> {
    let started = Instant::now();
    let (normalized, was_deduped) = normalize_transcript(transcript);

    if normalized.is_empty() {
        return Ok(RouteOutcome {
            target: "local".to_string(),
            detail: "ignored".to_string(),
            output: "(no speech detected — skipped agy)".to_string(),
            elapsed_ms: started.elapsed().as_millis(),
        });
    }

    let command = strip_command_fillers(&normalized);

    if let Some(action) = match_builtin_local(command) {
        let detail = builtin_detail(&action).to_string();
        let output = match action {
            LocalAction::Time => Local::now().format("%-I:%M %p").to_string(),
            LocalAction::Date => Local::now().format("%A, %B %-d, %Y").to_string(),
            LocalAction::Timer(cmd) => match cmd {
                TimerCommand::Start {
                    duration_secs,
                    label,
                } => match timer.start(duration_secs, label) {
                    Ok(msg) => msg,
                    Err(msg) => msg,
                },
                TimerCommand::Pause => timer.pause(),
                TimerCommand::Resume => timer.resume(),
                TimerCommand::Cancel => timer.cancel(),
                TimerCommand::Check => timer.remaining().1,
            },
            LocalAction::MediaPlayPause => {
                win32::media_play_pause()
                    .map_err(|e| RouteError::error(e, started.elapsed().as_millis() as u64))?;
                "Toggled playback".to_string()
            }
            LocalAction::MediaNext => {
                win32::media_next_track()
                    .map_err(|e| RouteError::error(e, started.elapsed().as_millis() as u64))?;
                "Next track".to_string()
            }
            LocalAction::MediaPrev => {
                win32::media_prev_track()
                    .map_err(|e| RouteError::error(e, started.elapsed().as_millis() as u64))?;
                "Previous track".to_string()
            }
            LocalAction::VolumeMute(target) => match target {
                Some(muted) => {
                    win32::set_master_mute(muted)
                        .map_err(|e| RouteError::error(e, started.elapsed().as_millis() as u64))?;
                    if muted {
                        "Muted".to_string()
                    } else {
                        "Unmuted".to_string()
                    }
                }
                None => {
                    let muted = win32::volume_mute()
                        .map_err(|e| RouteError::error(e, started.elapsed().as_millis() as u64))?;
                    if muted {
                        "Muted".to_string()
                    } else {
                        "Unmuted".to_string()
                    }
                }
            },
            LocalAction::VolumeUp => {
                win32::volume_up_step()
                    .map_err(|e| RouteError::error(e, started.elapsed().as_millis() as u64))?;
                "Volume up".to_string()
            }
            LocalAction::VolumeDown => {
                win32::volume_down_step()
                    .map_err(|e| RouteError::error(e, started.elapsed().as_millis() as u64))?;
                "Volume down".to_string()
            }
            LocalAction::VolumeSet(level) => {
                win32::set_master_volume(level)
                    .map_err(|e| RouteError::error(e, started.elapsed().as_millis() as u64))?;
                format!("Volume set to {level}%")
            }
            LocalAction::GoogleSearch(query) => {
                let encoded = percent_encode_query(query);
                let url = format!("https://www.google.com/search?q={encoded}");
                win32::open_url_or_uri(&url)
                    .map_err(|e| RouteError::error(e, started.elapsed().as_millis() as u64))?;
                "Searching Google...".to_string()
            }
            LocalAction::LockScreen => {
                win32::lock_workstation()
                    .map_err(|e| RouteError::error(e, started.elapsed().as_millis() as u64))?;
                "Locked screen".to_string()
            }
            LocalAction::SleepComputer => {
                win32::sleep_computer()
                    .map_err(|e| RouteError::error(e, started.elapsed().as_millis() as u64))?;
                "Going to sleep...".to_string()
            }
        };

        return Ok(RouteOutcome {
            target: "local".to_string(),
            detail,
            output,
            elapsed_ms: started.elapsed().as_millis(),
        });
    }

    if is_single_word_filler(&normalized) || is_single_word_filler(command) {
        return Ok(RouteOutcome {
            target: "local".to_string(),
            detail: "ignored".to_string(),
            output: format!("Ignored filler/noise '{normalized}' (skipped agy)"),
            elapsed_ms: started.elapsed().as_millis(),
        });
    }

    let shortcuts = load_shortcuts(mcp_workspace_dir)
        .map_err(|e| RouteError::error(e, started.elapsed().as_millis() as u64))?;

    if let Some(app) = command.strip_prefix("open ") {
        if let Some(target) = find_case_insensitive(&shortcuts.open, app) {
            spawn_open_target(target)
                .map_err(|e| RouteError::error(e, started.elapsed().as_millis() as u64))?;

            return Ok(RouteOutcome {
                target: "local".to_string(),
                detail: "open".to_string(),
                output: format!("Opened {app}"),
                elapsed_ms: started.elapsed().as_millis(),
            });
        }
    }

    if let Some(app) = strip_kill_prefix(command) {
        if let Some(exe) = find_case_insensitive(&shortcuts.kill_allowlist, app) {
            if !win32::is_process_running(exe) {
                return Ok(RouteOutcome {
                    target: "local".to_string(),
                    detail: "info".to_string(),
                    output: format!("{app} isn't running"),
                    elapsed_ms: started.elapsed().as_millis(),
                });
            }

            win32::close_process(exe, true)
                .map_err(|e| RouteError::error(e, started.elapsed().as_millis() as u64))?;

            return Ok(RouteOutcome {
                target: "local".to_string(),
                detail: "kill".to_string(),
                output: format!("Closed {app}"),
                elapsed_ms: started.elapsed().as_millis(),
            });
        }
    }

    if macros::is_list_macros_command(command) {
        let macro_cfg = macros::load_macros(mcp_workspace_dir);
        return Ok(RouteOutcome {
            target: "local".to_string(),
            detail: "info".to_string(),
            output: macros::format_macros_list(&macro_cfg),
            elapsed_ms: started.elapsed().as_millis(),
        });
    }

    let macro_cfg = macros::load_macros(mcp_workspace_dir);
    if let Some(macro_def) = macros::match_macro(command, &macro_cfg) {
        let report = macros::execute_macro(macro_def);
        let detail = if report.failed() > 0 { "info" } else { "macro" };
        return Ok(RouteOutcome {
            target: "local".to_string(),
            detail: detail.to_string(),
            output: report.format_summary(&macro_def.name),
            elapsed_ms: started.elapsed().as_millis(),
        });
    }

    if let Some(app) = strip_kill_prefix(command) {
        return Ok(RouteOutcome {
            target: "local".to_string(),
            detail: "blocked".to_string(),
            output: format!("Blocked: '{app}' is not in shortcuts.json kill_allowlist"),
            elapsed_ms: started.elapsed().as_millis(),
        });
    }

    let profile = classify_mcp_profile(transcript, command);
    if profile == McpProfile::BlockedCombo {
        return Ok(RouteOutcome {
            target: "local".to_string(),
            detail: "blocked".to_string(),
            output: "For security, Beck can't combine web fetching and local files in one command. Run them separately.".to_string(),
            elapsed_ms: started.elapsed().as_millis(),
        });
    }

    if cancel_flag.load(Ordering::SeqCst) {
        return Err(RouteError::cancelled(started.elapsed().as_millis() as u64));
    }

    let prompt = if was_deduped {
        normalized.as_str()
    } else {
        transcript
    };

    let mut agy_cmd = new_command("agy");
    agy_cmd
        .args(["-p", prompt, "--mode", "auto"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    if let Some(config_dir) = mcp_workspace_dir {
        if let Some(workspace_dir) = mcp::prepare_profile_workspace(config_dir, profile) {
            agy_cmd.current_dir(workspace_dir);
        }
    }

    let mut child = agy_cmd.spawn().map_err(|e| {
        RouteError::error(
            format!("Couldn't start Antigravity: {e}"),
            started.elapsed().as_millis() as u64,
        )
    })?;

    let pid = child.id();
    if let Ok(mut guard) = active_agy_pid.lock() {
        *guard = Some(pid);
    }

    let stdout_handle = child.stdout.take().map(|mut s| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = s.read_to_end(&mut buf);
            buf
        })
    });
    let stderr_handle = child.stderr.take().map(|mut s| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = s.read_to_end(&mut buf);
            buf
        })
    });

    let timeout = agy_timeout();
    let agy_started = Instant::now();
    let exit_status = loop {
        if cancel_flag.load(Ordering::SeqCst) {
            kill_process_tree(pid, true);
            let _ = child.kill();
            let _ = child.wait();
            if let Ok(mut guard) = active_agy_pid.lock() {
                if *guard == Some(pid) {
                    *guard = None;
                }
            }
            return Err(RouteError::cancelled(started.elapsed().as_millis() as u64));
        }

        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if agy_started.elapsed() >= timeout {
                    kill_process_tree(pid, true);
                    let _ = child.kill();
                    let _ = child.wait();
                    if let Ok(mut guard) = active_agy_pid.lock() {
                        if *guard == Some(pid) {
                            *guard = None;
                        }
                    }
                    return Err(RouteError::timeout(
                        timeout.as_secs(),
                        started.elapsed().as_millis() as u64,
                    ));
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(err) => {
                kill_process_tree(pid, true);
                let _ = child.kill();
                let _ = child.wait();
                if let Ok(mut guard) = active_agy_pid.lock() {
                    if *guard == Some(pid) {
                        *guard = None;
                    }
                }
                return Err(RouteError::error(
                    format!("Antigravity process error: {err}"),
                    started.elapsed().as_millis() as u64,
                ));
            }
        }
    };

    if let Ok(mut guard) = active_agy_pid.lock() {
        if *guard == Some(pid) {
            *guard = None;
        }
    }

    if cancel_flag.load(Ordering::SeqCst) {
        return Err(RouteError::cancelled(started.elapsed().as_millis() as u64));
    }

    let stdout_bytes = stdout_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let stderr_bytes = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();

    let elapsed_ms = started.elapsed().as_millis();
    let stdout = String::from_utf8_lossy(&stdout_bytes).trim().to_string();
    let stderr = String::from_utf8_lossy(&stderr_bytes).trim().to_string();

    if !exit_status.success() {
        let raw_detail = if !stderr.is_empty() { &stderr } else { &stdout };
        let summary = raw_detail
            .lines()
            .find(|l| !l.trim().is_empty())
            .map(|l| l.trim())
            .unwrap_or("Unexpected error");
        return Err(RouteError::error(
            format!("Antigravity failed: {summary}"),
            elapsed_ms as u64,
        ));
    }

    let result_text = if !stdout.is_empty() {
        stdout
    } else if !stderr.is_empty() {
        stderr
    } else {
        return Err(RouteError::error(
            "Antigravity returned an empty response.",
            elapsed_ms as u64,
        ));
    };

    let profile_detail = match profile {
        McpProfile::Web => "web",
        McpProfile::Files => "files",
        McpProfile::None | McpProfile::BlockedCombo => "",
    };

    Ok(RouteOutcome {
        target: "agy".to_string(),
        detail: profile_detail.to_string(),
        output: result_text,
        elapsed_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(raw: &str) -> Option<TimerCommand> {
        let (norm, _) = normalize_transcript(raw);
        parse_timer_command(strip_command_fillers(&norm))
    }

    #[test]
    fn parses_single_and_compound_durations() {
        assert_eq!(
            parse("timer 30s"),
            Some(TimerCommand::Start {
                duration_secs: 30,
                label: None
            })
        );
        assert_eq!(
            parse("set a timer for 1h 15m"),
            Some(TimerCommand::Start {
                duration_secs: 4500,
                label: None
            })
        );
        assert_eq!(
            parse("countdown for 2 minutes 30 seconds"),
            Some(TimerCommand::Start {
                duration_secs: 150,
                label: None
            })
        );
        assert_eq!(
            parse("timer 1m30s"),
            Some(TimerCommand::Start {
                duration_secs: 90,
                label: None
            })
        );
        assert_eq!(
            parse("set timer for 1 hour and 15 minutes"),
            Some(TimerCommand::Start {
                duration_secs: 4500,
                label: None
            })
        );
    }

    #[test]
    fn parses_spoken_shorthands_and_number_words() {
        assert_eq!(
            parse("set a timer for a second"),
            Some(TimerCommand::Start {
                duration_secs: 1,
                label: None
            })
        );
        assert_eq!(
            parse("set a minute timer"),
            Some(TimerCommand::Start {
                duration_secs: 60,
                label: None
            })
        );
        assert_eq!(
            parse("timer for an hour"),
            Some(TimerCommand::Start {
                duration_secs: 3600,
                label: None
            })
        );
        assert_eq!(
            parse("set a timer for half an hour"),
            Some(TimerCommand::Start {
                duration_secs: 1800,
                label: None
            })
        );
        assert_eq!(
            parse("set a timer for a couple minutes"),
            Some(TimerCommand::Start {
                duration_secs: 120,
                label: None
            })
        );
        assert_eq!(
            parse("start a five minute timer"),
            Some(TimerCommand::Start {
                duration_secs: 300,
                label: None
            })
        );
        assert_eq!(
            parse("timer for forty-five seconds"),
            Some(TimerCommand::Start {
                duration_secs: 45,
                label: None
            })
        );
    }

    #[test]
    fn extracts_labels_and_handles_zero_duration() {
        assert_eq!(
            parse("Set a 5 minute coffee timer."),
            Some(TimerCommand::Start {
                duration_secs: 300,
                label: Some("coffee".to_string())
            })
        );
        assert_eq!(
            parse("timer for 10 minutes called pasta"),
            Some(TimerCommand::Start {
                duration_secs: 600,
                label: Some("pasta".to_string())
            })
        );
        assert_eq!(
            parse("remind me in 15 minutes to stretch"),
            Some(TimerCommand::Start {
                duration_secs: 900,
                label: Some("stretch".to_string())
            })
        );
        assert_eq!(
            parse("set a timer for 0 seconds"),
            Some(TimerCommand::Start {
                duration_secs: 0,
                label: None
            })
        );
    }

    #[test]
    fn matches_all_control_and_query_alias_groups() {
        for cmd in [
            "pause timer",
            "pause the timer",
            "pause countdown",
            "hold timer",
            "hold the timer",
            "freeze timer",
            "pause timer please!",
        ] {
            assert_eq!(parse(cmd), Some(TimerCommand::Pause), "failed for {cmd}");
        }

        for cmd in [
            "resume timer",
            "resume the timer",
            "unpause timer",
            "unpause the timer",
            "continue timer",
            "continue the timer",
        ] {
            assert_eq!(parse(cmd), Some(TimerCommand::Resume), "failed for {cmd}");
        }

        for cmd in [
            "cancel timer",
            "cancel the timer",
            "stop timer",
            "stop the timer",
            "clear timer",
            "clear the timer",
            "delete timer",
            "kill timer",
            "end timer",
            "dismiss timer",
            "reset timer",
        ] {
            assert_eq!(parse(cmd), Some(TimerCommand::Cancel), "failed for {cmd}");
        }

        for cmd in [
            "how much time left",
            "how much time is left?",
            "how long left",
            "how long is left",
            "time left",
            "time remaining",
            "check timer",
            "check the timer",
            "timer status",
            "what's the timer",
            "whats the timer",
        ] {
            assert_eq!(parse(cmd), Some(TimerCommand::Check), "failed for {cmd}");
        }
    }

    #[test]
    fn avoids_collisions_with_clock_media_and_general_queries() {
        assert_eq!(predict_target("what time is it", None), ("local", "time"));
        assert_eq!(predict_target("pause", None), ("local", "media"));
        assert_eq!(predict_target("resume", None), ("local", "media"));
        for non_timer in [
            "what time is it",
            "what's the time",
            "check the time",
            "tell me the time",
            "it is time for bed",
            "he sat for 10 seconds",
            "pause",
            "resume",
            "stop",
            "what is a timer in rust",
        ] {
            assert_eq!(parse(non_timer), None, "should not match '{non_timer}'");
        }
        assert_eq!(predict_target("what is a timer in rust", None), ("agy", ""));
    }

    #[test]
    fn matches_anchored_whisper_mistranscriptions() {
        assert_eq!(
            parse("sit a timer for 10 seconds"),
            Some(TimerCommand::Start {
                duration_secs: 10,
                label: None
            })
        );
        assert_eq!(
            parse("sat a 5 minute coffee time"),
            Some(TimerCommand::Start {
                duration_secs: 300,
                label: Some("coffee".to_string())
            })
        );
        assert_eq!(
            parse("said a timer for 2 minutes"),
            Some(TimerCommand::Start {
                duration_secs: 120,
                label: None
            })
        );
        assert_eq!(
            parse("set a 10 second coffee time"),
            Some(TimerCommand::Start {
                duration_secs: 10,
                label: Some("coffee".to_string())
            })
        );
        assert_eq!(
            parse("set time for 30 seconds"),
            Some(TimerCommand::Start {
                duration_secs: 30,
                label: None
            })
        );
        assert_eq!(parse("pause the time"), Some(TimerCommand::Pause));
        assert_eq!(parse("resume the time"), Some(TimerCommand::Resume));
        assert_eq!(parse("cancel the time"), Some(TimerCommand::Cancel));
    }

    #[test]
    fn handles_flexible_timer_phrasings_decimals_and_fillers() {
        assert_eq!(
            parse("Set the timer for 10 minutes."),
            Some(TimerCommand::Start {
                duration_secs: 600,
                label: None
            })
        );
        assert_eq!(
            parse("set a timer for ten seconds"),
            Some(TimerCommand::Start {
                duration_secs: 10,
                label: None
            })
        );
        assert_eq!(
            parse("10 minute timer"),
            Some(TimerCommand::Start {
                duration_secs: 600,
                label: None
            })
        );
        assert_eq!(
            parse("start timer 1 hour 30 minutes"),
            Some(TimerCommand::Start {
                duration_secs: 5400,
                label: None
            })
        );
        assert_eq!(
            parse("half an hour timer"),
            Some(TimerCommand::Start {
                duration_secs: 1800,
                label: None
            })
        );
        assert_eq!(
            parse("hey beck please set a timer for 2.5 minutes"),
            Some(TimerCommand::Start {
                duration_secs: 150,
                label: None
            })
        );
        assert_eq!(
            parse("countdown from 45 seconds"),
            Some(TimerCommand::Start {
                duration_secs: 45,
                label: None
            })
        );
        assert_eq!(
            parse("set a timer for 1.5 minutes"),
            Some(TimerCommand::Start {
                duration_secs: 90,
                label: None
            })
        );
        assert_eq!(
            parse("1.5m timer"),
            Some(TimerCommand::Start {
                duration_secs: 90,
                label: None
            })
        );
        assert_eq!(
            parse("can you cancel the timer please?"),
            Some(TimerCommand::Cancel)
        );
        assert_eq!(
            parse("hey beck how much time is left on the timer"),
            Some(TimerCommand::Check)
        );
    }

    #[test]
    fn routes_non_timer_questions_local_fillers_macros_and_mcp_profiles() {
        // Non-timer sentences containing "timer" must still route to agy.
        assert_eq!(parse("what is a watchdog timer?"), None);
        assert_eq!(
            predict_target("what is a watchdog timer?", None),
            ("agy", "")
        );

        // Local commands with polite / wake-word filler prefixes stay local.
        assert_eq!(
            predict_target("Hey Beck, please set the timer for 10 minutes.", None),
            ("local", "timer")
        );
        assert_eq!(
            predict_target("Beck, can you mute please?", None),
            ("local", "volume")
        );
        assert_eq!(
            predict_target("Could you lock the screen?", None),
            ("local", "system")
        );
        assert_eq!(
            predict_target("hey beck what is the time?", None),
            ("local", "time")
        );

        // MCP profile isolation.
        assert_eq!(
            predict_target("list my files on desktop", None),
            ("agy", "files")
        );
        assert_eq!(
            predict_target("summarize https://example.com", None),
            ("agy", "web")
        );
        assert_eq!(
            predict_target("explain how TCP congestion control works", None),
            ("agy", "")
        );
        assert_eq!(
            predict_target("fetch https://example.com and save to my desktop notes", None),
            ("local", "blocked")
        );

        // Macros take precedence over general agy queries.
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_dir = std::env::temp_dir().join(format!("beck-router-macro-test-{nonce}"));
        fs::create_dir_all(&temp_dir).unwrap();
        macros::ensure_default_macros(&temp_dir).unwrap();

        assert_eq!(
            predict_target("hey beck leaving desk", Some(&temp_dir)),
            ("local", "macro")
        );
        assert_eq!(
            predict_target("explain leaving a desk ergonomically", Some(&temp_dir)),
            ("agy", "")
        );

        let _ = fs::remove_dir_all(&temp_dir);
    }
}
