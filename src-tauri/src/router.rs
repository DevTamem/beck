use serde::Deserialize;
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::Instant;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const KILL_ALIASES: &[&str] = &["kill ", "close ", "quit ", "stop "];

const FILLER_WORDS: &[&str] = &[
    "you", "thanks", "thank", "uh", "um", "umm", "uhh", "hmm", "hm", "ah", "oh", "huh", "eh",
    "mm", "mhm", "ok", "okay", "yeah", "yep", "yup", "nah", "hey", "hi", "bye", "so", "well",
];

#[derive(Debug, Deserialize)]
struct ShortcutsConfig {
    #[serde(default)]
    open: HashMap<String, String>,
    #[serde(default)]
    kill_allowlist: HashMap<String, String>,
}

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

pub struct WhisperWorker {
    child: Child,
    stdin: ChildStdin,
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
            stdin,
            stdout: reader,
        })
    }

    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    pub fn transcribe(&mut self, wav_path: &Path) -> Result<(String, u128), String> {
        let started = Instant::now();

        writeln!(self.stdin, "{}", wav_path.display())
            .map_err(|e| format!("Failed to send audio path to Whisper worker: {e}"))?;
        self.stdin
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
        let _ = self.child.kill();
        let _ = self.child.wait();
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
            // If the worker died mid-request, respawn once and retry.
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

fn normalize_transcript(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c.is_whitespace() {
                c.to_ascii_lowercase()
            } else {
                ' '
            }
        })
        .collect();

    cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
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

fn load_shortcuts() -> Result<ShortcutsConfig, String> {
    let path = resolve_project_file("shortcuts.json")?;
    let content =
        fs::read_to_string(&path).map_err(|e| format!("Failed to read {}: {e}", path.display()))?;
    serde_json::from_str(&content)
        .map_err(|e| format!("Failed to parse {}: {e}", path.display()))
}

fn find_case_insensitive<'a>(map: &'a HashMap<String, String>, key: &str) -> Option<&'a str> {
    map.iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v.as_str())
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

pub fn route_transcript(transcript: &str) -> Result<RouteOutcome, String> {
    let started = Instant::now();
    let normalized = normalize_transcript(transcript);

    if normalized.is_empty() {
        return Ok(RouteOutcome {
            target: "local".to_string(),
            detail: "ignored".to_string(),
            output: "(no speech detected — skipped agy)".to_string(),
            elapsed_ms: started.elapsed().as_millis(),
        });
    }

    if is_single_word_filler(&normalized) {
        return Ok(RouteOutcome {
            target: "local".to_string(),
            detail: "ignored".to_string(),
            output: format!("Ignored filler/noise '{normalized}' (skipped agy)"),
            elapsed_ms: started.elapsed().as_millis(),
        });
    }

    let shortcuts = load_shortcuts()?;

    if let Some(app) = normalized.strip_prefix("open ") {
        if let Some(target) = find_case_insensitive(&shortcuts.open, app) {
            let status = new_command("cmd")
                .args(["/C", "start", "", target])
                .status()
                .map_err(|e| format!("Failed to launch '{target}': {e}"))?;

            let elapsed_ms = started.elapsed().as_millis();
            if status.success() {
                return Ok(RouteOutcome {
                    target: "local".to_string(),
                    detail: "open".to_string(),
                    output: format!("Launched {app} ({target})"),
                    elapsed_ms,
                });
            } else {
                return Err(format!("Failed to launch {app} ({target})"));
            }
        }
    }

    if let Some(app) = strip_kill_prefix(&normalized) {
        if let Some(exe) = find_case_insensitive(&shortcuts.kill_allowlist, app) {
            let out = new_command("taskkill")
                .args(["/IM", exe, "/F"])
                .output()
                .map_err(|e| format!("Failed to run taskkill for {exe}: {e}"))?;

            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let combined = match (stdout.is_empty(), stderr.is_empty()) {
                (false, true) => stdout,
                (true, false) => stderr,
                (false, false) => format!("{stdout}\n{stderr}"),
                (true, true) => format!("taskkill exited with {:?}", out.status.code()),
            };

            return Ok(RouteOutcome {
                target: "local".to_string(),
                detail: "kill".to_string(),
                output: combined,
                elapsed_ms: started.elapsed().as_millis(),
            });
        } else {
            return Ok(RouteOutcome {
                target: "local".to_string(),
                detail: "blocked".to_string(),
                output: format!(
                    "Blocked: '{app}' is not in shortcuts.json kill_allowlist"
                ),
                elapsed_ms: started.elapsed().as_millis(),
            });
        }
    }

    let out = new_command("agy")
        .args(["-p", transcript, "--mode", "auto"])
        .output()
        .map_err(|e| format!("Failed to spawn agy: {e}"))?;

    let elapsed_ms = started.elapsed().as_millis();
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();

    if !out.status.success() {
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        return Err(format!(
            "agy exited with {:?}: {detail}",
            out.status.code()
        ));
    }

    let result_text = if !stdout.is_empty() {
        stdout
    } else if !stderr.is_empty() {
        stderr
    } else {
        "(agy returned empty output)".to_string()
    };

    Ok(RouteOutcome {
        target: "agy".to_string(),
        detail: "cli".to_string(),
        output: result_text,
        elapsed_ms,
    })
}
