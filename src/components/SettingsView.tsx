import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import "../App.css";

interface SettingsPayload {
  wakewordEnabled: boolean;
  ttsEnabled: boolean;
  ttsVoice: string;
  ttsSpeed: number;
  ttsSpeakLocalActions: boolean;
  voiceBargeIn: boolean;
  autostartAvailable: boolean;
  autostartEnabled: boolean;
}

interface MacroStepView {
  kind: string;
  summary: string;
}

interface MacroView {
  name: string;
  triggers: string[];
  steps: MacroStepView[];
}

interface MacrosPayload {
  path: string;
  macros: MacroView[];
}

const DEFAULT_SETTINGS: SettingsPayload = {
  wakewordEnabled: false,
  ttsEnabled: true,
  ttsVoice: "af_heart",
  ttsSpeed: 1.0,
  ttsSpeakLocalActions: false,
  voiceBargeIn: false,
  autostartAvailable: false,
  autostartEnabled: false,
};

const KOKORO_VOICES = [
  "af_heart",
  "af_bella",
  "af_nicole",
  "af_sarah",
  "af_sky",
  "am_adam",
  "am_michael",
  "bf_emma",
  "bf_isabella",
  "bm_george",
  "bm_lewis",
];

function Toggle({
  checked,
  disabled,
  label,
  onChange,
}: {
  checked: boolean;
  disabled?: boolean;
  label: string;
  onChange: (next: boolean) => void;
}) {
  return (
    <button
      type="button"
      role="switch"
      aria-checked={checked}
      aria-label={label}
      disabled={disabled}
      onClick={() => onChange(!checked)}
      className={`relative inline-flex h-5 w-9 shrink-0 items-center rounded-full border transition-colors ${
        checked
          ? "border-zinc-200 bg-zinc-100"
          : "border-zinc-700 bg-zinc-900"
      } disabled:cursor-not-allowed disabled:opacity-40`}
    >
      <span
        className={`inline-block h-3.5 w-3.5 rounded-full transition-transform ${
          checked
            ? "translate-x-[18px] bg-[#09090b]"
            : "translate-x-[2px] bg-zinc-400"
        }`}
      />
    </button>
  );
}

export function SettingsView() {
  const [tab, setTab] = useState<"general" | "macros">("general");
  const [settings, setSettings] = useState<SettingsPayload>(DEFAULT_SETTINGS);
  const [voiceDraft, setVoiceDraft] = useState(DEFAULT_SETTINGS.ttsVoice);
  const [speedDraft, setSpeedDraft] = useState(DEFAULT_SETTINGS.ttsSpeed);
  const [macrosPayload, setMacrosPayload] = useState<MacrosPayload>({
    path: "",
    macros: [],
  });
  const [runningMacro, setRunningMacro] = useState<string | null>(null);
  const [savedNotice, setSavedNotice] = useState<string | null>(null);
  const [errorMsg, setErrorMsg] = useState<string | null>(null);
  const savedTimerRef = useRef<number | null>(null);
  const runTimerRef = useRef<number | null>(null);

  const flashSaved = useCallback((msg = "Saved") => {
    setErrorMsg(null);
    setSavedNotice(msg);
    if (savedTimerRef.current !== null) {
      window.clearTimeout(savedTimerRef.current);
    }
    savedTimerRef.current = window.setTimeout(() => {
      setSavedNotice(null);
      savedTimerRef.current = null;
    }, 1500);
  }, []);

  const closeWindow = useCallback(() => {
    invoke("hide_settings_window").catch(() => {});
  }, []);

  const refreshMacros = useCallback(() => {
    invoke<MacrosPayload>("get_macros")
      .then((payload) => setMacrosPayload(payload))
      .catch((err) => setErrorMsg(String(err)));
  }, []);

  useEffect(() => {
    let cancelled = false;
    let unlistenSettings: (() => void) | undefined;

    invoke<SettingsPayload>("get_settings")
      .then((payload) => {
        if (cancelled) return;
        setSettings(payload);
        setVoiceDraft(payload.ttsVoice);
        setSpeedDraft(payload.ttsSpeed);
      })
      .catch((err) => {
        if (!cancelled) setErrorMsg(String(err));
      });

    refreshMacros();

    listen<SettingsPayload>("beck:settings-updated", (event) => {
      if (cancelled) return;
      const next = event.payload;
      setSettings(next);
      setVoiceDraft(next.ttsVoice);
      setSpeedDraft(next.ttsSpeed);
    }).then((fn) => {
      if (cancelled) {
        fn();
      } else {
        unlistenSettings = fn;
      }
    });

    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.preventDefault();
        closeWindow();
      }
    };
    window.addEventListener("keydown", onKeyDown);

    return () => {
      cancelled = true;
      if (unlistenSettings) unlistenSettings();
      window.removeEventListener("keydown", onKeyDown);
      if (savedTimerRef.current !== null) window.clearTimeout(savedTimerRef.current);
      if (runTimerRef.current !== null) window.clearTimeout(runTimerRef.current);
    };
  }, [closeWindow, refreshMacros]);

  useEffect(() => {
    if (tab === "macros") {
      refreshMacros();
    }
  }, [tab, refreshMacros]);

  const handleWakewordToggle = (enabled: boolean) => {
    setErrorMsg(null);
    invoke<SettingsPayload>("update_wakeword_enabled", { enabled })
      .then((next) => {
        setSettings(next);
        flashSaved();
      })
      .catch((err) => setErrorMsg(String(err)));
  };

  const commitTts = (patch: {
    enabled?: boolean;
    voice?: string;
    speed?: number;
    speakLocalActions?: boolean;
    voiceBargeIn?: boolean;
  }) => {
    setErrorMsg(null);
    const enabled = patch.enabled ?? settings.ttsEnabled;
    const voice = (patch.voice ?? voiceDraft).trim() || "af_heart";
    const speed = patch.speed ?? speedDraft;
    const speakLocalActions =
      patch.speakLocalActions ?? settings.ttsSpeakLocalActions;
    const voiceBargeIn = patch.voiceBargeIn ?? settings.voiceBargeIn;

    invoke<SettingsPayload>("update_tts_settings", {
      enabled,
      voice,
      speed,
      speakLocalActions,
      voiceBargeIn,
    })
      .then((next) => {
        setSettings(next);
        setVoiceDraft(next.ttsVoice);
        setSpeedDraft(next.ttsSpeed);
        flashSaved();
      })
      .catch((err) => setErrorMsg(String(err)));
  };

  const handleAutostartToggle = (enabled: boolean) => {
    setErrorMsg(null);
    invoke<SettingsPayload>("update_autostart_enabled", { enabled })
      .then((next) => {
        setSettings(next);
        flashSaved();
      })
      .catch((err) => setErrorMsg(String(err)));
  };

  const handleOpenMacrosFile = () => {
    setErrorMsg(null);
    invoke("open_macros_file").catch((err) => setErrorMsg(String(err)));
  };

  const handleOpenConfigFolder = () => {
    setErrorMsg(null);
    invoke("open_config_folder").catch((err) => setErrorMsg(String(err)));
  };

  const handleRunMacro = (name: string) => {
    setErrorMsg(null);
    setRunningMacro(name);
    invoke("run_macro_by_name", { name })
      .then(() => {
        if (runTimerRef.current !== null) {
          window.clearTimeout(runTimerRef.current);
        }
        runTimerRef.current = window.setTimeout(() => {
          setRunningMacro(null);
          runTimerRef.current = null;
        }, 900);
      })
      .catch((err) => {
        setRunningMacro(null);
        setErrorMsg(String(err));
      });
  };

  const voiceDirty = voiceDraft.trim() !== settings.ttsVoice;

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
              Settings
            </span>
            {savedNotice && (
              <span className="font-mono text-[10px] text-zinc-400">
                · {savedNotice}
              </span>
            )}
          </div>

          <button
            type="button"
            onClick={closeWindow}
            aria-label="Close settings"
            className="flex h-5 w-5 items-center justify-center rounded text-xs text-zinc-500 transition-colors hover:bg-zinc-900 hover:text-white"
          >
            ×
          </button>
        </header>

        {/* Two-tab switch */}
        <nav className="flex shrink-0 border-b border-zinc-800/90 px-3.5">
          {(["general", "macros"] as const).map((key) => {
            const active = tab === key;
            return (
              <button
                key={key}
                type="button"
                onClick={() => setTab(key)}
                className={`relative mr-4 py-2 text-[12px] font-medium capitalize transition-colors ${
                  active ? "text-white" : "text-zinc-500 hover:text-zinc-300"
                }`}
              >
                {key}
                {active && (
                  <span
                    className="absolute inset-x-0 bottom-0 h-[1.5px] bg-white"
                    aria-hidden="true"
                  />
                )}
              </button>
            );
          })}
        </nav>

        {errorMsg && (
          <div className="shrink-0 border-b border-zinc-800/90 bg-zinc-950 px-3.5 py-1.5 font-mono text-[10.5px] text-zinc-300">
            {errorMsg}
          </div>
        )}

        {/* Tab content */}
        <main className="beck-scroll flex-1 overflow-y-auto">
          {tab === "general" ? (
            <div className="divide-y divide-zinc-800/80">
              {/* Wake Word */}
              <section className="px-3.5 py-3">
                <div className="flex items-center justify-between gap-3">
                  <div className="min-w-0">
                    <div className="text-[12.5px] font-medium text-zinc-100">
                      Wake Word
                    </div>
                    <p className="m-0 mt-0.5 text-[11px] text-zinc-500">
                      Listen for the wake phrase in the background.
                    </p>
                  </div>
                  <Toggle
                    checked={settings.wakewordEnabled}
                    label="Wake Word"
                    onChange={handleWakewordToggle}
                  />
                </div>
              </section>

              {/* Voice Replies (TTS) */}
              <section className="space-y-3 px-3.5 py-3">
                <div className="flex items-center justify-between gap-3">
                  <div className="min-w-0">
                    <div className="text-[12.5px] font-medium text-zinc-100">
                      Voice Replies (TTS)
                    </div>
                    <p className="m-0 mt-0.5 text-[11px] text-zinc-500">
                      Speak responses using Kokoro ONNX.
                    </p>
                  </div>
                  <Toggle
                    checked={settings.ttsEnabled}
                    label="Voice Replies"
                    onChange={(enabled) => commitTts({ enabled })}
                  />
                </div>

                {/* Voice selector / input */}
                <div className="space-y-1">
                  <label
                    htmlFor="tts-voice-input"
                    className="block font-mono text-[10px] uppercase tracking-wider text-zinc-500"
                  >
                    Voice
                  </label>
                  <div className="flex items-center gap-1.5">
                    <input
                      id="tts-voice-input"
                      type="text"
                      list="kokoro-voices"
                      value={voiceDraft}
                      onChange={(e) => setVoiceDraft(e.target.value)}
                      onBlur={() => {
                        if (voiceDirty) commitTts({ voice: voiceDraft });
                      }}
                      onKeyDown={(e) => {
                        if (e.key === "Enter") {
                          e.preventDefault();
                          commitTts({ voice: voiceDraft });
                        }
                      }}
                      placeholder="af_heart"
                      className="min-w-0 flex-1 rounded border border-zinc-800 bg-zinc-950 px-2.5 py-1 font-mono text-[11.5px] text-zinc-100 outline-none transition-colors focus:border-zinc-500"
                    />
                    <datalist id="kokoro-voices">
                      {KOKORO_VOICES.map((v) => (
                        <option key={v} value={v} />
                      ))}
                    </datalist>
                    {voiceDirty && (
                      <button
                        type="button"
                        onClick={() => commitTts({ voice: voiceDraft })}
                        className="rounded border border-zinc-700 bg-zinc-900 px-2 py-1 font-mono text-[10px] text-white transition-colors hover:border-zinc-500"
                      >
                        Apply
                      </button>
                    )}
                  </div>
                </div>

                {/* Speed slider */}
                <div className="space-y-1">
                  <div className="flex items-center justify-between">
                    <label
                      htmlFor="tts-speed-input"
                      className="font-mono text-[10px] uppercase tracking-wider text-zinc-500"
                    >
                      Speed
                    </label>
                    <span className="beck-tabular font-mono text-[11px] text-zinc-300">
                      {speedDraft.toFixed(2)}×
                    </span>
                  </div>
                  <input
                    id="tts-speed-input"
                    type="range"
                    min={0.5}
                    max={2.0}
                    step={0.05}
                    value={speedDraft}
                    onChange={(e) => setSpeedDraft(parseFloat(e.target.value))}
                    onMouseUp={() => commitTts({ speed: speedDraft })}
                    onKeyUp={() => commitTts({ speed: speedDraft })}
                    onBlur={() => {
                      if (Math.abs(speedDraft - settings.ttsSpeed) > 0.001) {
                        commitTts({ speed: speedDraft });
                      }
                    }}
                    className="h-1 w-full cursor-pointer appearance-none rounded bg-zinc-800 [&::-webkit-slider-thumb]:h-3 [&::-webkit-slider-thumb]:w-3 [&::-webkit-slider-thumb]:appearance-none [&::-webkit-slider-thumb]:rounded-full [&::-webkit-slider-thumb]:bg-white"
                  />
                  <div className="relative h-3.5 font-mono text-[9.5px] text-zinc-600">
                    <span className="absolute left-0 top-0">0.5×</span>
                    <span
                      className="absolute top-0 -translate-x-1/2"
                      style={{ left: "calc(33.3333% + 2px)" }}
                    >
                      1.0×
                    </span>
                    <span className="absolute right-0 top-0">2.0×</span>
                  </div>
                </div>

                {/* Speak local actions */}
                <div className="flex items-center justify-between gap-3 pt-1">
                  <div className="min-w-0">
                    <div className="text-[12px] text-zinc-200">
                      Speak local actions
                    </div>
                    <p className="m-0 mt-0.5 text-[11px] text-zinc-500">
                      Also read out confirmations for local commands.
                    </p>
                  </div>
                  <Toggle
                    checked={settings.ttsSpeakLocalActions}
                    label="Speak local actions"
                    onChange={(speakLocalActions) =>
                      commitTts({ speakLocalActions })
                    }
                  />
                </div>

                {/* Voice barge-in (headphones) */}
                <div className="flex items-center justify-between gap-3 pt-1">
                  <div className="min-w-0">
                    <div className="text-[12px] text-zinc-200">
                      Voice barge-in (headphones)
                    </div>
                    <p className="m-0 mt-0.5 text-[11px] text-zinc-500">
                      Interrupt speech by talking; may self-trigger on speakers
                      (no AEC).
                    </p>
                  </div>
                  <Toggle
                    checked={settings.voiceBargeIn}
                    label="Voice barge-in (headphones)"
                    onChange={(voiceBargeIn) => commitTts({ voiceBargeIn })}
                  />
                </div>
              </section>

              {/* Launch at Startup */}
              <section className="px-3.5 py-3">
                <div className="flex items-center justify-between gap-3">
                  <div className="min-w-0">
                    <div className="text-[12.5px] font-medium text-zinc-100">
                      Launch at Startup
                    </div>
                    <p className="m-0 mt-0.5 text-[11px] text-zinc-500">
                      {settings.autostartAvailable
                        ? "Start Beck automatically when you sign in."
                        : "Available in release builds only."}
                    </p>
                  </div>
                  <Toggle
                    checked={settings.autostartEnabled}
                    disabled={!settings.autostartAvailable}
                    label="Launch at Startup"
                    onChange={handleAutostartToggle}
                  />
                </div>
              </section>
            </div>
          ) : (
            <div className="flex h-full flex-col">
              {/* Macros toolbar */}
              <div className="flex shrink-0 items-center justify-between gap-2 border-b border-zinc-800/80 px-3.5 py-2">
                <span
                  title={macrosPayload.path}
                  className="min-w-0 truncate font-mono text-[10px] text-zinc-500"
                >
                  macros.json
                </span>
                <div className="flex shrink-0 items-center gap-1.5">
                  <button
                    type="button"
                    onClick={refreshMacros}
                    className="rounded border border-zinc-800 px-2 py-0.5 font-mono text-[10px] text-zinc-400 transition-colors hover:border-zinc-700 hover:bg-zinc-900 hover:text-zinc-100"
                  >
                    Refresh
                  </button>
                  <button
                    type="button"
                    onClick={handleOpenMacrosFile}
                    className="rounded border border-zinc-800 px-2 py-0.5 font-mono text-[10px] text-zinc-300 transition-colors hover:border-zinc-600 hover:bg-zinc-900 hover:text-white"
                  >
                    Edit File
                  </button>
                  <button
                    type="button"
                    onClick={handleOpenConfigFolder}
                    className="rounded border border-zinc-800 px-2 py-0.5 font-mono text-[10px] text-zinc-400 transition-colors hover:border-zinc-700 hover:bg-zinc-900 hover:text-zinc-100"
                  >
                    Folder
                  </button>
                </div>
              </div>

              {macrosPayload.macros.length === 0 ? (
                <div className="flex flex-1 flex-col items-center justify-center px-6 text-center">
                  <p className="text-[13px] font-medium text-zinc-300">
                    No macros configured
                  </p>
                  <p className="mt-1 text-[11.5px] text-zinc-500">
                    Open macros.json to define multi-step voice macros.
                  </p>
                </div>
              ) : (
                <ul className="m-0 list-none divide-y divide-zinc-800/80 p-0">
                  {macrosPayload.macros.map((macro) => {
                    const isRunning = runningMacro === macro.name;
                    return (
                      <li key={macro.name} className="px-3.5 py-3">
                        <div className="flex items-start justify-between gap-2">
                          <div className="min-w-0">
                            <div className="text-[12.5px] font-medium text-white">
                              {macro.name}
                            </div>
                            {macro.triggers.length > 0 && (
                              <div className="mt-1 flex flex-wrap gap-1">
                                {macro.triggers.map((trig) => (
                                  <span
                                    key={trig}
                                    className="rounded border border-zinc-800 bg-zinc-950 px-1.5 py-0.5 font-mono text-[9.5px] text-zinc-400"
                                  >
                                    “{trig}”
                                  </span>
                                ))}
                              </div>
                            )}
                          </div>

                          <button
                            type="button"
                            disabled={isRunning}
                            onClick={() => handleRunMacro(macro.name)}
                            className="shrink-0 rounded border border-zinc-800 bg-zinc-950 px-2 py-0.5 font-mono text-[10px] text-zinc-300 transition-colors hover:border-zinc-600 hover:bg-zinc-900 hover:text-white disabled:text-zinc-600"
                          >
                            {isRunning ? "Running…" : "Run"}
                          </button>
                        </div>

                        {macro.steps.length > 0 && (
                          <ol className="m-0 mt-2 list-none space-y-1 border-l border-zinc-800 pl-2.5">
                            {macro.steps.map((step, idx) => (
                              <li
                                key={idx}
                                className="flex items-baseline gap-1.5 font-mono text-[10.5px]"
                              >
                                <span className="shrink-0 uppercase text-zinc-500">
                                  {step.kind}
                                </span>
                                <span className="min-w-0 truncate text-zinc-300">
                                  {step.summary}
                                </span>
                              </li>
                            ))}
                          </ol>
                        )}
                      </li>
                    );
                  })}
                </ul>
              )}
            </div>
          )}
        </main>
      </div>
    </div>
  );
}
