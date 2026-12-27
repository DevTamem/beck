# Security Policy

## Reporting a Vulnerability

Please **do not** open public GitHub issues for security vulnerabilities.

Instead, report vulnerabilities privately through GitHub's **Security** tab (**Security → Advisories → Report a vulnerability**) on this repository. Include reproduction steps, affected component(s), and potential impact.

## Defense-in-Depth Architecture

Beck is designed for local desktop execution with strict blast-radius limits:

- **Split MCP profiles (`mcp-files.json` vs `mcp-web.json`)**: `filesystem` and `fetch` are never attached to the same `agy` invocation. General queries run in an empty workspace with zero MCP servers attached.
- **Combo guard (`LOCAL:BLOCKED`)**: prompts that match both web-fetching and local-file intents are refused locally before `agy` is spawned, reducing cross-boundary prompt-injection risk (fetching untrusted web content and reading local files in one turn).
- **`stdio` transport only**: Beck validates MCP configs on load and rejects HTTP/URL transports, control characters, and forbidden filesystem roots (`C:\`, `%USERPROFILE%`, `.ssh`, `.gemini`).
- **No shell interpolation**: voice transcripts and search queries are never passed into `cmd /C` or shell strings. Child processes use `Command::arg` with separate arguments and `CREATE_NO_WINDOW`; URLs use RFC 3986 percent-encoding and Win32 `ShellExecuteW` with an explicit scheme allowlist (`https://`, `http://`, `spotify:`); process termination uses an explicit `kill_allowlist`.
- **Minimal Tauri capabilities**: `src-tauri/capabilities/default.json` declares only the exact permissions required (`core:default`, window show/hide/focus/drag, `opener:default`, and explicit `global-shortcut` register/unregister/is-registered permissions) with no wildcard scopes. Autostart and file/process actions stay strictly in Rust.
- **Safe Markdown rendering**: `agy` output is rendered via `react-markdown` with no `dangerouslySetInnerHTML` and no `rehype-raw`, so raw HTML from tool output or webpages is never executed. External links only open `http://` or `https://` via Tauri's opener.
- **Privacy-first defaults**: wake-word detection is disabled by default (`enabled: false`), continuous audio is never written to disk, temporary command WAV files are deleted immediately after transcription, and raw voice transcripts are not written to logs.
- **Config isolation**: Beck never reads or modifies `~/.gemini`.

## Known Limitations

- **Default `mcp-server-fetch` network reachability**: unless restricted with `--allowed-hosts` or firewall rules, `mcp-server-fetch` may be able to reach `localhost` or LAN IP addresses depending on its configuration.
- **Global `agy` `settings.json` scope**: any tool allow-rules a user adds manually to `%USERPROFILE%\.gemini\antigravity-cli\settings.json` apply globally to `agy` CLI sessions, not solely to Beck.
- **Single-user desktop assumption**: Beck assumes a trusted local Windows user session; anyone with physical access to the unlocked desktop can press `Alt+Space` or edit `%APPDATA%\com.devtamem.beck\*.json`.
