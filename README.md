# Beck

Beck is a lightweight, local Windows 11 voice launcher built with Tauri v2 (Rust + React + TypeScript). It transcribes speech locally with `faster-whisper`, executes zero-token native Windows commands instantly, falls back to the `agy` CLI with strictly isolated MCP profiles for web fetching or local file inspection, and optionally speaks responses aloud offline with `kokoro-onnx`.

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
Rust local router (src-tauri/src/router.rs)
  ├── local:*        -> 0-token Win32 actions (apps, allowlisted kill, media, volume,
  │                     time/date, Google search, lock/Modern Standby sleep)
  ├── LOCAL:BLOCKED  -> refuses non-allowlisted kills or combined web + files prompts
  └── agy fallback   -> non-interactive `agy -p "<prompt>" --mode auto`
                        ├── agy       (no MCP servers)
                        ├── agy:web   (mcp-web.json -> fetch only)
                        └── agy:files (mcp-files.json -> filesystem only)
                        ▼
               Optional local kokoro-onnx TTS worker (uv + Python 3.12, pipelined CPU)
```

## Prerequisites (Windows 11)

- **Rust** toolchain (`rustup` + MSVC build tools)
- **Node.js** (LTS, includes `npm` and `npx`)
- **`uv`** (`uv` + `uvx`, used to run isolated Python 3.12 workers for `faster-whisper`, `openWakeWord`, `kokoro-onnx`, and `mcp-server-fetch`)
- **`agy` CLI** installed and authenticated on `PATH` (for non-local AI fallback queries)
- **WebView2 Runtime** (pre-installed on Windows 11)

## Quick Start

```powershell
git clone https://github.com/DevTamem/beck.git
cd beck
npm install
npm run tauri dev
```

Press **`Alt+Space`** to start listening and **`Alt+Space`** again to run the command (or interrupt active TTS speech and start a new recording). Press **`Escape`** while listening, running `agy`, or speaking to abort/stop immediately.

## Auto-Generated Config Files

On first launch, Beck creates its user-editable configs inside `%APPDATA%\com.devtamem.beck` (only if missing; existing files are never overwritten):

| File | Purpose |
| :--- | :--- |
| `shortcuts.json` | Live-reloaded app launchers (`spotify`, `discord`, `chrome`, `youtube`) and explicit `kill_allowlist` (`Spotify.exe`, `Discord.exe`, `chrome.exe`). |
| `mcp-files.json` | `stdio` MCP profile (`@modelcontextprotocol/server-filesystem`) scoped strictly to your resolved `Desktop` and `Documents` folders. |
| `mcp-web.json` | `stdio` MCP profile (`mcp-server-fetch` via `uvx --python 3.12`) for webpage fetching/summarization. |
| `wakeword.json` | Local `openWakeWord` (ONNX) settings. Defaults to `"enabled": false`, `"model": "hey_jarvis"`, `"threshold": 0.5`, `"cooldown_ms": 2000`, `"custom_model_path": null`. |
| `tts.json` | Local `kokoro-onnx` TTS settings. Defaults to `"enabled": true`, `"voice": "af_heart"`, `"speed": 1.0`, `"max_chars": 450`, `"speak_local_actions": false`. |

Optional environment variable: set `BECK_WHISPER_MODEL=small.en` (defaults to `base.en`) if you want a larger local Whisper model.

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
  "speak_local_actions": false
}
```

`uv` automatically manages the isolated Python 3.12 dependencies (`kokoro-onnx`, `sounddevice`, `numpy`) on first launch—no global Python installs are needed. While Beck is speaking, wake-word detection stays paused until playback finishes or is interrupted with **`Escape`** / **`Alt+Space`**.

## Optional Read-Only Allow-Rules for `agy`

Beck never reads or modifies `~/.gemini`. If you want `agy` to auto-approve read-only MCP tools without prompting, you can manually add narrow allow-rules to `%USERPROFILE%\.gemini\antigravity-cli\settings.json`:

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

## System Tray Controls

Right-click the **Beck** tray icon:

- **Toggle Beck** — start listening or dismiss the floating pill (same as left-clicking the tray icon)
- **Open Shortcuts** — opens `%APPDATA%\com.devtamem.beck\shortcuts.json`
- **Open Config Folder** — opens `%APPDATA%\com.devtamem.beck`
- **Wake Word** — toggles local `openWakeWord` detection on/off and persists `wakeword.json`
- **Voice Replies** — toggles local `kokoro-onnx` TTS voice replies on/off and persists `tts.json`
- **Launch at Startup** — toggles Windows startup via `tauri-plugin-autostart`
- **Quit** — cleanly terminates the Whisper worker, wake-word worker, TTS worker, and any active `agy` child process tree before exiting

## Roadmap

- Custom `"Hey Beck"` `.onnx` wake-word model
- Private-IP / loopback blocking on `mcp-server-fetch`
- Signed Windows installer packaging

## License

MIT — see [LICENSE](./LICENSE).
