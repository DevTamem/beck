use crate::win32;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

pub const MAX_DELAY_MS: u64 = 5000;

const MACRO_PREFIXES: &[&str] = &["run ", "launch ", "start ", "activate ", "open ", "play "];

const PROTECTED_PROCESSES: &[&str] = &[
    "beck.exe",
    "explorer.exe",
    "dwm.exe",
    "csrss.exe",
    "winlogon.exe",
    "wininit.exe",
    "lsass.exe",
    "smss.exe",
    "services.exe",
    "svchost.exe",
];

const DEFAULT_MACROS_JSON: &str = r#"{
  "macros": [
    {
      "name": "Dev Mode",
      "triggers": ["dev mode", "work mode", "start coding"],
      "steps": [
        { "type": "app", "path": "%LOCALAPPDATA%\\Programs\\t3code\\T3 Code (Beta).exe", "args": [] },
        { "type": "app", "path": "%LOCALAPPDATA%\\Programs\\Microsoft VS Code\\Code.exe", "args": [] },
        { "type": "url", "url": "https://gemini.google.com" },
        { "type": "delay", "ms": 250 },
        { "type": "url", "url": "https://github.com" }
      ]
    },
    {
      "name": "Leaving Desk",
      "triggers": ["leaving desk", "step away", "brb"],
      "steps": [
        { "type": "media_key", "key": "stop" },
        { "type": "volume", "mute": true },
        { "type": "system", "action": "lock" }
      ]
    }
  ]
}
"#;

#[derive(Debug, Clone, Default, Deserialize)]
pub struct MacrosConfig {
    #[serde(default)]
    pub macros: Vec<MacroDef>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MacroDef {
    pub name: String,
    #[serde(default)]
    pub triggers: Vec<String>,
    #[serde(default)]
    pub steps: Vec<MacroStep>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SystemAction {
    Lock,
    Sleep,
    DisplayOff,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum MacroStep {
    App {
        path: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        cwd: Option<String>,
        #[serde(default)]
        skip_if_running: bool,
        #[serde(default)]
        process: Option<String>,
    },
    Url {
        url: String,
    },
    Folder {
        path: String,
    },
    Delay {
        ms: u64,
    },
    Volume {
        #[serde(default)]
        level: Option<u8>,
        #[serde(default)]
        mute: Option<bool>,
    },
    #[serde(rename = "media_key")]
    MediaKey {
        key: String,
        #[serde(default)]
        only_if_paused: bool,
    },
    Kill {
        process: String,
        #[serde(default)]
        force: bool,
    },
    System {
        action: SystemAction,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKeyAction {
    PlayPause,
    Next,
    Prev,
    Stop,
}

pub fn parse_media_key(raw: &str) -> Result<MediaKeyAction, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "play_pause" => Ok(MediaKeyAction::PlayPause),
        "next" => Ok(MediaKeyAction::Next),
        "prev" => Ok(MediaKeyAction::Prev),
        "stop" => Ok(MediaKeyAction::Stop),
        other => Err(format!("unknown media_key '{other}'")),
    }
}

#[derive(Debug, Clone)]
pub struct MacroExecutionReport {
    pub total: usize,
    pub succeeded: usize,
    pub first_error: Option<String>,
}

impl MacroExecutionReport {
    pub fn failed(&self) -> usize {
        self.total.saturating_sub(self.succeeded)
    }

    pub fn format_summary(&self, macro_name: &str) -> String {
        let failed = self.failed();
        if failed == 0 {
            format!("Launched {macro_name} ({}/{} steps)", self.succeeded, self.total)
        } else if let Some(err) = &self.first_error {
            format!(
                "Launched {macro_name} ({}/{} steps · {failed} failed: {err})",
                self.succeeded, self.total
            )
        } else {
            format!(
                "Launched {macro_name} ({}/{} steps · {failed} failed)",
                self.succeeded, self.total
            )
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MacroStepView {
    pub kind: String,
    pub summary: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MacroView {
    pub name: String,
    pub triggers: Vec<String>,
    pub steps: Vec<MacroStepView>,
}

impl MacroStep {
    pub fn to_view(&self) -> MacroStepView {
        match self {
            MacroStep::App { path, .. } => {
                let label = Path::new(path)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(path);
                MacroStepView {
                    kind: "app".to_string(),
                    summary: label.to_string(),
                }
            }
            MacroStep::Url { url } => MacroStepView {
                kind: "url".to_string(),
                summary: url.clone(),
            },
            MacroStep::Folder { path } => MacroStepView {
                kind: "folder".to_string(),
                summary: path.clone(),
            },
            MacroStep::Delay { ms } => MacroStepView {
                kind: "delay".to_string(),
                summary: format!("{}ms", (*ms).min(MAX_DELAY_MS)),
            },
            MacroStep::Volume { level, mute } => {
                let mut parts = Vec::new();
                if let Some(lvl) = level {
                    parts.push(format!("{}%", (*lvl).min(100)));
                }
                if let Some(m) = mute {
                    parts.push(if *m { "mute" } else { "unmute" }.to_string());
                }
                MacroStepView {
                    kind: "volume".to_string(),
                    summary: if parts.is_empty() {
                        "volume".to_string()
                    } else {
                        parts.join(", ")
                    },
                }
            }
            MacroStep::MediaKey {
                key,
                only_if_paused,
            } => {
                let summary = if *only_if_paused {
                    format!("{key} (if paused)")
                } else {
                    key.clone()
                };
                MacroStepView {
                    kind: "media".to_string(),
                    summary,
                }
            }
            MacroStep::Kill { process, force } => {
                let summary = if *force {
                    format!("{process} (force)")
                } else {
                    process.clone()
                };
                MacroStepView {
                    kind: "kill".to_string(),
                    summary,
                }
            }
            MacroStep::System { action } => {
                let label = match action {
                    SystemAction::Lock => "lock",
                    SystemAction::Sleep => "sleep",
                    SystemAction::DisplayOff => "display off",
                };
                MacroStepView {
                    kind: "system".to_string(),
                    summary: label.to_string(),
                }
            }
        }
    }
}

impl MacroDef {
    pub fn to_view(&self) -> MacroView {
        MacroView {
            name: self.name.clone(),
            triggers: self.triggers.clone(),
            steps: self.steps.iter().map(MacroStep::to_view).collect(),
        }
    }
}

pub fn macros_file_path(config_dir: &Path) -> PathBuf {
    config_dir.join("macros.json")
}

pub fn ensure_default_macros(config_dir: &Path) -> Result<PathBuf, String> {
    fs::create_dir_all(config_dir)
        .map_err(|e| format!("Failed to create Beck config directory: {e}"))?;
    let path = macros_file_path(config_dir);
    if !path.is_file() {
        fs::write(&path, DEFAULT_MACROS_JSON)
            .map_err(|e| format!("Failed to write default macros.json: {e}"))?;
    }
    Ok(path)
}

pub fn parse_macros_json(content: &str) -> MacrosConfig {
    match serde_json::from_str::<MacrosConfig>(content) {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("[macros] Failed to parse macros.json (falling back to empty list): {err}");
            MacrosConfig::default()
        }
    }
}

pub fn load_macros(config_dir: Option<&Path>) -> MacrosConfig {
    let Some(dir) = config_dir else {
        return MacrosConfig::default();
    };
    let path = macros_file_path(dir);
    if !path.is_file() {
        return MacrosConfig::default();
    }
    match fs::read_to_string(&path) {
        Ok(content) => parse_macros_json(&content),
        Err(err) => {
            eprintln!(
                "[macros] Failed to read {} (falling back to empty list): {err}",
                path.display()
            );
            MacrosConfig::default()
        }
    }
}

pub fn normalize_phrase(raw: &str) -> String {
    let mut cleaned = String::with_capacity(raw.len());
    for c in raw.trim().chars() {
        if c == '\'' || c == '\u{2019}' {
            continue;
        }
        if c.is_alphanumeric() || c.is_whitespace() {
            cleaned.push(c.to_ascii_lowercase());
        } else {
            cleaned.push(' ');
        }
    }
    cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn is_list_macros_command(normalized: &str) -> bool {
    matches!(
        normalized,
        "list macros" | "what macros do i have" | "show macros" | "my macros"
    )
}

pub fn format_macros_list(cfg: &MacrosConfig) -> String {
    if cfg.macros.is_empty() {
        return "No macros configured in macros.json".to_string();
    }
    let items: Vec<String> = cfg
        .macros
        .iter()
        .map(|m| {
            if m.triggers.is_empty() {
                m.name.clone()
            } else {
                format!("{} ({})", m.name, m.triggers.join(", "))
            }
        })
        .collect();
    format!("Macros: {}", items.join(" · "))
}

pub fn match_macro<'a>(normalized_input: &str, cfg: &'a MacrosConfig) -> Option<&'a MacroDef> {
    let input = normalize_phrase(normalized_input);
    if input.is_empty() {
        return None;
    }

    // 1. Exact trigger match first (handles triggers like "start coding").
    for m in &cfg.macros {
        if m.triggers.iter().any(|t| normalize_phrase(t) == input) {
            return Some(m);
        }
    }

    // 2. Prefix-stripped trigger match ("run <trigger>", "launch <trigger>", etc.).
    for prefix in MACRO_PREFIXES {
        if let Some(rest) = input.strip_prefix(prefix) {
            let candidate = rest.trim();
            if candidate.is_empty() {
                continue;
            }
            for m in &cfg.macros {
                if m.triggers.iter().any(|t| normalize_phrase(t) == candidate) {
                    return Some(m);
                }
            }
        }
    }

    None
}

pub fn expand_env_vars(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;

    while i < chars.len() {
        if chars[i] == '%' {
            if let Some(end_rel) = chars[i + 1..].iter().position(|&c| c == '%') {
                let end = i + 1 + end_rel;
                let var_name: String = chars[i + 1..end].iter().collect();
                if !var_name.is_empty() && !var_name.contains(char::is_whitespace) {
                    if let Some(val) = lookup_env_var(&var_name) {
                        out.push_str(&val);
                        i = end + 1;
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

fn lookup_env_var(name: &str) -> Option<String> {
    if let Ok(val) = std::env::var(name) {
        return Some(val);
    }
    std::env::vars()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v)
}

pub fn validate_http_url(raw: &str) -> Result<&str, String> {
    if raw.chars().any(|c| c.is_control()) {
        return Err("invalid URL".to_string());
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("invalid URL".to_string());
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("https://")
        || lower.starts_with("http://")
        || lower.starts_with("spotify:")
    {
        Ok(trimmed)
    } else {
        Err("only http/https/spotify URLs allowed".to_string())
    }
}

pub fn clamp_delay_ms(ms: u64) -> u64 {
    ms.min(MAX_DELAY_MS)
}

fn quote_windows_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.chars().any(|c| c == ' ' || c == '\t' || c == '"') {
        return arg.to_string();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else if ch == '"' {
            for _ in 0..backslashes * 2 + 1 {
                out.push('\\');
            }
            out.push('"');
            backslashes = 0;
        } else {
            for _ in 0..backslashes {
                out.push('\\');
            }
            backslashes = 0;
            out.push(ch);
        }
    }
    for _ in 0..backslashes * 2 {
        out.push('\\');
    }
    out.push('"');
    out
}

fn join_windows_args(args: &[String]) -> Option<String> {
    if args.is_empty() {
        return None;
    }
    let joined = args
        .iter()
        .map(|a| quote_windows_arg(a))
        .collect::<Vec<_>>()
        .join(" ");
    Some(joined)
}

#[cfg(windows)]
fn build_cmd_shim_args(shim: &Path, args: &[String]) -> String {
    let mut inner = quote_windows_arg(&shim.to_string_lossy());
    if let Some(rest) = join_windows_args(args) {
        inner.push(' ');
        inner.push_str(&rest);
    }
    // cmd.exe /C strips the first and last quotes when more than one quote pair exists.
    format!("/C \"{inner}\"")
}

#[cfg(windows)]
fn find_on_path_with_exts(program: &str, exts: &[&str]) -> Option<PathBuf> {
    if program.contains('\\') || program.contains('/') {
        return None;
    }
    let path_var = std::env::var_os("PATH")?;
    let has_ext = Path::new(program).extension().is_some();
    for dir in std::env::split_paths(&path_var) {
        if has_ext {
            let candidate = dir.join(program);
            if candidate.is_file() {
                return Some(candidate);
            }
        } else {
            for ext in exts {
                let candidate = dir.join(format!("{program}.{ext}"));
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

pub fn normalize_process_name(raw: &str) -> Option<String> {
    if raw.chars().any(|c| c.is_control()) {
        return None;
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let basename = trimmed
        .rsplit(['\\', '/'])
        .find(|seg| !seg.is_empty())?
        .trim();
    if basename.is_empty() {
        return None;
    }
    let mut lower = basename.to_ascii_lowercase();
    if !lower.ends_with(".exe") {
        lower.push_str(".exe");
    }
    Some(lower)
}

pub fn resolve_app_process_name(path: &str, process_override: Option<&str>) -> Option<String> {
    if let Some(override_name) = process_override {
        let trimmed = override_name.trim();
        if !trimmed.is_empty() {
            return normalize_process_name(trimmed);
        }
    }
    let expanded = expand_env_vars(path);
    normalize_process_name(&expanded)
}

pub fn is_protected_process(raw: &str) -> bool {
    let Some(normalized) = normalize_process_name(raw) else {
        return false;
    };
    PROTECTED_PROCESSES.contains(&normalized.as_str())
}

fn run_app_step(
    path: &str,
    args: &[String],
    cwd: Option<&str>,
    skip_if_running: bool,
    process: Option<&str>,
) -> Result<(), String> {
    if path.chars().any(|c| c.is_control()) {
        return Err("invalid app path".to_string());
    }
    let expanded = expand_env_vars(path).trim().to_string();
    if expanded.is_empty() || expanded.chars().any(|c| c.is_control()) {
        return Err("invalid app path".to_string());
    }

    if skip_if_running {
        if let Some(proc_name) = resolve_app_process_name(&expanded, process) {
            if win32::is_process_running(&proc_name) {
                eprintln!(
                    "[macros] Skipping app '{}' (process '{}' is already running)",
                    short_label(&expanded),
                    proc_name
                );
                return Ok(());
            }
        }
    }

    let expanded_cwd = match cwd {
        Some(raw) => {
            if raw.chars().any(|c| c.is_control()) {
                return Err("invalid cwd".to_string());
            }
            let resolved = expand_env_vars(raw).trim().to_string();
            if resolved.is_empty() || resolved.chars().any(|c| c.is_control()) {
                return Err("invalid cwd".to_string());
            }
            Some(resolved)
        }
        None => None,
    };

    let lower = expanded.to_ascii_lowercase();
    let has_sep = expanded.contains('\\') || expanded.contains('/');

    // .lnk shortcuts are delegated directly to desktop Explorer.
    if lower.ends_with(".lnk") {
        if !Path::new(&expanded).is_file() {
            return Err(format!("shortcut not found: {}", short_label(&expanded)));
        }
        return win32::launch_via_explorer(&expanded, None, expanded_cwd.as_deref(), false);
    }

    // Explicit .cmd / .bat shims run via cmd.exe /C hidden under Explorer (no console flash, detached).
    #[cfg(windows)]
    if lower.ends_with(".cmd") || lower.ends_with(".bat") {
        let shim_path = PathBuf::from(&expanded);
        if !shim_path.is_file() {
            return Err(format!("script not found: {}", short_label(&expanded)));
        }
        let cmd_args = build_cmd_shim_args(&shim_path, args);
        return win32::launch_via_explorer("cmd.exe", Some(&cmd_args), expanded_cwd.as_deref(), true);
    }

    if has_sep {
        if !Path::new(&expanded).is_file() {
            return Err(format!("not found: {}", short_label(&expanded)));
        }
        let joined = join_windows_args(args);
        return win32::launch_via_explorer(
            &expanded,
            joined.as_deref(),
            expanded_cwd.as_deref(),
            false,
        );
    }

    #[cfg(windows)]
    {
        if let Some(exe) = find_on_path_with_exts(&expanded, &["exe", "com"]) {
            let joined = join_windows_args(args);
            return win32::launch_via_explorer(
                &exe.to_string_lossy(),
                joined.as_deref(),
                expanded_cwd.as_deref(),
                false,
            );
        }
        if let Some(shim) = find_on_path_with_exts(&expanded, &["cmd", "bat"]) {
            let cmd_args = build_cmd_shim_args(&shim, args);
            return win32::launch_via_explorer(
                "cmd.exe",
                Some(&cmd_args),
                expanded_cwd.as_deref(),
                true,
            );
        }
        Err(format!("not found: {}", short_label(&expanded)))
    }

    #[cfg(not(windows))]
    {
        let _ = (args, expanded_cwd);
        Err("App launching requires Windows".to_string())
    }
}

fn run_folder_step(path: &str) -> Result<(), String> {
    if path.chars().any(|c| c.is_control()) {
        return Err("invalid folder path".to_string());
    }
    let expanded = expand_env_vars(path).trim().to_string();
    if expanded.is_empty() || expanded.chars().any(|c| c.is_control()) {
        return Err("invalid folder path".to_string());
    }
    if !Path::new(&expanded).is_dir() {
        return Err(format!("folder not found: {}", short_label(&expanded)));
    }
    win32::launch_via_explorer(&expanded, None, None, false)
}

fn run_volume_step(level: Option<u8>, mute: Option<bool>) -> Result<(), String> {
    if level.is_none() && mute.is_none() {
        return Err("volume step requires level or mute".to_string());
    }
    if let Some(lvl) = level {
        win32::set_master_volume(lvl.min(100))?;
    }
    if let Some(muted) = mute {
        win32::set_master_mute(muted)?;
    }
    Ok(())
}

fn run_media_key_step(key: &str, only_if_paused: bool) -> Result<(), String> {
    let action = parse_media_key(key)?;
    match action {
        MediaKeyAction::PlayPause => {
            if only_if_paused && win32::is_media_playing() == Some(true) {
                return Ok(());
            }
            win32::media_play_pause()
        }
        MediaKeyAction::Next => win32::media_next_track(),
        MediaKeyAction::Prev => win32::media_prev_track(),
        MediaKeyAction::Stop => win32::media_stop(),
    }
}

fn run_kill_step(process: &str, force: bool) -> Result<(), String> {
    let Some(normalized) = normalize_process_name(process) else {
        return Err("invalid process name".to_string());
    };
    if is_protected_process(&normalized) {
        eprintln!("[macros] Warning: refused to kill protected process '{normalized}'");
        return Err(format!("refused to kill protected process '{normalized}'"));
    }
    if !win32::is_process_running(&normalized) {
        eprintln!("[macros] Skipping kill for '{normalized}' (not running)");
        return Ok(());
    }
    win32::close_process(&normalized, force)
}

fn run_system_step(action: SystemAction) -> Result<(), String> {
    match action {
        SystemAction::Lock => win32::lock_workstation(),
        SystemAction::Sleep => win32::sleep_computer(),
        SystemAction::DisplayOff => win32::display_off(),
    }
}

fn short_label(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| path.to_string())
}

fn execute_step(step: &MacroStep) -> Result<(), String> {
    match step {
        MacroStep::App {
            path,
            args,
            cwd,
            skip_if_running,
            process,
        } => run_app_step(
            path,
            args,
            cwd.as_deref(),
            *skip_if_running,
            process.as_deref(),
        ),
        MacroStep::Url { url } => {
            let valid = validate_http_url(url)?;
            win32::open_url_or_uri(valid)
        }
        MacroStep::Folder { path } => run_folder_step(path),
        MacroStep::Delay { ms } => {
            let clamped = clamp_delay_ms(*ms);
            if clamped > 0 {
                thread::sleep(Duration::from_millis(clamped));
            }
            Ok(())
        }
        MacroStep::Volume { level, mute } => run_volume_step(*level, *mute),
        MacroStep::MediaKey {
            key,
            only_if_paused,
        } => run_media_key_step(key, *only_if_paused),
        MacroStep::Kill { process, force } => run_kill_step(process, *force),
        MacroStep::System { action } => run_system_step(*action),
    }
}

pub fn execute_macro(macro_def: &MacroDef) -> MacroExecutionReport {
    let total = macro_def.steps.len();
    let mut succeeded = 0;
    let mut first_error = None;

    for (idx, step) in macro_def.steps.iter().enumerate() {
        match execute_step(step) {
            Ok(()) => succeeded += 1,
            Err(err) => {
                eprintln!(
                    "[macros] '{}' step {}/{} failed: {err}",
                    macro_def.name,
                    idx + 1,
                    total
                );
                if first_error.is_none() {
                    first_error = Some(err);
                }
            }
        }
    }

    MacroExecutionReport {
        total,
        succeeded,
        first_error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_config() -> MacrosConfig {
        parse_macros_json(DEFAULT_MACROS_JSON)
    }

    #[test]
    fn trigger_normalization_and_matching() {
        let cfg = sample_config();
        assert_eq!(
            match_macro("Launch dev mode!", &cfg).map(|m| m.name.as_str()),
            Some("Dev Mode")
        );
        assert_eq!(
            match_macro("start coding", &cfg).map(|m| m.name.as_str()),
            Some("Dev Mode")
        );
        assert_eq!(
            match_macro("dev mode", &cfg).map(|m| m.name.as_str()),
            Some("Dev Mode")
        );
        assert_eq!(
            match_macro("Run Work Mode.", &cfg).map(|m| m.name.as_str()),
            Some("Dev Mode")
        );
        assert_eq!(
            match_macro("activate dev mode", &cfg).map(|m| m.name.as_str()),
            Some("Dev Mode")
        );
    }

    #[test]
    fn non_matching_phrases_fall_through() {
        let cfg = sample_config();
        assert!(match_macro("what is a mutex", &cfg).is_none());
        assert!(match_macro("open youtube", &cfg).is_none());
        assert!(match_macro("", &cfg).is_none());
    }

    #[test]
    fn env_var_expansion_works() {
        // Use a standard env var that is guaranteed to exist (PATH / USERPROFILE / HOME).
        let (key, expected) = std::env::vars()
            .find(|(k, v)| !k.is_empty() && !v.is_empty() && !k.contains('%'))
            .expect("at least one env var");
        let input = format!("%{key}%\\Tools\\app.exe");
        let expanded = expand_env_vars(&input);
        assert_eq!(expanded, format!("{expected}\\Tools\\app.exe"));

        // Unknown vars are preserved verbatim rather than panicking.
        let unknown = "%BECK_NONEXISTENT_VAR_99999%\\bin\\app.exe";
        assert_eq!(expand_env_vars(unknown), unknown);
    }

    #[test]
    fn invalid_json_falls_back_to_empty() {
        let cfg = parse_macros_json("{ not valid json !!!");
        assert!(cfg.macros.is_empty());
    }

    #[test]
    fn non_http_urls_are_rejected() {
        assert!(validate_http_url("https://github.com").is_ok());
        assert!(validate_http_url("http://localhost:3000").is_ok());
        assert!(validate_http_url("spotify:collection:tracks").is_ok());
        assert!(validate_http_url("file:///C:/Windows").is_err());
        assert!(validate_http_url("file:///C:/Windows/win.ini").is_err());
        assert!(validate_http_url("ms-msdt:/id").is_err());
        assert!(validate_http_url("javascript:alert(1)").is_err());
        assert!(validate_http_url("cmd://calc").is_err());
        assert!(validate_http_url("https://example.com\n").is_err());
    }

    #[test]
    fn play_prefix_and_spotify_macro_match() {
        let cfg = parse_macros_json(
            r#"{
              "macros": [
                {
                  "name": "Liked Songs",
                  "triggers": [
                    "liked songs",
                    "my liked songs",
                    "my liked songs on spotify",
                    "like songs",
                    "my like songs",
                    "my music"
                  ],
                  "steps": [
                    { "type": "url", "url": "spotify:collection:tracks" },
                    { "type": "delay", "ms": 1500 },
                    { "type": "media_key", "key": "play_pause", "only_if_paused": true }
                  ]
                }
              ]
            }"#,
        );
        assert_eq!(
            match_macro("Play my liked songs on Spotify", &cfg).map(|m| m.name.as_str()),
            Some("Liked Songs")
        );
        assert_eq!(
            match_macro("play my like songs", &cfg).map(|m| m.name.as_str()),
            Some("Liked Songs")
        );
        assert_eq!(
            match_macro("my music", &cfg).map(|m| m.name.as_str()),
            Some("Liked Songs")
        );
    }

    #[test]
    fn media_key_validation() {
        assert_eq!(parse_media_key("play_pause"), Ok(MediaKeyAction::PlayPause));
        assert_eq!(parse_media_key("next"), Ok(MediaKeyAction::Next));
        assert_eq!(parse_media_key("prev"), Ok(MediaKeyAction::Prev));
        assert_eq!(parse_media_key("stop"), Ok(MediaKeyAction::Stop));
        assert!(parse_media_key("play").is_err());
        assert!(parse_media_key("eject").is_err());
        assert!(parse_media_key("").is_err());
    }

    #[test]
    fn windows_arg_quoting() {
        assert_eq!(join_windows_args(&[]), None);
        assert_eq!(
            join_windows_args(&["--flag".to_string(), "C:\\My Projects\\app".to_string()]),
            Some("--flag \"C:\\My Projects\\app\"".to_string())
        );
    }

    #[test]
    fn delay_is_clamped_to_max() {
        assert_eq!(clamp_delay_ms(0), 0);
        assert_eq!(clamp_delay_ms(250), 250);
        assert_eq!(clamp_delay_ms(5000), 5000);
        assert_eq!(clamp_delay_ms(999_999), MAX_DELAY_MS);
    }

    #[test]
    fn app_step_deserializes_backward_compatibly_and_with_new_fields() {
        let legacy: MacroStep = serde_json::from_str(
            r#"{ "type": "app", "path": "C:\\Apps\\Code.exe", "args": ["--new-window"] }"#,
        )
        .expect("legacy app step should deserialize");
        match legacy {
            MacroStep::App {
                path,
                args,
                cwd,
                skip_if_running,
                process,
            } => {
                assert_eq!(path, "C:\\Apps\\Code.exe");
                assert_eq!(args, vec!["--new-window"]);
                assert_eq!(cwd, None);
                assert!(!skip_if_running);
                assert_eq!(process, None);
            }
            other => panic!("expected App step, got {other:?}"),
        }

        let upgraded: MacroStep = serde_json::from_str(
            r#"{ "type": "app", "path": "C:\\Tools\\code.cmd", "skip_if_running": true, "process": "Code.exe" }"#,
        )
        .expect("upgraded app step should deserialize");
        match upgraded {
            MacroStep::App {
                skip_if_running,
                process,
                ..
            } => {
                assert!(skip_if_running);
                assert_eq!(process.as_deref(), Some("Code.exe"));
            }
            other => panic!("expected App step, got {other:?}"),
        }
    }

    #[test]
    fn kill_and_system_steps_deserialize_and_reject_unknown_system_actions() {
        let graceful: MacroStep =
            serde_json::from_str(r#"{ "type": "kill", "process": "Spotify.exe" }"#)
                .expect("graceful kill should deserialize");
        match graceful {
            MacroStep::Kill { process, force } => {
                assert_eq!(process, "Spotify.exe");
                assert!(!force);
            }
            other => panic!("expected Kill step, got {other:?}"),
        }

        let forced: MacroStep =
            serde_json::from_str(r#"{ "type": "kill", "process": "Discord", "force": true }"#)
                .expect("forced kill should deserialize");
        match forced {
            MacroStep::Kill { process, force } => {
                assert_eq!(process, "Discord");
                assert!(force);
            }
            other => panic!("expected Kill step, got {other:?}"),
        }

        for (raw, expected) in [
            ("lock", SystemAction::Lock),
            ("sleep", SystemAction::Sleep),
            ("display_off", SystemAction::DisplayOff),
        ] {
            let json = format!(r#"{{ "type": "system", "action": "{raw}" }}"#);
            let step: MacroStep = serde_json::from_str(&json).expect("valid system action");
            match step {
                MacroStep::System { action } => assert_eq!(action, expected),
                other => panic!("expected System step, got {other:?}"),
            }
        }

        for disallowed in ["shutdown", "restart", "hibernate", "reboot"] {
            let json = format!(r#"{{ "type": "system", "action": "{disallowed}" }}"#);
            assert!(
                serde_json::from_str::<MacroStep>(&json).is_err(),
                "disallowed system action '{disallowed}' must be rejected"
            );
        }
    }

    #[test]
    fn process_name_normalization_and_resolution() {
        assert_eq!(normalize_process_name("Code.exe"), Some("code.exe".to_string()));
        assert_eq!(normalize_process_name("Code"), Some("code.exe".to_string()));
        assert_eq!(normalize_process_name("  SPOTIFY.EXE "), Some("spotify.exe".to_string()));
        assert_eq!(
            normalize_process_name(r"C:\Program Files\App\MyApp.EXE"),
            Some("myapp.exe".to_string())
        );
        assert_eq!(normalize_process_name(""), None);
        assert_eq!(normalize_process_name("bad\nname.exe"), None);

        assert_eq!(
            resolve_app_process_name(r"C:\Tools\code.cmd", Some("Code.exe")),
            Some("code.exe".to_string())
        );
        assert_eq!(
            resolve_app_process_name(r"C:\Tools\code.cmd", Some("Code")),
            Some("code.exe".to_string())
        );
        assert_eq!(
            resolve_app_process_name(r"C:\Program Files\VS Code\Code.exe", None),
            Some("code.exe".to_string())
        );
        assert_eq!(
            resolve_app_process_name(r"C:\Program Files\VS Code\Code.exe", Some("   ")),
            Some("code.exe".to_string())
        );
    }

    #[test]
    fn protected_process_blocklist_and_kill_guard() {
        for blocked in [
            "beck",
            "BECK.EXE",
            "explorer.exe",
            "Explorer",
            "dwm.exe",
            "csrss",
            "winlogon.exe",
            "wininit",
            "lsass.exe",
            "smss",
            "services.exe",
            "SvChOsT",
            "SVCHOST.EXE",
        ] {
            assert!(
                is_protected_process(blocked),
                "expected '{blocked}' to be protected"
            );
            assert!(
                run_kill_step(blocked, false).is_err(),
                "run_kill_step must refuse protected process '{blocked}'"
            );
        }

        for allowed in ["spotify.exe", "Code.exe", "Discord", "notepad.exe"] {
            assert!(
                !is_protected_process(allowed),
                "expected '{allowed}' not to be protected"
            );
        }

        // Missing target is idempotent (counts as succeeded/skipped without spawning taskkill).
        assert!(run_kill_step("beck_nonexistent_test_proc_99999.exe", false).is_ok());
    }

    #[test]
    fn starter_template_includes_leaving_desk_macro() {
        let cfg = sample_config();
        let m = match_macro("leaving desk", &cfg).expect("starter template should have Leaving Desk");
        assert_eq!(m.name, "Leaving Desk");
        assert!(m
            .steps
            .iter()
            .any(|s| matches!(s, MacroStep::System { action: SystemAction::Lock })));
    }
}
