use serde::Serialize;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub const AUTO_DISMISS_SECS: u64 = 15;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct TimerStatePayload {
    pub status: &'static str,
    pub remaining_secs: u64,
    pub total_secs: u64,
    pub label: Option<String>,
}

impl Default for TimerStatePayload {
    fn default() -> Self {
        Self {
            status: "idle",
            remaining_secs: 0,
            total_secs: 0,
            label: None,
        }
    }
}

#[derive(Debug, Clone)]
enum TimerPhase {
    Idle,
    Running {
        total_secs: u64,
        label: Option<String>,
        deadline: Instant,
    },
    Paused {
        total_secs: u64,
        label: Option<String>,
        remaining: Duration,
    },
    Finished {
        total_secs: u64,
        label: Option<String>,
        finished_at: Instant,
    },
}

#[derive(Debug, Clone)]
pub struct TimerCore {
    phase: TimerPhase,
}

impl Default for TimerCore {
    fn default() -> Self {
        Self {
            phase: TimerPhase::Idle,
        }
    }
}

fn ceil_secs(d: Duration) -> u64 {
    d.as_secs() + u64::from(d.subsec_nanos() > 0)
}

fn normalize_label(label: Option<String>) -> Option<String> {
    label
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn label_prefix(label: Option<&str>) -> String {
    match label {
        Some(l) if !l.is_empty() => {
            let mut chars = l.chars();
            match chars.next() {
                Some(first) => {
                    let cap: String = first.to_uppercase().collect();
                    format!("{cap}{} timer", chars.as_str())
                }
                None => "Timer".to_string(),
            }
        }
        _ => "Timer".to_string(),
    }
}

pub fn format_clock(secs: u64) -> String {
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

pub fn format_duration_words(secs: u64) -> String {
    if secs == 0 {
        return "0 seconds".to_string();
    }
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    let mut parts = Vec::with_capacity(3);
    if h > 0 {
        parts.push(if h == 1 {
            "1 hour".to_string()
        } else {
            format!("{h} hours")
        });
    }
    if m > 0 {
        parts.push(if m == 1 {
            "1 minute".to_string()
        } else {
            format!("{m} minutes")
        });
    }
    if s > 0 {
        parts.push(if s == 1 {
            "1 second".to_string()
        } else {
            format!("{s} seconds")
        });
    }
    parts.join(" ")
}

pub fn completion_speech(label: Option<&str>) -> String {
    match label.map(str::trim).filter(|s| !s.is_empty()) {
        Some(l) => format!("{l} timer done"),
        None => "Timer done".to_string(),
    }
}

impl TimerCore {
    pub fn snapshot(&self, now: Instant) -> TimerStatePayload {
        match &self.phase {
            TimerPhase::Idle => TimerStatePayload::default(),
            TimerPhase::Running {
                total_secs,
                label,
                deadline,
            } => {
                let rem = deadline.saturating_duration_since(now);
                TimerStatePayload {
                    status: "running",
                    remaining_secs: ceil_secs(rem),
                    total_secs: *total_secs,
                    label: label.clone(),
                }
            }
            TimerPhase::Paused {
                total_secs,
                label,
                remaining,
            } => TimerStatePayload {
                status: "paused",
                remaining_secs: ceil_secs(*remaining),
                total_secs: *total_secs,
                label: label.clone(),
            },
            TimerPhase::Finished {
                total_secs, label, ..
            } => TimerStatePayload {
                status: "finished",
                remaining_secs: 0,
                total_secs: *total_secs,
                label: label.clone(),
            },
        }
    }

    pub fn is_active(&self) -> bool {
        !matches!(self.phase, TimerPhase::Idle)
    }

    pub fn is_finished(&self) -> bool {
        matches!(self.phase, TimerPhase::Finished { .. })
    }

    pub fn start(
        &mut self,
        duration_secs: u64,
        label: Option<String>,
        now: Instant,
    ) -> Result<String, String> {
        if duration_secs == 0 {
            return Err("Timer duration must be at least 1 second".to_string());
        }
        let clean_label = normalize_label(label);
        let msg = format!(
            "{} set for {}",
            label_prefix(clean_label.as_deref()),
            format_duration_words(duration_secs)
        );
        self.phase = TimerPhase::Running {
            total_secs: duration_secs,
            label: clean_label,
            deadline: now + Duration::from_secs(duration_secs),
        };
        Ok(msg)
    }

    pub fn pause(&mut self, now: Instant) -> String {
        match &self.phase {
            TimerPhase::Running {
                total_secs,
                label,
                deadline,
            } => {
                let rem = deadline.saturating_duration_since(now);
                let total = *total_secs;
                let lbl = label.clone();
                if rem.is_zero() {
                    self.phase = TimerPhase::Finished {
                        total_secs: total,
                        label: lbl.clone(),
                        finished_at: now,
                    };
                    return completion_speech(lbl.as_deref());
                }
                let secs = ceil_secs(rem);
                let msg = format!(
                    "{} paused at {}",
                    label_prefix(lbl.as_deref()),
                    format_clock(secs)
                );
                self.phase = TimerPhase::Paused {
                    total_secs: total,
                    label: lbl,
                    remaining: rem,
                };
                msg
            }
            TimerPhase::Paused {
                label, remaining, ..
            } => {
                let secs = ceil_secs(*remaining);
                format!(
                    "{} already paused at {}",
                    label_prefix(label.as_deref()),
                    format_clock(secs)
                )
            }
            TimerPhase::Idle | TimerPhase::Finished { .. } => "No active timer".to_string(),
        }
    }

    pub fn resume(&mut self, now: Instant) -> String {
        match &self.phase {
            TimerPhase::Paused {
                total_secs,
                label,
                remaining,
            } => {
                let total = *total_secs;
                let lbl = label.clone();
                let rem = *remaining;
                let secs = ceil_secs(rem);
                self.phase = TimerPhase::Running {
                    total_secs: total,
                    label: lbl.clone(),
                    deadline: now + rem,
                };
                format!(
                    "{} resumed ({} left)",
                    label_prefix(lbl.as_deref()),
                    format_clock(secs)
                )
            }
            TimerPhase::Running { label, .. } => {
                format!("{} is already running", label_prefix(label.as_deref()))
            }
            TimerPhase::Idle | TimerPhase::Finished { .. } => "No active timer".to_string(),
        }
    }

    pub fn cancel(&mut self) -> String {
        match &self.phase {
            TimerPhase::Idle => "No active timer".to_string(),
            TimerPhase::Running { label, .. }
            | TimerPhase::Paused { label, .. }
            | TimerPhase::Finished { label, .. } => {
                let msg = format!("{} cancelled", label_prefix(label.as_deref()));
                self.phase = TimerPhase::Idle;
                msg
            }
        }
    }

    pub fn dismiss(&mut self) -> String {
        match &self.phase {
            TimerPhase::Idle => "No active timer".to_string(),
            TimerPhase::Running { label, .. }
            | TimerPhase::Paused { label, .. }
            | TimerPhase::Finished { label, .. } => {
                let msg = format!("{} dismissed", label_prefix(label.as_deref()));
                self.phase = TimerPhase::Idle;
                msg
            }
        }
    }

    pub fn remaining_reply(&self, now: Instant) -> String {
        let snap = self.snapshot(now);
        match snap.status {
            "idle" => "No active timer".to_string(),
            "running" => match snap.label.as_deref() {
                Some(l) => format!(
                    "{} left on {l} timer",
                    format_duration_words(snap.remaining_secs)
                ),
                None => format!("{} left", format_duration_words(snap.remaining_secs)),
            },
            "paused" => format!(
                "{} paused with {} left",
                label_prefix(snap.label.as_deref()),
                format_duration_words(snap.remaining_secs)
            ),
            "finished" => match snap.label.as_deref() {
                Some(l) => format!("{l} timer is done"),
                None => "Timer is done".to_string(),
            },
            _ => "No active timer".to_string(),
        }
    }

    /// Advances time-driven transitions (Running -> Finished, Finished -> Idle).
    /// Returns `(changed, just_finished_label)`.
    pub fn advance(&mut self, now: Instant) -> (bool, Option<Option<String>>) {
        match &self.phase {
            TimerPhase::Running {
                total_secs,
                label,
                deadline,
            } => {
                if now >= *deadline {
                    let lbl = label.clone();
                    let total = *total_secs;
                    self.phase = TimerPhase::Finished {
                        total_secs: total,
                        label: lbl.clone(),
                        finished_at: now,
                    };
                    (true, Some(lbl))
                } else {
                    (false, None)
                }
            }
            TimerPhase::Finished { finished_at, .. } => {
                if now.saturating_duration_since(*finished_at)
                    >= Duration::from_secs(AUTO_DISMISS_SECS)
                {
                    self.phase = TimerPhase::Idle;
                    (true, None)
                } else {
                    (false, None)
                }
            }
            TimerPhase::Idle | TimerPhase::Paused { .. } => (false, None),
        }
    }

    fn next_wait(&self, now: Instant) -> Option<Duration> {
        match &self.phase {
            TimerPhase::Running { deadline, .. } => {
                let rem = deadline.saturating_duration_since(now);
                if rem.is_zero() {
                    return Some(Duration::ZERO);
                }
                let secs = ceil_secs(rem);
                // Sleep until just past the next whole-second boundary so each 1s tick lands cleanly.
                let next_boundary = rem.saturating_sub(Duration::from_secs(secs.saturating_sub(1)));
                Some(next_boundary.saturating_add(Duration::from_millis(5)).min(Duration::from_millis(500)))
            }
            TimerPhase::Finished { finished_at, .. } => {
                let elapsed = now.saturating_duration_since(*finished_at);
                let target = Duration::from_secs(AUTO_DISMISS_SECS);
                Some(target.saturating_sub(elapsed).min(Duration::from_millis(500)))
            }
            TimerPhase::Idle | TimerPhase::Paused { .. } => None,
        }
    }
}

struct SharedTimer {
    core: TimerCore,
    shutdown: bool,
    on_state: Option<Arc<dyn Fn(TimerStatePayload) + Send + Sync>>,
    on_finished: Option<Arc<dyn Fn(Option<String>) + Send + Sync>>,
}

impl Default for SharedTimer {
    fn default() -> Self {
        Self {
            core: TimerCore::default(),
            shutdown: false,
            on_state: None,
            on_finished: None,
        }
    }
}

pub struct TimerManager {
    inner: Arc<(Mutex<SharedTimer>, Condvar)>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl Default for TimerManager {
    fn default() -> Self {
        Self {
            inner: Arc::new((Mutex::new(SharedTimer::default()), Condvar::new())),
            worker: Mutex::new(None),
        }
    }
}

impl TimerManager {
    pub fn init<FState, FFinish>(&self, on_state: FState, on_finished: FFinish)
    where
        FState: Fn(TimerStatePayload) + Send + Sync + 'static,
        FFinish: Fn(Option<String>) + Send + Sync + 'static,
    {
        let (lock, cv) = &*self.inner;
        if let Ok(mut guard) = lock.lock() {
            guard.on_state = Some(Arc::new(on_state));
            guard.on_finished = Some(Arc::new(on_finished));
            guard.shutdown = false;
        }
        cv.notify_all();

        let Ok(mut slot) = self.worker.lock() else {
            return;
        };
        if slot.is_some() {
            return;
        }

        let shared = Arc::clone(&self.inner);
        let handle = thread::spawn(move || {
            let (lock, cv) = &*shared;
            let mut last_emitted: Option<TimerStatePayload> = None;

            loop {
                let (emit_payload, finished_label, on_state, on_finished, wait_dur) = {
                    let mut guard = match lock.lock() {
                        Ok(g) => g,
                        Err(_) => return,
                    };

                    if guard.shutdown {
                        return;
                    }

                    let now = Instant::now();
                    let (_changed, just_finished) = guard.core.advance(now);
                    let snap = guard.core.snapshot(now);
                    let should_emit = last_emitted.as_ref() != Some(&snap);
                    if should_emit {
                        last_emitted = Some(snap.clone());
                    }

                    let wait = guard.core.next_wait(now);
                    (
                        if should_emit { Some(snap) } else { None },
                        just_finished,
                        guard.on_state.clone(),
                        guard.on_finished.clone(),
                        wait,
                    )
                };

                if let (Some(payload), Some(cb)) = (emit_payload, on_state) {
                    cb(payload);
                }
                if let (Some(label), Some(cb)) = (finished_label, on_finished) {
                    cb(label);
                }

                let guard = match lock.lock() {
                    Ok(g) => g,
                    Err(_) => return,
                };
                if guard.shutdown {
                    return;
                }
                match wait_dur {
                    Some(dur) if !dur.is_zero() => {
                        drop(cv.wait_timeout(guard, dur));
                    }
                    Some(_) => {
                        drop(guard);
                    }
                    None => {
                        drop(cv.wait(guard));
                    }
                }
            }
        });

        *slot = Some(handle);
    }

    pub fn snapshot(&self) -> TimerStatePayload {
        let (lock, _) = &*self.inner;
        lock.lock()
            .map(|g| g.core.snapshot(Instant::now()))
            .unwrap_or_default()
    }

    pub fn is_active(&self) -> bool {
        let (lock, _) = &*self.inner;
        lock.lock().map(|g| g.core.is_active()).unwrap_or(false)
    }

    pub fn is_finished(&self) -> bool {
        let (lock, _) = &*self.inner;
        lock.lock().map(|g| g.core.is_finished()).unwrap_or(false)
    }

    fn mutate_and_notify<R>(&self, f: impl FnOnce(&mut TimerCore, Instant) -> R) -> R {
        let (lock, cv) = &*self.inner;
        let (result, snap, on_state) = {
            let mut guard = lock.lock().expect("timer mutex poisoned");
            let now = Instant::now();
            let res = f(&mut guard.core, now);
            let snap = guard.core.snapshot(now);
            let cb = guard.on_state.clone();
            cv.notify_all();
            (res, snap, cb)
        };
        if let Some(cb) = on_state {
            cb(snap);
        }
        result
    }

    pub fn start(&self, duration_secs: u64, label: Option<String>) -> Result<String, String> {
        self.mutate_and_notify(|core, now| core.start(duration_secs, label, now))
    }

    pub fn pause(&self) -> String {
        self.mutate_and_notify(|core, now| core.pause(now))
    }

    pub fn resume(&self) -> String {
        self.mutate_and_notify(|core, now| core.resume(now))
    }

    pub fn cancel(&self) -> String {
        self.mutate_and_notify(|core, _now| core.cancel())
    }

    pub fn dismiss(&self) -> String {
        self.mutate_and_notify(|core, _now| core.dismiss())
    }

    pub fn remaining(&self) -> (TimerStatePayload, String) {
        let (lock, _) = &*self.inner;
        match lock.lock() {
            Ok(guard) => {
                let now = Instant::now();
                (guard.core.snapshot(now), guard.core.remaining_reply(now))
            }
            Err(_) => (TimerStatePayload::default(), "No active timer".to_string()),
        }
    }

    pub fn shutdown(&self) {
        let (lock, cv) = &*self.inner;
        if let Ok(mut guard) = lock.lock() {
            guard.shutdown = true;
            guard.core = TimerCore::default();
        }
        cv.notify_all();
        if let Ok(mut slot) = self.worker.lock() {
            if let Some(handle) = slot.take() {
                let _ = handle.join();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_and_reject_zero_duration() {
        let mut core = TimerCore::default();
        let t0 = Instant::now();

        assert!(core.start(0, None, t0).is_err());
        assert_eq!(core.snapshot(t0).status, "idle");

        let msg = core
            .start(300, Some("coffee".to_string()), t0)
            .expect("valid timer");
        assert_eq!(msg, "Coffee timer set for 5 minutes");
        let snap = core.snapshot(t0);
        assert_eq!(snap.status, "running");
        assert_eq!(snap.remaining_secs, 300);
        assert_eq!(snap.total_secs, 300);
        assert_eq!(snap.label.as_deref(), Some("coffee"));
    }

    #[test]
    fn starting_new_timer_replaces_active_timer() {
        let mut core = TimerCore::default();
        let t0 = Instant::now();

        core.start(300, Some("coffee".to_string()), t0).unwrap();
        core.start(90, Some("tea".to_string()), t0 + Duration::from_secs(10))
            .unwrap();

        let snap = core.snapshot(t0 + Duration::from_secs(10));
        assert_eq!(snap.status, "running");
        assert_eq!(snap.remaining_secs, 90);
        assert_eq!(snap.total_secs, 90);
        assert_eq!(snap.label.as_deref(), Some("tea"));
    }

    #[test]
    fn pause_and_resume_preserve_remaining_time() {
        let mut core = TimerCore::default();
        let t0 = Instant::now();

        core.start(120, Some("pasta".to_string()), t0).unwrap();

        // Pause after 30s -> 90s remaining.
        let t_pause = t0 + Duration::from_secs(30);
        let pause_msg = core.pause(t_pause);
        assert_eq!(pause_msg, "Pasta timer paused at 1:30");
        assert_eq!(core.snapshot(t_pause).status, "paused");
        assert_eq!(core.snapshot(t_pause).remaining_secs, 90);

        // Idempotent second pause.
        let pause_again = core.pause(t_pause + Duration::from_secs(15));
        assert!(pause_again.contains("already paused"));

        // Resume 5 minutes later -> still 90s remaining.
        let t_resume = t_pause + Duration::from_secs(300);
        let resume_msg = core.resume(t_resume);
        assert!(resume_msg.contains("resumed"));
        assert_eq!(core.snapshot(t_resume).status, "running");
        assert_eq!(core.snapshot(t_resume).remaining_secs, 90);

        // 45s after resume -> 45s left.
        assert_eq!(
            core.snapshot(t_resume + Duration::from_secs(45))
                .remaining_secs,
            45
        );
    }

    #[test]
    fn cancel_and_dismiss_return_to_idle_and_are_idempotent() {
        let mut core = TimerCore::default();
        let t0 = Instant::now();

        assert_eq!(core.cancel(), "No active timer");
        assert_eq!(core.dismiss(), "No active timer");
        assert_eq!(core.pause(t0), "No active timer");
        assert_eq!(core.resume(t0), "No active timer");

        core.start(60, None, t0).unwrap();
        assert_eq!(core.cancel(), "Timer cancelled");
        assert_eq!(core.snapshot(t0).status, "idle");
        assert_eq!(core.cancel(), "No active timer");

        core.start(10, Some("eggs".to_string()), t0).unwrap();
        let (changed, finished) = core.advance(t0 + Duration::from_secs(10));
        assert!(changed);
        assert_eq!(finished, Some(Some("eggs".to_string())));
        assert_eq!(core.snapshot(t0 + Duration::from_secs(10)).status, "finished");

        assert_eq!(core.dismiss(), "Eggs timer dismissed");
        assert_eq!(core.snapshot(t0 + Duration::from_secs(10)).status, "idle");
    }

    #[test]
    fn finished_timer_auto_dismisses_after_15_seconds() {
        let mut core = TimerCore::default();
        let t0 = Instant::now();

        core.start(5, None, t0).unwrap();
        let t_done = t0 + Duration::from_secs(5);
        let (changed, finished) = core.advance(t_done);
        assert!(changed);
        assert_eq!(finished, Some(None));
        assert_eq!(core.snapshot(t_done).status, "finished");

        // Still finished at +14s.
        let (changed_early, _) = core.advance(t_done + Duration::from_secs(14));
        assert!(!changed_early);
        assert_eq!(core.snapshot(t_done + Duration::from_secs(14)).status, "finished");

        // Auto-dismissed at +15s.
        let (changed_late, _) = core.advance(t_done + Duration::from_secs(AUTO_DISMISS_SECS));
        assert!(changed_late);
        assert_eq!(
            core.snapshot(t_done + Duration::from_secs(AUTO_DISMISS_SECS))
                .status,
            "idle"
        );
    }
}
