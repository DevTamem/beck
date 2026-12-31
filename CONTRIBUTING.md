# Contributing to Beck

Thanks for helping improve Beck!

## Prerequisites

- Windows 11 with WebView2 Runtime, Rust (`rustup` + MSVC build tools), Node.js (LTS), and `uv`
- **Antigravity CLI (`agy`)** installed on `PATH` and signed in with your own account if testing non-local AI fallback queries (local commands, timers, and macros work without `agy`)

## Branching & Pull Requests

1. Branch off an up-to-date `main` (or `dev` when working on staged release changes) using a descriptive prefix:
   - `feat/<short-name>` for features
   - `fix/<short-name>` for bug fixes
   - `refactor/<short-name>` or `chore/<short-name>` for maintenance
2. Keep commits focused and avoid committing runtime config files (`shortcuts.json`, `macros.json`, `mcp*.json`, `wakeword.json`, `tts.json`, `history.json`), `.env*`, or model binaries (`*.onnx`, `*.bin`).

## Required Build Checks

Before opening a PR, verify all checks pass cleanly on Windows:

```powershell
npm run build
cargo check --manifest-path src-tauri/Cargo.toml --all-targets
cargo test --manifest-path src-tauri/Cargo.toml
```

If you modified any Python worker under `scripts/`, also check syntax:

```powershell
python -m py_compile scripts/transcribe.py scripts/tts.py scripts/wake_word.py
```

## Core Security & Design Rules

PRs must preserve these invariants:

- **Never widen `src-tauri/capabilities/default.json`** or add wildcard capability scopes.
- **Never pass raw voice transcripts or user queries into a shell string** (`cmd /C`, PowerShell, VBScript). Use `Command::arg` and native Win32 APIs.
- **Never read or modify `~/.gemini`**. Keep Beck's configs isolated in `%APPDATA%\com.devtamem.beck`.
- **Keep `mcp-files.json` and `mcp-web.json` strictly separate** (`stdio` transport only) and never attach both `filesystem` and `fetch` to the same Antigravity CLI (`agy`) invocation.
- **Never log raw transcripts** or write continuous wake-word audio to disk.
- **Never use `dangerouslySetInnerHTML` or `rehype-raw`** when rendering Antigravity CLI (`agy`) output.
- **Keep the main pill non-focusable** (`focusable: false`, `WS_EX_NOACTIVATE`, `SWP_NOACTIVATE` for bounds updates, no `window.set_focus()` calls, no synchronous `UpdateWindow`). Secondary tray windows (`history`, `settings`) are focusable and must share `main`'s exact `additionalBrowserArgs` in `src-tauri/tauri.conf.json` so WebView2 shares one environment cleanly on Windows.
