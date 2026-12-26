import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import "./App.css";

interface UiState {
  status: "idle" | "listening" | "transcribing" | "running" | string;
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
  status: "idle",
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

function App() {
  const [state, setState] = useState<UiState>(INITIAL_STATE);

  useEffect(() => {
    let unlisten: (() => void) | undefined;

    invoke<UiState>("get_state")
      .then((initial) => setState(initial))
      .catch((err) =>
        setState((prev) => ({ ...prev, error: String(err) }))
      );

    listen<UiState>("beck:state", (event) => {
      setState(event.payload);
    }).then((fn) => {
      unlisten = fn;
    });

    return () => {
      if (unlisten) unlisten();
    };
  }, []);

  const isBusy =
    state.status === "transcribing" || state.status === "running";

  const transcribeTiming =
    state.transcribeMs !== null ? `${state.transcribeMs}ms` : "-";
  const actionTiming =
    state.actionMs !== null ? `${state.actionMs}ms` : "-";
  const routeBadge = state.target
    ? state.routeDetail
      ? `${state.target} (${state.routeDetail})`
      : state.target
    : "-";

  return (
    <main className="app">
      <div className="status-row">
        <div>
          <strong>Status:</strong> <code>{state.status}</code>
          <span className="meta">
            {" "}
            | Hotkey: Alt+Space (
            {state.shortcutRegistered ? "active" : "inactive"}) | Whisper:{" "}
            {state.workerReady ? "warm" : "loading"}
          </span>
        </div>
        <button
          type="button"
          disabled={isBusy}
          onClick={() => invoke("toggle_recording")}
        >
          {state.status === "listening" ? "Stop" : "Record"}
        </button>
      </div>

      <div className="meta">
        Route: <code>{routeBadge}</code> | transcribe: {transcribeTiming} |
        action: {actionTiming}
      </div>

      {state.error && (
        <section className="block error">
          <div className="label">Error</div>
          <pre>{state.error}</pre>
        </section>
      )}

      <section className="block">
        <div className="label">Raw Transcript</div>
        <pre>{state.transcript || "(none)"}</pre>
      </section>

      <section className="block">
        <div className="label">Output</div>
        <pre>{state.output || "(none)"}</pre>
      </section>
    </main>
  );
}

export default App;
