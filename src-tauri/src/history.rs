use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub const MAX_HISTORY_ENTRIES: usize = 50;
pub const HISTORY_UPDATED_EVENT: &str = "beck:history-updated";
const MAX_DETAIL_CHARS: usize = 220;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct HistoryEntry {
    pub id: u64,
    pub timestamp: i64,
    pub transcript: String,
    pub route: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<u64>,
}

struct HistoryInner {
    entries: VecDeque<HistoryEntry>,
    next_id: u64,
    path: Option<PathBuf>,
}

impl Default for HistoryInner {
    fn default() -> Self {
        Self {
            entries: VecDeque::with_capacity(MAX_HISTORY_ENTRIES),
            next_id: 1,
            path: None,
        }
    }
}

pub struct HistoryStore {
    inner: Mutex<HistoryInner>,
}

impl Default for HistoryStore {
    fn default() -> Self {
        Self {
            inner: Mutex::new(HistoryInner::default()),
        }
    }
}

pub fn history_file_path(config_dir: &Path) -> PathBuf {
    config_dir.join("history.json")
}

pub fn classify_route(target: &str, detail: &str) -> String {
    match target {
        "agy" => {
            if detail.is_empty() {
                "agy".to_string()
            } else {
                format!("agy:{detail}")
            }
        }
        "local" => match detail {
            "macro" => "macro".to_string(),
            "timer" => "timer".to_string(),
            "volume" | "media" | "open" | "kill" | "system" | "search" => "win32".to_string(),
            "time" | "date" | "blocked" | "info" | "hint" | "" => "local".to_string(),
            other => other.to_string(),
        },
        "" => "local".to_string(),
        other => other.to_string(),
    }
}

fn sanitize_detail(raw: Option<&str>) -> Option<String> {
    let text = raw?.trim();
    if text.is_empty() {
        return None;
    }
    let single_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if single_line.is_empty() {
        return None;
    }
    let mut chars = single_line.chars();
    let truncated: String = chars.by_ref().take(MAX_DETAIL_CHARS).collect();
    if chars.next().is_some() {
        Some(format!("{}…", truncated.trim_end()))
    } else {
        Some(truncated)
    }
}

fn persist_entries(path: &Path, entries: &VecDeque<HistoryEntry>) {
    if let Some(parent) = path.parent() {
        if let Err(err) = fs::create_dir_all(parent) {
            eprintln!("[history] Failed to create config dir: {err}");
            return;
        }
    }
    match serde_json::to_string_pretty(entries) {
        Ok(serialized) => {
            if let Err(err) = fs::write(path, format!("{serialized}\n")) {
                eprintln!("[history] Failed to write history.json: {err}");
            }
        }
        Err(err) => {
            eprintln!("[history] Failed to serialize history.json: {err}");
        }
    }
}

impl HistoryStore {
    pub fn load(&self, config_dir: &Path) {
        let path = history_file_path(config_dir);
        let loaded = if path.is_file() {
            match fs::read_to_string(&path)
                .map_err(|e| format!("read error: {e}"))
                .and_then(|content| {
                    serde_json::from_str::<Vec<HistoryEntry>>(&content)
                        .map_err(|e| format!("parse error: {e}"))
                }) {
                Ok(mut list) => {
                    list.truncate(MAX_HISTORY_ENTRIES);
                    VecDeque::from(list)
                }
                Err(err) => {
                    eprintln!("[history] Failed to load history.json ({err}); starting empty");
                    VecDeque::with_capacity(MAX_HISTORY_ENTRIES)
                }
            }
        } else {
            VecDeque::with_capacity(MAX_HISTORY_ENTRIES)
        };

        let next_id = loaded
            .iter()
            .map(|e| e.id)
            .max()
            .unwrap_or(0)
            .saturating_add(1);

        if let Ok(mut guard) = self.inner.lock() {
            guard.entries = loaded;
            guard.next_id = next_id;
            guard.path = Some(path);
        }
    }

    pub fn record(
        &self,
        transcript: impl Into<String>,
        route: impl Into<String>,
        status: &str,
        detail: Option<&str>,
        latency_ms: Option<u64>,
    ) -> Vec<HistoryEntry> {
        let transcript = transcript.into().trim().to_string();
        let route = route.into();
        let detail = sanitize_detail(detail);
        let timestamp = Utc::now().timestamp_millis();

        let Ok(mut guard) = self.inner.lock() else {
            return Vec::new();
        };

        let id = guard.next_id;
        guard.next_id = guard.next_id.saturating_add(1);

        guard.entries.push_front(HistoryEntry {
            id,
            timestamp,
            transcript,
            route,
            status: status.to_string(),
            detail,
            latency_ms,
        });

        while guard.entries.len() > MAX_HISTORY_ENTRIES {
            guard.entries.pop_back();
        }

        if let Some(path) = guard.path.clone() {
            persist_entries(&path, &guard.entries);
        }

        guard.entries.iter().cloned().collect()
    }

    pub fn list(&self) -> Vec<HistoryEntry> {
        self.inner
            .lock()
            .map(|guard| guard.entries.iter().cloned().collect())
            .unwrap_or_default()
    }

    pub fn find_transcript(&self, id: u64) -> Option<String> {
        self.inner.lock().ok().and_then(|guard| {
            guard
                .entries
                .iter()
                .find(|entry| entry.id == id)
                .map(|entry| entry.transcript.clone())
        })
    }

    pub fn clear(&self) -> Vec<HistoryEntry> {
        let Ok(mut guard) = self.inner.lock() else {
            return Vec::new();
        };
        guard.entries.clear();
        if let Some(path) = guard.path.clone() {
            persist_entries(&path, &guard.entries);
        }
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn caps_at_50_entries_newest_first() {
        let store = HistoryStore::default();
        for i in 1..=60 {
            store.record(format!("command {i}"), "win32", "ok", Some("done"), Some(12));
        }

        let entries = store.list();
        assert_eq!(entries.len(), MAX_HISTORY_ENTRIES);
        assert_eq!(entries[0].transcript, "command 60");
        assert_eq!(entries[0].id, 60);
        assert_eq!(entries[0].latency_ms, Some(12));
        assert_eq!(entries[MAX_HISTORY_ENTRIES - 1].transcript, "command 11");
        assert_eq!(entries[MAX_HISTORY_ENTRIES - 1].id, 11);

        // Verify strictly descending IDs (newest first)
        for pair in entries.windows(2) {
            assert!(pair[0].id > pair[1].id);
        }
    }

    #[test]
    fn find_transcript_and_clear_work() {
        let store = HistoryStore::default();
        store.record("mute", "win32", "ok", Some("Muted"), Some(4));
        store.record("set a 5 minute timer", "timer", "ok", None, Some(2));

        assert_eq!(store.find_transcript(1).as_deref(), Some("mute"));
        assert_eq!(
            store.find_transcript(2).as_deref(),
            Some("set a 5 minute timer")
        );
        assert_eq!(store.find_transcript(999), None);

        let cleared = store.clear();
        assert!(cleared.is_empty());
        assert!(store.list().is_empty());
    }

    #[test]
    fn persists_and_reloads_preserving_order_and_next_id() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_dir = std::env::temp_dir().join(format!("beck-history-test-{nonce}"));
        fs::create_dir_all(&temp_dir).unwrap();

        {
            let store = HistoryStore::default();
            store.load(&temp_dir);
            store.record("first", "win32", "ok", Some("ok 1"), Some(15));
            store.record("second", "macro", "timeout", Some("timed out"), Some(20_000));
        }

        let reloaded = HistoryStore::default();
        reloaded.load(&temp_dir);
        let before = reloaded.list();
        assert_eq!(before.len(), 2);
        assert_eq!(before[0].transcript, "second");
        assert_eq!(before[0].status, "timeout");
        assert_eq!(before[0].latency_ms, Some(20_000));
        assert_eq!(before[1].transcript, "first");
        assert_eq!(before[1].latency_ms, Some(15));

        let after = reloaded.record("third", "agy:files", "cancelled", Some("Cancelled."), Some(420));
        assert_eq!(after.len(), 3);
        assert_eq!(after[0].id, 3);
        assert_eq!(after[0].transcript, "third");
        assert_eq!(after[0].status, "cancelled");
        assert_eq!(after[0].latency_ms, Some(420));

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn deserializes_legacy_history_without_latency_ms() {
        let legacy_json = r#"[
            {
                "id": 7,
                "timestamp": 1700000000000,
                "transcript": "what time is it",
                "route": "local",
                "status": "ok",
                "detail": "3:15 PM"
            }
        ]"#;
        let parsed: Vec<HistoryEntry> = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].id, 7);
        assert_eq!(parsed[0].latency_ms, None);
    }
}
