import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { AnimatePresence, motion } from "motion/react";
import { ResultBody } from "./components/ResultBody";
import "./App.css";

interface UiState {
  seq: number;
  status:
    | "idle"
    | "listening"
    | "transcribing"
    | "thinking"
    | "running"
    | "result"
    | "error"
    | string;
  statusText: string | null;
  transcript: string;
  output: string;
  target: string;
  routeDetail: string;
  transcribeMs: number | null;
  actionMs: number | null;
  error: string | null;
  shortcutRegistered: boolean;
  workerReady: boolean;
  speaking: boolean;
}

interface TimerState {
  status: "idle" | "running" | "paused" | "finished";
  remaining_secs: number;
  total_secs: number;
  label: string | null;
}

const INITIAL_TIMER_STATE: TimerState = {
  status: "idle",
  remaining_secs: 0,
  total_secs: 0,
  label: null,
};

function formatTimerClock(secs: number): string {
  const safe = Math.max(0, Math.floor(secs));
  const h = Math.floor(safe / 3600);
  const m = Math.floor((safe % 3600) / 60);
  const s = safe % 60;
  const pad = (n: number) => String(n).padStart(2, "0");
  return h > 0 ? `${h}:${pad(m)}:${pad(s)}` : `${pad(m)}:${pad(s)}`;
}

function capitalizeLabel(label: string): string {
  const trimmed = label.trim();
  if (!trimmed) return "";
  return trimmed.charAt(0).toUpperCase() + trimmed.slice(1);
}

function playCompletionChime() {
  try {
    const AudioCtx =
      window.AudioContext ||
      (window as unknown as { webkitAudioContext?: typeof AudioContext })
        .webkitAudioContext;
    if (!AudioCtx) return;
    const ctx = new AudioCtx();
    const now = ctx.currentTime;
    const notes = [
      { freq: 1046.5, start: 0, dur: 0.34 },
      { freq: 1318.5, start: 0.14, dur: 0.44 },
    ];
    for (const note of notes) {
      const osc = ctx.createOscillator();
      const gain = ctx.createGain();
      osc.type = "sine";
      osc.frequency.setValueAtTime(note.freq, now + note.start);
      gain.gain.setValueAtTime(0.0001, now + note.start);
      gain.gain.exponentialRampToValueAtTime(0.11, now + note.start + 0.02);
      gain.gain.exponentialRampToValueAtTime(
        0.0001,
        now + note.start + note.dur
      );
      osc.connect(gain);
      gain.connect(ctx.destination);
      osc.start(now + note.start);
      osc.stop(now + note.start + note.dur + 0.02);
    }
    window.setTimeout(() => {
      ctx.close().catch(() => {});
    }, 800);
  } catch {
    // Web Audio may be unavailable; fail gracefully.
  }
}

const INITIAL_STATE: UiState = {
  seq: 0,
  status: "idle",
  statusText: null,
  transcript: "",
  output: "",
  target: "",
  routeDetail: "",
  transcribeMs: null,
  actionMs: null,
  error: null,
  shortcutRegistered: false,
  workerReady: false,
  speaking: false,
};

const PILL_SPRING = {
  type: "spring" as const,
  stiffness: 560,
  damping: 38,
  mass: 0.65,
};

function ListeningBars() {
  const bars = [
    { delay: 0, peaks: ["4px", "12px", "4px"] },
    { delay: 0.1, peaks: ["6px", "15px", "6px"] },
    { delay: 0.2, peaks: ["5px", "13px", "5px"] },
    { delay: 0.3, peaks: ["6px", "14px", "6px"] },
    { delay: 0.4, peaks: ["4px", "10px", "4px"] },
  ];

  return (
    <div className="flex h-4 shrink-0 items-center gap-[2.5px]" aria-hidden="true">
      {bars.map((bar, idx) => (
        <motion.span
          key={idx}
          className="w-[2px] rounded-full bg-zinc-100"
          animate={{ height: bar.peaks, opacity: [0.65, 1, 0.65] }}
          transition={{
            duration: 0.72,
            repeat: Infinity,
            ease: "easeInOut",
            delay: bar.delay,
          }}
        />
      ))}
    </div>
  );
}

function SpeakingBars() {
  const bars = [
    { delay: 0, peaks: ["3px", "9px", "3px"] },
    { delay: 0.12, peaks: ["5px", "11px", "5px"] },
    { delay: 0.24, peaks: ["3px", "8px", "3px"] },
    { delay: 0.36, peaks: ["4px", "10px", "4px"] },
  ];

  return (
    <div className="flex h-3 shrink-0 items-center gap-[2px]" aria-hidden="true">
      {bars.map((bar, idx) => (
        <motion.span
          key={idx}
          className="w-[1.5px] rounded-full bg-zinc-300"
          animate={{ height: bar.peaks, opacity: [0.5, 1, 0.5] }}
          transition={{
            duration: 0.68,
            repeat: Infinity,
            ease: "easeInOut",
            delay: bar.delay,
          }}
        />
      ))}
    </div>
  );
}

function PulseDot() {
  return (
    <motion.span
      className="inline-block h-1.5 w-1.5 shrink-0 rounded-full bg-zinc-100"
      animate={{ opacity: [1, 0.25, 1], scale: [1, 0.85, 1] }}
      transition={{ duration: 0.9, repeat: Infinity, ease: "easeInOut" }}
      aria-hidden="true"
    />
  );
}

function ThinkingDots() {
  return (
    <div className="flex shrink-0 items-center gap-[3px]" aria-hidden="true">
      {[0, 0.16, 0.32].map((delay, idx) => (
        <motion.span
          key={idx}
          className="inline-block h-1.5 w-1.5 rounded-full bg-zinc-200"
          animate={{ opacity: [0.28, 1, 0.28], y: [0, -2, 0] }}
          transition={{
            duration: 0.85,
            repeat: Infinity,
            ease: "easeInOut",
            delay,
          }}
        />
      ))}
    </div>
  );
}

function routeDotColor(target: string, routeDetail: string): string {
  if (target === "agy") {
    if (routeDetail === "web" || routeDetail === "files") {
      return "bg-[#c29b48]";
    }
    return "bg-[#2563eb]";
  }
  return "bg-zinc-500";
}

function App() {
  const [state, setState] = useState<UiState>(INITIAL_STATE);
  const stateRef = useRef<UiState>(INITIAL_STATE);
  const [timer, setTimer] = useState<TimerState>(INITIAL_TIMER_STATE);
  const timerRef = useRef<TimerState>(INITIAL_TIMER_STATE);
  const timerPillRef = useRef<HTMLDivElement | null>(null);
  const lastBoundsRef = useRef<{ w: number; h: number } | null>(null);
  const prevTimerStatusRef = useRef<TimerState["status"]>("idle");
  const scrollRef = useRef<HTMLDivElement | null>(null);
  const [showBottomFade, setShowBottomFade] = useState(false);
  const [copied, setCopied] = useState(false);
  const copyTimerRef = useRef<number | null>(null);

  const dismiss = useCallback(() => {
    invoke("dismiss").catch(() => {});
  }, []);

  const dismissTimer = useCallback(() => {
    invoke("dismiss_timer").catch(() => {});
  }, []);

  const togglePauseTimer = useCallback(() => {
    if (timerRef.current.status === "paused") {
      invoke("resume_timer").catch(() => {});
    } else if (timerRef.current.status === "running") {
      invoke("pause_timer").catch(() => {});
    }
  }, []);

  const cancelTimer = useCallback(() => {
    invoke("cancel_timer").catch(() => {});
  }, []);

  const updateScrollFade = useCallback(() => {
    const el = scrollRef.current;
    if (!el) {
      setShowBottomFade(false);
      return;
    }
    const remaining = el.scrollHeight - el.scrollTop - el.clientHeight;
    setShowBottomFade(remaining > 6);
  }, []);

  // Register Tauri listeners + keyboard handler exactly once.
  useEffect(() => {
    let cancelled = false;
    let unlistenState: (() => void) | undefined;
    let unlistenTimer: (() => void) | undefined;

    const applyState = (next: UiState) => {
      if (cancelled) return;
      if (next.seq < stateRef.current.seq) return;
      stateRef.current = next;
      setState(next);
      // Gentle frontend repaint nudge (never synchronous Win32 UpdateWindow).
      window.requestAnimationFrame(() => {});
    };

    const applyTimer = (next: TimerState) => {
      if (cancelled) return;
      const prevStatus = prevTimerStatusRef.current;
      prevTimerStatusRef.current = next.status;
      timerRef.current = next;
      setTimer(next);
      if (prevStatus !== "finished" && next.status === "finished") {
        playCompletionChime();
      }
      window.requestAnimationFrame(() => {});
    };

    invoke<UiState>("get_state")
      .then((initial) => applyState(initial))
      .catch((err) =>
        applyState({ ...stateRef.current, status: "error", error: String(err) })
      );

    invoke<TimerState>("get_timer_state")
      .then((initial) => applyTimer(initial))
      .catch(() => {});

    listen<UiState>("beck:state", (event) => {
      applyState(event.payload);
    }).then((fn) => {
      if (cancelled) {
        fn();
      } else {
        unlistenState = fn;
      }
    });

    listen<TimerState>("timer-state", (event) => {
      applyTimer(event.payload);
    }).then((fn) => {
      if (cancelled) {
        fn();
      } else {
        unlistenTimer = fn;
      }
    });

    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.preventDefault();
        if (
          stateRef.current.status === "idle" &&
          timerRef.current.status === "finished"
        ) {
          dismissTimer();
        } else if (stateRef.current.status !== "idle") {
          dismiss();
        }
      }
    };

    window.addEventListener("keydown", onKeyDown);

    return () => {
      cancelled = true;
      if (unlistenState) unlistenState();
      if (unlistenTimer) unlistenTimer();
      window.removeEventListener("keydown", onKeyDown);
      if (copyTimerRef.current !== null) {
        window.clearTimeout(copyTimerRef.current);
      }
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  const isAssistantVisible = state.status !== "idle";
  const isTimerOnlyVisible = !isAssistantVisible && timer.status !== "idle";
  const isVisible = isAssistantVisible || isTimerOnlyVisible;
  const isExpanded = state.status === "result" || state.status === "error";
  const timerProgressPct =
    timer.total_secs > 0
      ? Math.max(0, Math.min(100, (timer.remaining_secs / timer.total_secs) * 100))
      : 0;

  useEffect(() => {
    if (!isTimerOnlyVisible) {
      lastBoundsRef.current = null;
      return;
    }

    let observer: ResizeObserver | null = null;
    let rafId: number | null = null;

    const syncBounds = () => {
      const el = timerPillRef.current;
      if (!el) return;
      const rect = el.getBoundingClientRect();
      // Use layout dimensions so entry scale animations don't under-measure,
      // with a minimal 4px buffer on each side for rounded border crispness.
      const w = Math.ceil(Math.max(el.offsetWidth, rect.width)) + 8;
      const h = Math.ceil(Math.max(el.offsetHeight, rect.height)) + 8;
      if (w <= 8 || h <= 8) return;
      const prev = lastBoundsRef.current;
      if (prev && prev.w === w && prev.h === h) return;
      lastBoundsRef.current = { w, h };
      invoke("set_pill_bounds", { width: w, height: h }).catch(() => {});
    };

    const attach = () => {
      const el = timerPillRef.current;
      if (!el) {
        rafId = window.requestAnimationFrame(attach);
        return;
      }
      syncBounds();
      observer = new ResizeObserver(() => syncBounds());
      observer.observe(el);
    };

    attach();

    return () => {
      if (rafId !== null) window.cancelAnimationFrame(rafId);
      if (observer) observer.disconnect();
    };
  }, [isTimerOnlyVisible, timer.status, timer.label]);
  const routeLabel = state.target
    ? state.routeDetail
      ? `${state.target}:${state.routeDetail}`
      : state.target
    : "";

  const copyableText =
    state.status === "error" ? state.error?.trim() ?? "" : state.output.trim();
  const canCopy = isExpanded && copyableText.length > 0;

  useEffect(() => {
    setCopied(false);
    if (!isExpanded) {
      setShowBottomFade(false);
      return;
    }
    const raf = window.requestAnimationFrame(() => updateScrollFade());
    return () => window.cancelAnimationFrame(raf);
  }, [isExpanded, state.output, state.error, updateScrollFade]);

  const handleCopy = () => {
    if (!copyableText) return;
    navigator.clipboard
      .writeText(copyableText)
      .then(() => {
        setCopied(true);
        if (copyTimerRef.current !== null) {
          window.clearTimeout(copyTimerRef.current);
        }
        copyTimerRef.current = window.setTimeout(() => {
          setCopied(false);
          copyTimerRef.current = null;
        }, 1500);
      })
      .catch(() => {});
  };

  const handleBackdropClick = () => {
    if (isExpanded) {
      dismiss();
    } else if (isTimerOnlyVisible && timer.status === "finished") {
      dismissTimer();
    }
  };

  const handleMouseEnter = () => {
    invoke("set_hovered", { hovered: true }).catch(() => {});
  };

  const handleMouseLeave = () => {
    invoke("set_hovered", { hovered: false }).catch(() => {});
  };

  return (
    <div
      className={`flex h-screen w-screen justify-center bg-transparent ${
        isTimerOnlyVisible ? "items-center p-1" : "items-end p-2"
      } ${isVisible ? "pointer-events-auto" : "pointer-events-none"}`}
      onMouseDown={handleBackdropClick}
    >
      <AnimatePresence mode="wait">
        {isAssistantVisible && (
          <motion.div
            key="beck-pill"
            initial={{ opacity: 0, y: 10, scale: 0.975 }}
            animate={{ opacity: 1, y: 0, scale: 1 }}
            exit={{ opacity: 0, y: 6, scale: 0.975 }}
            transition={PILL_SPRING}
            onMouseDown={(e) => e.stopPropagation()}
            onMouseEnter={handleMouseEnter}
            onMouseLeave={handleMouseLeave}
            className={`beck-surface group relative overflow-hidden border border-zinc-800/90 text-white transition-[width,border-radius,padding] duration-150 ease-out ${
              isExpanded
                ? "w-full max-w-[496px] rounded-2xl px-4 py-3"
                : "w-auto min-w-[228px] max-w-[496px] rounded-full px-4 py-2.5"
            }`}
          >
            {/* Header row (structured to accommodate an optional top/bottom 1px progress hairline later) */}
            <div
              data-tauri-drag-region
              className="flex items-center justify-between gap-3"
            >
              <div className="flex min-w-0 items-center gap-2.5">
                {state.status === "listening" && (
                  <>
                    <ListeningBars />
                    <span className="text-[13px] font-medium tracking-tight text-white">
                      Listening…
                    </span>
                  </>
                )}

                {state.status === "transcribing" && (
                  <>
                    <PulseDot />
                    <span className="text-[13px] font-medium tracking-tight text-zinc-200">
                      Transcribing…
                    </span>
                  </>
                )}

                {state.status === "thinking" && (
                  <>
                    <ThinkingDots />
                    <span className="shrink-0 text-[13px] font-medium tracking-tight text-white">
                      {state.statusText || "Thinking…"}
                    </span>
                    {state.transcript && (
                      <span className="truncate text-[12px] text-zinc-400">
                        {state.transcript}
                      </span>
                    )}
                  </>
                )}

                {state.status === "running" && (
                  <>
                    <PulseDot />
                    <span className="truncate text-[13px] text-white">
                      {state.statusText || state.transcript || "Running…"}
                    </span>
                  </>
                )}

                {state.status === "result" && (
                  <span className="truncate text-[13px] font-medium tracking-tight text-zinc-100">
                    {state.transcript || "Done"}
                  </span>
                )}

                {state.status === "error" && (
                  <span className="text-[13px] font-medium tracking-tight text-zinc-100">
                    Error
                  </span>
                )}
              </div>

              <div className="flex shrink-0 items-center gap-1.5">
                {routeLabel && (
                  <span className="inline-flex items-center gap-1.5 rounded border border-zinc-800/90 bg-zinc-950/90 px-1.5 py-0.5 font-mono text-[10px] uppercase tracking-wider text-zinc-300">
                    <span
                      className={`h-1.5 w-1.5 rounded-full ${routeDotColor(
                        state.target,
                        state.routeDetail
                      )}`}
                      aria-hidden="true"
                    />
                    {routeLabel}
                  </span>
                )}

                {state.status === "listening" && (
                  <span className="beck-kbd">Alt+Space</span>
                )}

                {canCopy && (
                  <button
                    type="button"
                    onClick={handleCopy}
                    aria-label="Copy response"
                    className={`rounded border px-1.5 py-0.5 font-mono text-[10px] transition-all ${
                      copied
                        ? "border-zinc-700 bg-zinc-900 text-zinc-100 opacity-100"
                        : "border-transparent text-zinc-500 opacity-70 hover:border-zinc-800 hover:bg-zinc-900/90 hover:text-zinc-200 group-hover:opacity-100"
                    }`}
                  >
                    {copied ? "Copied" : "Copy"}
                  </button>
                )}

                {(isExpanded ||
                  state.status === "thinking" ||
                  (state.status === "running" && state.target === "agy")) && (
                  <button
                    type="button"
                    onClick={dismiss}
                    aria-label="Close"
                    className="flex h-5 w-5 items-center justify-center rounded text-xs text-zinc-500 transition-colors hover:bg-zinc-900 hover:text-white"
                  >
                    ×
                  </button>
                )}
              </div>
            </div>

            {isExpanded && (
              <div className="mt-2.5 border-t border-white/[0.07] pt-2.5">
                <div className="relative">
                  <div
                    ref={scrollRef}
                    onScroll={updateScrollFade}
                    className="beck-scroll max-h-72 overflow-y-auto select-text pr-0.5"
                  >
                    {state.status === "error" ? (
                      <pre className="m-0 whitespace-pre-wrap break-words font-sans text-sm leading-relaxed text-zinc-200">
                        {state.error || "Unknown error"}
                      </pre>
                    ) : (
                      <ResultBody
                        text={state.output}
                        isAgy={
                          state.target === "agy" ||
                          state.target.startsWith("agy:")
                        }
                      />
                    )}
                  </div>

                  {showBottomFade && (
                    <div
                      className="pointer-events-none absolute inset-x-0 bottom-0 h-7 bg-gradient-to-t from-[#09090b] via-[#09090b]/75 to-transparent"
                      aria-hidden="true"
                    />
                  )}
                </div>

                <div className="mt-2.5 flex items-center justify-between gap-2 border-t border-white/[0.06] pt-2 font-mono text-[11px] text-zinc-500">
                  <div className="flex min-w-0 items-center gap-2.5">
                    {state.speaking && state.status === "result" && (
                      <span className="inline-flex shrink-0 items-center gap-1.5 text-[10px] uppercase tracking-wider text-zinc-300">
                        <SpeakingBars />
                        Speaking
                      </span>
                    )}
                    <span className="beck-tabular truncate text-[10.5px] text-zinc-500">
                      transcribe:{" "}
                      {state.transcribeMs !== null
                        ? `${state.transcribeMs}ms`
                        : "-"}
                      {" | "}
                      action:{" "}
                      {state.actionMs !== null ? `${state.actionMs}ms` : "-"}
                    </span>
                  </div>

                  <span className="inline-flex shrink-0 items-center gap-1.5 text-[10px] text-zinc-500">
                    <kbd className="beck-kbd">Esc</kbd>
                    {state.speaking && state.status === "result" && (
                      <span className="text-zinc-400">stop</span>
                    )}
                  </span>
                </div>
              </div>
            )}
          </motion.div>
        )}

        {isTimerOnlyVisible && (
          <motion.div
            ref={timerPillRef}
            key="beck-timer-pill"
            initial={{ opacity: 0, y: 4, scale: 0.98 }}
            animate={{ opacity: 1, y: 0, scale: 1 }}
            exit={{ opacity: 0, y: 4, scale: 0.98 }}
            transition={PILL_SPRING}
            onMouseDown={(e) => {
              e.stopPropagation();
              if (timer.status === "finished") {
                dismissTimer();
              }
            }}
            className={`beck-surface group relative w-max shrink-0 whitespace-nowrap overflow-hidden rounded-full border text-white ${
              timer.status === "finished"
                ? "cursor-pointer border-zinc-500/90 px-4 py-2.5"
                : timer.status === "paused"
                  ? "border-zinc-800/75 px-4 py-2.5 opacity-80"
                  : "border-zinc-800/90 px-4 py-2.5"
            }`}
          >
            {timer.status === "finished" ? (
              <div className="flex items-center justify-between gap-3">
                <div className="flex min-w-0 items-center gap-2.5">
                  <PulseDot />
                  <span className="truncate text-[13px] font-medium tracking-tight text-white">
                    {timer.label
                      ? `${capitalizeLabel(timer.label)} — done`
                      : "Timer done"}
                  </span>
                </div>
                <span className="inline-flex shrink-0 items-center gap-1.5 text-[10px] text-zinc-400">
                  <kbd className="beck-kbd">Esc</kbd>
                </span>
              </div>
            ) : (
              <div
                data-tauri-drag-region
                className="flex items-center justify-between gap-3"
              >
                <div className="flex min-w-0 items-center gap-2.5">
                  <span
                    className={`beck-tabular font-mono text-[14px] font-medium tracking-tight ${
                      timer.status === "paused"
                        ? "text-zinc-400"
                        : "text-zinc-100"
                    }`}
                  >
                    {formatTimerClock(timer.remaining_secs)}
                  </span>

                  {timer.label && (
                    <span className="max-w-[160px] truncate text-[12px] text-zinc-400">
                      {capitalizeLabel(timer.label)}
                    </span>
                  )}

                  {timer.status === "paused" && (
                    <span className="rounded border border-zinc-800 bg-zinc-950/90 px-1.5 py-0.5 font-mono text-[9.5px] uppercase tracking-wider text-zinc-400">
                      Paused
                    </span>
                  )}
                </div>

                <div className="flex shrink-0 items-center gap-1">
                  <button
                    type="button"
                    onClick={togglePauseTimer}
                    aria-label={
                      timer.status === "paused" ? "Resume timer" : "Pause timer"
                    }
                    className="rounded border border-transparent px-1.5 py-0.5 font-mono text-[10px] text-zinc-500 opacity-75 transition-all hover:border-zinc-800 hover:bg-zinc-900/90 hover:text-zinc-200 group-hover:opacity-100"
                  >
                    {timer.status === "paused" ? "Resume" : "Pause"}
                  </button>
                  <button
                    type="button"
                    onClick={cancelTimer}
                    aria-label="Cancel timer"
                    className="flex h-5 w-5 items-center justify-center rounded text-xs text-zinc-500 transition-colors hover:bg-zinc-900 hover:text-white"
                  >
                    ×
                  </button>
                </div>
              </div>
            )}

            {timer.status !== "finished" && (
              <div
                className="pointer-events-none absolute inset-x-0 bottom-0 h-[2px] bg-zinc-800/80"
                aria-hidden="true"
              >
                <div
                  className={`h-full transition-[width] duration-300 ease-linear ${
                    timer.status === "paused" ? "bg-zinc-500" : "bg-zinc-100"
                  }`}
                  style={{ width: `${timerProgressPct}%` }}
                />
              </div>
            )}
          </motion.div>
        )}
      </AnimatePresence>
    </div>
  );
}

export default App;
