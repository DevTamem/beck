# Contributing to Beck

Thanks for helping improve Beck!

## Branching & Pull Requests

1. Always branch off an up-to-date `main` using a descriptive prefix:
   - `feat/<short-name>` for features
   - `fix/<short-name>` for bug fixes
   - `refactor/<short-name>` or `chore/<short-name>` for maintenance
2. Keep commits focused and avoid committing runtime config files (`shortcuts.json`, `mcp*.json`, `wakeword.json`), `.env*`, or model binaries (`*.onnx`).

## Required Build Checks

Before opening a PR, verify all checks pass cleanly on Windows:

```powershell
npm run build
cargo build --manifest-path src-tauri/Cargo.toml
cargo test --manifest-path src-tauri/Cargo.toml
```

## Core Security & Design Rules

PRs must preserve these invariants:

- **Never widen `src-tauri/capabilities/default.json`** or add wildcard capability scopes.
- **Never pass raw voice transcripts or user queries into a shell string** (`cmd /C`, PowerShell, VBScript). Use `Command::arg` and native Win32 APIs.
- **Never read or modify `~/.gemini`**. Keep Beck's configs isolated in `%APPDATA%\com.devtamem.beck`.
- **Keep `mcp-files.json` and `mcp-web.json` strictly separate** (`stdio` transport only) and never attach both `filesystem` and `fetch` to the same `agy` invocation.
- **Never log raw transcripts** or write continuous wake-word audio to disk.
- **Never use `dangerouslySetInnerHTML` or `rehype-raw`** when rendering `agy` output.
- **Keep the pill non-focusable** (`focusable: false`, `WS_EX_NOACTIVATE`, no `window.set_focus()` calls, no synchronous `UpdateWindow`).
