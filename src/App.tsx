import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { AnimatePresence, motion } from "motion/react";
import { ResultBody } from "./components/ResultBody";
import "./App.css";

interface UiState {
  seq: number;
  status: "idle" | "listening" | "transcribing" | "running" | "result" | "error" | string;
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
};

const PILL_SPRING = {
  type: "spring" as const,
  stiffness: 520,
  damping: 36,
  mass: 0.7,
};

function ListeningBars() {
  return (
    <div className="flex items-center gap-[3px] h-3.5" aria-hidden="true">
      {[0, 0.14, 0.28].map((delay, idx) => (
        <motion.span
          key={idx}
          className="w-[2.5px] rounded-full bg-white"
          animate={{ height: ["5px", "14px", "5px"] }}
          transition={{
            duration: 0.75,
            repeat: Infinity,
            ease: "easeInOut",
            delay,
          }}
        />
      ))}
    </div>
  );
}

function PulseDot() {
  return (
    <motion.span
      className="inline-block h-2 w-2 rounded-full bg-white"
      animate={{ opacity: [1, 0.25, 1] }}
      transition={{ duration: 0.9, repeat: Infinity, ease: "easeInOut" }}
      aria-hidden="true"
    />
  );
}

function App() {
  const [state, setState] = useState<UiState>(INITIAL_STATE);
  const stateRef = useRef<UiState>(INITIAL_STATE);

  const dismiss = useCallback(() => {
    invoke("dismiss").catch(() => {});
  }, []);

  // Register Tauri listener + keyboard/blur handlers exactly once.
  useEffect(() => {
    let cancelled = false;
    let unlisten: (() => void) | undefined;

    const applyState = (next: UiState) => {
      if (cancelled) return;
      if (next.seq < stateRef.current.seq) return;
      stateRef.current = next;
      setState(next);
      // Gentle frontend repaint nudge (never synchronous Win32 UpdateWindow).
      window.requestAnimationFrame(() => {});
    };

    invoke<UiState>("get_state")
      .then((initial) => applyState(initial))
      .catch((err) =>
        applyState({ ...stateRef.current, status: "error", error: String(err) })
      );

    listen<UiState>("beck:state", (event) => {
      applyState(event.payload);
    }).then((fn) => {
      if (cancelled) {
        fn();
      } else {
        unlisten = fn;
      }
    });

    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.preventDefault();
        dismiss();
      }
    };

    window.addEventListener("keydown", onKeyDown);

    return () => {
      cancelled = true;
      if (unlisten) unlisten();
      window.removeEventListener("keydown", onKeyDown);
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  const isVisible = state.status !== "idle";
  const isExpanded = state.status === "result" || state.status === "error";
  const routeLabel = state.target
    ? state.routeDetail
      ? `${state.target}:${state.routeDetail}`
      : state.target
    : "";

  const handleBackdropClick = () => {
    if (isExpanded) {
      dismiss();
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
      className={`flex h-screen w-screen items-end justify-center bg-transparent p-2 ${
        isVisible ? "pointer-events-auto" : "pointer-events-none"
      }`}
      onMouseDown={handleBackdropClick}
    >
      <AnimatePresence>
        {isVisible && (
          <motion.div
            key="beck-pill"
            initial={{ opacity: 0, y: 12, scale: 0.97 }}
            animate={{ opacity: 1, y: 0, scale: 1 }}
            exit={{ opacity: 0, y: 8, scale: 0.97 }}
            transition={PILL_SPRING}
            onMouseDown={(e) => e.stopPropagation()}
            onMouseEnter={handleMouseEnter}
            onMouseLeave={handleMouseLeave}
            className={`border border-[#27272a] bg-[#09090b] text-white transition-[width,border-radius,padding] duration-150 ${
              isExpanded
                ? "w-full max-w-[496px] rounded-2xl px-4 py-3"
                : "w-auto min-w-[220px] max-w-[496px] rounded-full px-4 py-2.5"
            }`}
          >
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

                {state.status === "running" && (
                  <>
                    <PulseDot />
                    <span className="truncate text-[13px] text-white">
                      {state.statusText || state.transcript || "Running…"}
                    </span>
                  </>
                )}

                {state.status === "result" && (
                  <span className="truncate text-[13px] font-medium text-white">
                    {state.transcript || "Done"}
                  </span>
                )}

                {state.status === "error" && (
                  <span className="text-[13px] font-medium text-white">
                    Error
                  </span>
                )}
              </div>

              <div className="flex shrink-0 items-center gap-2">
                {routeLabel && (
                  <span className="rounded border border-[#27272a] bg-black px-1.5 py-0.5 font-mono text-[10px] uppercase tracking-wider text-zinc-300">
                    {routeLabel}
                  </span>
                )}

                {state.status === "listening" && (
                  <span className="font-mono text-[10px] text-zinc-500">
                    Alt+Space
                  </span>
                )}

                {(isExpanded ||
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
              <div className="mt-2.5 border-t border-[#27272a] pt-2.5">
                <div className="beck-scroll max-h-72 overflow-y-auto select-text">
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

                <div className="mt-2 flex items-center justify-between gap-2 border-t border-[#18181b] pt-2 font-mono text-[11px] text-zinc-500">
                  <span>
                    transcribe:{" "}
                    {state.transcribeMs !== null
                      ? `${state.transcribeMs}ms`
                      : "-"}
                    {" | "}
                    action:{" "}
                    {state.actionMs !== null ? `${state.actionMs}ms` : "-"}
                  </span>
                  <span className="text-zinc-600">Esc</span>
                </div>
              </div>
            )}
          </motion.div>
        )}
      </AnimatePresence>
    </div>
  );
}

export default App;
