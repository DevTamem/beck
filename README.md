# Beck

Beck is a lightweight, local Windows 11 voice launcher built with Tauri v2 (Rust + React + TypeScript). It transcribes speech locally with `faster-whisper`, executes zero-token native Windows commands (including a built-in countdown timer and multi-step workspace macros) instantly, falls back to the **Antigravity CLI (`agy`)** as its current AI backend with strictly isolated MCP profiles for web fetching or local file inspection, and optionally speaks responses aloud offline with `kokoro-onnx`.

## Architecture

```text
Alt+Space hotkey / optional openWakeWord (ONNX)
  │
  ▼
Native Rust mic capture (cpal -> 16 kHz mono WAV)
  │
  ▼
Persistent local faster-whisper worker (uv + Python 3.12, base.en int8 CPU)
  │
  ▼
Rust local router (src-tauri/src/router.rs — strips filler prefixes, local-first precedence)
  ├── local:*        -> 0-token Win32 & local actions (apps, allowlisted kill, media,
  │                     volume & Core Audio mute/unmute, time/date, countdown timer,
  │                     workspace macros, Google search, lock/Modern Standby sleep)
  ├── LOCAL:BLOCKED  -> refuses non-allowlisted voice kills or combined web + files prompts
  └── Antigravity CLI fallback -> non-interactive `agy -p "<prompt>" --mode auto` (20s timeout)
                        ├── agy       (no MCP servers)
                        ├── agy:web   (mcp-web.json -> fetch only)
                        └── agy:files (mcp-files.json -> filesystem only)
                        ▼
               Optional local kokoro-onnx TTS worker (uv + Python 3.12, interruptible barge-in)
```

## Prerequisites (Windows 11)

- **WebView2 Runtime** (pre-installed on Windows 11)
- **`uv`** (`uv` + `uvx`, used to run isolated Python 3.12 workers for `faster-whisper`, `openWakeWord`, `kokoro-onnx`, and `mcp-server-fetch`)
- **Node.js** (LTS, includes `npm` and `npx` — required for building from source and for the `mcp-files.json` filesystem MCP server)
- **Rust** toolchain (`rustup` + MSVC build tools — required when building from source)
- **Antigravity CLI (`agy`)** *(optional for local-only use; required for AI fallback queries)* — install the Antigravity CLI, ensure `agy` is on `PATH`, and sign in with your own account. Beck does not bundle an account or API keys. All local fast-path commands (app shortcuts, macros, countdown timer, media, volume, time/date, lock/sleep, Google search) work without `agy` installed or signed in.

## Quick Start

**Option 1 — Pre-built Windows installer:** Download the latest `.exe` (NSIS) or `.msi` installer from [GitHub Releases](https://github.com/DevTamem/beck/releases).

**Option 2 — Build and run from source:**

```powershell
git clone https://github.com/DevTamem/beck.git
cd beck
npm install
npm run tauri dev
```

Press **`Alt+Space`** to start listening and **`Alt+Space`** again to run the command. Pressing **`Alt+Space`** while Beck is **speaking** (barge-in) or **thinking** (in-flight `agy` call) immediately cancels the active TTS or `agy` process and starts a new recording. Press **`Escape`** while listening, thinking, or speaking to abort/stop immediately; when Beck is idle and a countdown timer has finished, **`Escape`** (or clicking the pill) dismisses the finished timer without cancelling an actively running one.

## Countdown Timer, Local-First Routing & Workspace Macros

- **Local-first routing:** Transcripts are normalized (preserving decimals) and stripped of common leading/trailing filler phrases (`hey beck`, `beck`, `please`, `can you`, `could you`, `thanks`) before matching. Explicit local-first precedence checks built-in commands, allowlisted `open`/`kill` shortcuts, and workspace macros before falling back to `agy` with isolated MCP profiles (`mcp-files.json`, `mcp-web.json`, or no MCP servers).
- **Countdown timer (`local:timer`):** Single in-memory countdown timer tracked in Rust with `std::time::Instant` (cleared when Beck quits; starting a new timer replaces the active one). Supports flexible phrasings, decimals, spoken numbers/fractions, and optional labels (`set the timer for 10 minutes`, `10 minute timer`, `countdown from 45 seconds`, `set a 5 minute coffee timer`, `2.5 minutes`, `1.5m`, `half an hour timer`, `remind me in 15 minutes to stretch`), plus controls (`pause timer`, `resume timer`, `cancel the timer`, `how much time is left`) without colliding with `what time is it`, bare media `pause`/`resume`/`stop`, or non-timer questions like `"what is a watchdog timer?"`. Renders a compact, non-focusable monochrome pill tightly sized to its bounds with a progress bar and minimal Pause/Resume/`×` controls; on completion it plays a soft Web Audio chime, speaks `"Timer done"` / `"<label> timer done"` if TTS is enabled, and auto-dismisses after 15 seconds.
- **Workspace macros (`local:macro`):** Multi-step workflows defined in `%APPDATA%\com.devtamem.beck\macros.json` supporting `app` (with optional `args`, `cwd`, `skip_if_running`, `process`), `url` (`http://`, `https://`, `spotify:`), `folder`, `delay` (up to 5000 ms), `volume`, `media_key` (with optional `only_if_paused`), `kill` (with a protected-process blocklist), and `system` (`lock`, `sleep`, `display_off`) steps. Say a trigger directly or prefixed with `run`/`launch`/`start`/`activate`/`open`/`play`, or say `"list macros"` to inspect configured macros.

## Auto-Generated Config Files

On first launch, Beck creates its user-editable configs inside `%APPDATA%\com.devtamem.beck` (only if missing; existing files are never overwritten):

| File | Purpose |
| :--- | :--- |
| `shortcuts.json` | Live-reloaded app launchers (`spotify`, `discord`, `chrome`, `youtube`) and explicit `kill_allowlist` (`Spotify.exe`, `Discord.exe`, `chrome.exe`). |
| `macros.json` | User-editable multi-step workspace macros (starter template includes `Dev Mode` and `Leaving Desk`). |
| `mcp-files.json` | `stdio` MCP profile (`@modelcontextprotocol/server-filesystem`) scoped strictly to your resolved `Desktop` and `Documents` folders. |
| `mcp-web.json` | `stdio` MCP profile (`mcp-server-fetch` via `uvx --python 3.12`) for webpage fetching/summarization. |
| `wakeword.json` | Local `openWakeWord` (ONNX) settings. Defaults to `"enabled": false`, `"model": "hey_jarvis"`, `"threshold": 0.5`, `"cooldown_ms": 2000`, `"custom_model_path": null`. |
| `tts.json` | Local `kokoro-onnx` TTS settings. Defaults to `"enabled": true`, `"voice": "af_heart"`, `"speed": 1.0`, `"max_chars": 450`, `"speak_local_actions": false`, `"voice_barge_in": false`. |
| `history.json` | Persistent 50-entry command history ring buffer (newest first) recording `route` (with MCP profile), `latencyMs`, and `status` (`ok`, `error`, `timeout`, `cancelled`), updated automatically and clearable from the History window. |

Minimal `%APPDATA%\com.devtamem.beck\macros.json` example:

```json
{
  "macros": [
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
```

Optional environment variables:
- `BECK_WHISPER_MODEL=small.en` (defaults to `base.en`) if you want a larger local Whisper model.
- `BECK_AGY_TIMEOUT_SECS=20` (defaults to `20`, clamped to `5–300`) to configure the Antigravity CLI timeout; on timeout, Beck kills the `agy` child process tree cleanly and shows a brief recoverable error state.

## TTS Setup (`kokoro-onnx`)

TTS model files live outside Git in `%APPDATA%\com.devtamem.beck\tts_models\`. Download the two required files from the [`thewh1teagle/kokoro-onnx` `model-files-v1.1` release](https://github.com/thewh1teagle/kokoro-onnx/releases/tag/model-files-v1.1) into that folder:

- `kokoro-v1.0.fp16.onnx` (~156 MB, recommended; `kokoro-v1.0.int8.onnx` is supported as a fallback)
- `voices-v1.0.bin` (~27 MB)

Minimal `%APPDATA%\com.devtamem.beck\tts.json`:

```json
{
  "enabled": true,
  "voice": "af_heart",
  "speed": 1.0,
  "max_chars": 450,
  "speak_local_actions": false,
  "voice_barge_in": false
}
```

`uv` automatically manages the isolated Python 3.12 dependencies (`kokoro-onnx`, `sounddevice`, `numpy`) on first launch—no global Python installs are needed.

**Interruptible TTS (Barge-In):**
- **Always on:** Pressing **`Alt+Space`** or saying your **`openWakeWord`** wake phrase while Beck is speaking immediately aborts TTS playback and transitions directly to `listening`.
- **Opt-in voice barge-in (headphones):** Enable `"voice_barge_in": true` (or toggle **Voice barge-in (headphones)** in Settings) to interrupt speech simply by talking. Uses a lightweight RMS gate with a 500 ms rolling pre-roll buffer so the start of your utterance isn't clipped. Intended for headphones—there is no acoustic echo cancellation (AEC), so it may self-trigger on speakers.

## Optional Read-Only Allow-Rules for Antigravity CLI (`agy`)

Beck never reads or modifies `~/.gemini`. If you want the Antigravity CLI (`agy`) to auto-approve read-only MCP tools without prompting, you can manually add narrow allow-rules to `%USERPROFILE%\.gemini\antigravity-cli\settings.json`:

```json
{
  "tools": {
    "allow": [
      "mcp(fetch/fetch)",
      "mcp(filesystem/list_directory)",
      "mcp(filesystem/read_file)",
      "mcp(filesystem/search_files)"
    ]
  }
}
```

> **Security warning:** Do **not** run Beck with `--dangerously-skip-permissions` and do **not** allow wildcard `mcp(filesystem/*)` (which would grant write/delete tools).

## System Tray, History & Settings

Beck uses a custom red transparent app and system tray icon with dynamic tray states and tooltips:

- **`Beck — Idle`** — standard red icon (standby, including when wake-word is armed)
- **`Beck — Listening`** — emerald-green indicator dot while actively recording
- **`Beck — Thinking`** — thinking indicator while transcribing, running a macro, or waiting on `agy`
- **`Beck — Error`** — brief recoverable error state (e.g., `agy` timeout or failure) before returning to idle
- **`Beck — Muted`** — grayed-out icon with a diagonal slash when Windows master audio is muted (via Core Audio `IAudioEndpointVolume`)

**Left-click** the tray icon to toggle the floating Beck pill. **Right-click** for the context menu:

- **Show Beck / Hide Beck** — toggles main pill visibility
- **Pause Listening / Resume Listening** — toggles background `openWakeWord` listening (persisted to `wakeword.json`)
- **Mute / Unmute** — toggles Windows master audio via `IAudioEndpointVolume` and updates the tray state
- **History** — opens the dedicated monochrome **History** window (`380×480`) showing the last 50 executed commands (newest first) from `history.json` with live updates, route/MCP profile badges, execution latency (`latencyMs`), `error`/`timeout`/`cancelled` status badges, per-row **Copy** and **Re-run**, **Clear**, and `Esc`/blur hide
- **Settings** — opens the dedicated monochrome **Settings** window (`420×520`, hides on `Esc`, `×`, or tray toggle) with two tabs:
  - **General:** Wake Word toggle, Kokoro TTS enabled / voice / speed (`0.5×–2.0×`) / `Speak local actions` / `Voice barge-in (headphones)` (persisted to `tts.json`), and **Launch at Startup** (release builds only)
  - **Macros:** read-only list of configured macros with triggers, step summaries, per-macro **Run**, **Refresh**, **Edit File** (`macros.json`), and **Folder** (`%APPDATA%\com.devtamem.beck`)
- **Quit** — cleanly stops the timer thread, Whisper worker, wake-word worker, TTS worker, and any active `agy` child process tree before exiting

## Roadmap

- Custom `"Hey Beck"` `.onnx` wake-word model
- Private-IP / loopback blocking on `mcp-server-fetch`
- Signed Windows installer packaging

## License

MIT — see [LICENSE](./LICENSE). For security details and contributing guidelines, see [SECURITY.md](./SECURITY.md) and [CONTRIBUTING.md](./CONTRIBUTING.md).
