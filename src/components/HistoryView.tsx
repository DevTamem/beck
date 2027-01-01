import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import "../App.css";

export interface HistoryEntry {
  id: number;
  timestamp: number;
  transcript: string;
  route: string;
  status: "ok" | "error" | "timeout" | "cancelled" | string;
  detail?: string | null;
  latencyMs?: number | null;
}

function formatLatency(ms: number): string {
  const safe = Math.max(0, Math.round(ms));
  if (safe < 1000) return `${safe}ms`;
  return `${(safe / 1000).toFixed(1)}s`;
}

function formatCompactTimestamp(tsMs: number, nowMs: number): string {
  const diffSec = Math.max(0, Math.floor((nowMs - tsMs) / 1000));
  if (diffSec < 45) return "just now";
  const diffMin = Math.floor(diffSec / 60);
  if (diffMin < 60) return `${diffMin}m ago`;
  const diffHr = Math.floor(diffMin / 60);
  if (diffHr < 6) return `${diffHr}h ago`;

  const d = new Date(tsMs);
  const hh = String(d.getHours()).padStart(2, "0");
  const mm = String(d.getMinutes()).padStart(2, "0");
  return `${hh}:${mm}`;
}

export function HistoryView() {
  const [entries, setEntries] = useState<HistoryEntry[]>([]);
  const [nowMs, setNowMs] = useState(() => Date.now());
  const [copiedId, setCopiedId] = useState<number | null>(null);
  const [rerunningId, setRerunningId] = useState<number | null>(null);
  const [actionError, setActionError] = useState<string | null>(null);
  const copyTimerRef = useRef<number | null>(null);
  const rerunTimerRef = useRef<number | null>(null);

  const closeWindow = useCallback(() => {
    invoke("hide_history_window").catch(() => {});
  }, []);

  useEffect(() => {
    let cancelled = false;
    let unlistenHistory: (() => void) | undefined;

    invoke<HistoryEntry[]>("get_history")
      .then((list) => {
        if (!cancelled) setEntries(list);
      })
      .catch(() => {});

    listen<HistoryEntry[]>("beck:history-updated", (event) => {
      if (!cancelled) {
        setEntries(event.payload);
        setNowMs(Date.now());
      }
    }).then((fn) => {
      if (cancelled) {
        fn();
      } else {
        unlistenHistory = fn;
      }
    });

    const tick = window.setInterval(() => setNowMs(Date.now()), 30_000);

    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.preventDefault();
        closeWindow();
      }
    };
    window.addEventListener("keydown", onKeyDown);

    return () => {
      cancelled = true;
      if (unlistenHistory) unlistenHistory();
      window.clearInterval(tick);
      window.removeEventListener("keydown", onKeyDown);
      if (copyTimerRef.current !== null) window.clearTimeout(copyTimerRef.current);
      if (rerunTimerRef.current !== null) window.clearTimeout(rerunTimerRef.current);
    };
  }, [closeWindow]);

  const handleClear = () => {
    if (entries.length === 0) return;
    setActionError(null);
    invoke("clear_history").catch((err) => setActionError(String(err)));
  };

  const handleCopy = (entry: HistoryEntry) => {
    navigator.clipboard
      .writeText(entry.transcript)
      .then(() => {
        setCopiedId(entry.id);
        if (copyTimerRef.current !== null) {
          window.clearTimeout(copyTimerRef.current);
        }
        copyTimerRef.current = window.setTimeout(() => {
          setCopiedId(null);
          copyTimerRef.current = null;
        }, 1400);
      })
      .catch(() => {});
  };

  const handleRerun = (entry: HistoryEntry) => {
    setActionError(null);
    setRerunningId(entry.id);
    invoke("rerun_command", { id: entry.id })
      .then(() => {
        if (rerunTimerRef.current !== null) {
          window.clearTimeout(rerunTimerRef.current);
        }
        rerunTimerRef.current = window.setTimeout(() => {
          setRerunningId(null);
          rerunTimerRef.current = null;
        }, 900);
      })
      .catch((err) => {
        setRerunningId(null);
        setActionError(String(err));
      });
  };

  return (
    <div className="h-screen w-screen bg-transparent p-1.5">
      <div className="flex h-full w-full flex-col overflow-hidden rounded-xl border border-zinc-800/90 bg-[#09090b] text-zinc-100 shadow-[0_12px_32px_rgba(0,0,0,0.6)]">
        {/* Compact draggable header */}
        <header
          data-tauri-drag-region
          className="flex shrink-0 items-center justify-between border-b border-zinc-800/90 px-3.5 py-2.5"
        >
          <div data-tauri-drag-region className="flex items-center gap-2">
            <span className="text-[13px] font-medium tracking-tight text-white">
              History
            </span>
            {entries.length > 0 && (
              <span className="beck-tabular font-mono text-[10px] text-zinc-500">
                {entries.length}
              </span>
            )}
          </div>

          <div className="flex items-center gap-1.5">
            <button
              type="button"
              onClick={handleClear}
              disabled={entries.length === 0}
              className="rounded border border-zinc-800/90 px-2 py-0.5 font-mono text-[10px] text-zinc-400 transition-colors hover:border-zinc-700 hover:bg-zinc-900 hover:text-zinc-100 disabled:cursor-not-allowed disabled:border-zinc-900 disabled:text-zinc-700 disabled:hover:bg-transparent"
            >
              Clear
            </button>
            <button
              type="button"
              onClick={closeWindow}
              aria-label="Close history"
              className="flex h-5 w-5 items-center justify-center rounded text-xs text-zinc-500 transition-colors hover:bg-zinc-900 hover:text-white"
            >
              ×
            </button>
          </div>
        </header>

        {actionError && (
          <div className="shrink-0 border-b border-zinc-800/90 bg-zinc-950 px-3.5 py-1.5 font-mono text-[10.5px] text-zinc-300">
            {actionError}
          </div>
        )}

        {/* Scrollable command list */}
        <main className="beck-scroll flex-1 overflow-y-auto">
          {entries.length === 0 ? (
            <div className="flex h-full flex-col items-center justify-center px-6 text-center">
              <p className="text-[13px] font-medium text-zinc-300">
                No commands yet
              </p>
              <p className="mt-1 text-[11.5px] text-zinc-500">
                Recent voice commands will appear here.
              </p>
            </div>
          ) : (
            <ul className="m-0 list-none divide-y divide-zinc-800/80 p-0">
              {entries.map((entry) => {
                const isError = entry.status === "error";
                const isTimeout = entry.status === "timeout";
                const isCancelled = entry.status === "cancelled";
                const isFailed = isError || isTimeout;
                const isCopied = copiedId === entry.id;
                const isRerunning = rerunningId === entry.id;

                return (
                  <li
                    key={entry.id}
                    className={`group px-3.5 py-2.5 transition-colors hover:bg-zinc-900/60 ${
                      isFailed ? "border-l-2 border-l-zinc-400 pl-3" : ""
                    }`}
                  >
                    <div className="flex items-start justify-between gap-2">
                      <p className="m-0 min-w-0 flex-1 break-words text-[12.5px] leading-snug text-zinc-100 select-text">
                        {entry.transcript}
                      </p>
                      <span className="beck-tabular shrink-0 pt-0.5 font-mono text-[10px] text-zinc-500">
                        {formatCompactTimestamp(entry.timestamp, nowMs)}
                      </span>
                    </div>

                    {entry.detail && (
                      <p
                        className={`m-0 mt-1 line-clamp-2 break-words text-[11px] leading-snug select-text ${
                          isFailed ? "text-zinc-300" : "text-zinc-500"
                        }`}
                      >
                        {entry.detail}
                      </p>
                    )}

                    <div className="mt-2 flex items-center justify-between gap-2">
                      <div className="flex flex-wrap items-center gap-1.5">
                        <span className="rounded border border-zinc-800 bg-zinc-950 px-1.5 py-0.5 font-mono text-[9.5px] uppercase tracking-wider text-zinc-400">
                          {entry.route}
                        </span>
                        {entry.latencyMs != null && (
                          <span className="beck-tabular font-mono text-[9.5px] text-zinc-500">
                            {formatLatency(entry.latencyMs)}
                          </span>
                        )}
                        {isFailed && (
                          <span className="inline-flex items-center gap-1 rounded border border-zinc-600 bg-zinc-900 px-1.5 py-0.5 font-mono text-[9.5px] uppercase tracking-wider text-zinc-100">
                            <span
                              className="h-1.5 w-1.5 rounded-full bg-zinc-100"
                              aria-hidden="true"
                            />
                            {isTimeout ? "timeout" : "error"}
                          </span>
                        )}
                        {isCancelled && (
                          <span className="rounded border border-zinc-800 bg-zinc-950 px-1.5 py-0.5 font-mono text-[9.5px] uppercase tracking-wider text-zinc-400">
                            cancelled
                          </span>
                        )}
                      </div>

                      <div className="flex items-center gap-1 opacity-75 transition-opacity group-hover:opacity-100">
                        <button
                          type="button"
                          onClick={() => handleCopy(entry)}
                          className={`rounded border px-1.5 py-0.5 font-mono text-[10px] transition-colors ${
                            isCopied
                              ? "border-zinc-700 bg-zinc-900 text-white"
                              : "border-transparent text-zinc-400 hover:border-zinc-800 hover:bg-zinc-900 hover:text-zinc-100"
                          }`}
                        >
                          {isCopied ? "Copied" : "Copy"}
                        </button>
                        <button
                          type="button"
                          onClick={() => handleRerun(entry)}
                          disabled={isRerunning}
                          className="rounded border border-transparent px-1.5 py-0.5 font-mono text-[10px] text-zinc-400 transition-colors hover:border-zinc-800 hover:bg-zinc-900 hover:text-white disabled:text-zinc-600"
                        >
                          {isRerunning ? "Running…" : "Re-run"}
                        </button>
                      </div>
                    </div>
                  </li>
                );
              })}
            </ul>
          )}
        </main>
      </div>
    </div>
  );
}
