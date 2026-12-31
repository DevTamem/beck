## Summary
- What changed and why:

## Verification
- [ ] `npm run build` passes cleanly
- [ ] `cargo check --manifest-path src-tauri/Cargo.toml` passes cleanly (0 warnings)
- [ ] `cargo test --manifest-path src-tauri/Cargo.toml` passes cleanly
- [ ] `python -m py_compile` passes for any modified `scripts/*.py` files

## Security & Hygiene Checklist
- [ ] `src-tauri/capabilities/default.json` was not widened (no wildcard scopes)
- [ ] No raw transcripts or user queries are passed to a shell string
- [ ] `~/.gemini` is not read or modified
- [ ] `filesystem` and `fetch` MCP profiles remain strictly isolated (`stdio` only)
- [ ] No `dangerouslySetInnerHTML` / `rehype-raw` added
- [ ] No runtime configs (`shortcuts.json`, `macros.json`, `mcp*.json`, `wakeword.json`, `tts.json`, `history.json`), personal paths, secrets, or model binaries staged
