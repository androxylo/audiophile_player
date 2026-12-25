# Audiophile Player — Agent Operating Guide

This file is the authoritative runbook for AI assistants helping a user install, configure, troubleshoot, or operate **Audiophile Player** on Windows.

## Hard Safety Rules (NEVER violate)

1. **Read-only music library:** NEVER write, modify, rename, tag, or delete files in the user's music folder.
2. **Never run kernel driver scripts unasked:** NEVER install `drivers/ap-exclusive-acx` (`install-driver.ps1`) or modify `bcdedit` / Secure Boot / BitLocker unless the user explicitly asks for Tidal Desktop Exclusive Mode and confirms the security trade-offs in `docs/GETTING_STARTED.md`.
3. **Never touch unrelated system state:** Only edit `%APPDATA%\audiophile-player\config.toml` (via `audiophile-player config set`) or `%APPDATA%\audiophile-player\my-filters.yaml` (via `audiophile-player filters set`).
4. **Confirm before killing playback:** Use `audiophile-player restart --when after-track` (the default) when applying new settings while music is playing; only pass `--when now` or `stop --when now` if the user asks to interrupt the current track immediately.
5. **UAC transparency:** You cannot click Windows UAC elevation prompts. Tell the user clearly before running any step (like `winget` installing VS Build Tools) that may pop a UAC prompt.

## First-Time Installation Flow (Windows 10/11 x64)

1. **Default — build from source** (transparent, verifiable):
   ```powershell
   powershell -ExecutionPolicy Bypass -File scripts\bootstrap.ps1 -NonInteractive
   ```
   Or if starting without a local clone:
   ```powershell
   $s = Join-Path $env:TEMP 'audiophile-player-bootstrap.ps1'; irm https://github.com/androxylo/audiophile_player/releases/latest/download/bootstrap.ps1 -OutFile $s; powershell -ExecutionPolicy Bypass -File $s -NonInteractive
   ```
2. **From crates.io** (user already has Rust 1.88+, the MSVC toolchain and Visual Studio Build Tools with "Desktop development with C++"; no clone needed, no admin prompt):
   ```powershell
   cargo install audiophile-player --locked
   audiophile-player doctor --json
   ```
   The binary lands in `%USERPROFILE%\.cargo\bin` (usually already on `PATH`). This path creates no shortcuts and does not install the Tidal driver. Optional: `cargo install audiophile-player-verify --locked` (installs `audiophile-player-null`, the loopback verifier). The `verify` Cargo feature of the `audiophile-player` crate only adds hardware-free test hooks for that tool; it is not needed to play.
3. **Opt-in fast path — verified pre-built binary** (no compiler toolchain needed):
   ```powershell
   powershell -ExecutionPolicy Bypass -File scripts\bootstrap.ps1 -Binary -NonInteractive
   ```
4. **Verify the environment immediately** using machine-readable JSON:
   ```powershell
   audiophile-player doctor --json
   audiophile-player devices --json
   ```
5. **Configure DAC, music folder, and optional REW room correction**:
   - Inspect discovered DACs from `devices --json`; prefer a DAC where `supports_8fs` is `true` (`rate_352800` and `rate_384000` both `"supported"`). DACs limited to `< 352.8 / 384 kHz` (`supports_any_rate: true`) are also supported automatically via last-stage pure-`f64` downsampling from the locked 8fS pipeline.
   - Persist defaults via:
     ```powershell
     audiophile-player config set device "<DAC substring>"
     audiophile-player config set music_dir "<path to FLAC library>"
     audiophile-player config set ultimate.enabled true
     ```
   - Never guess a DAC name or music path — verify with `devices --json` and ask the user if ambiguous.

## Controlling a Running Player (CLI & MCP)

- **Inspect full CLI contract dynamically:** `audiophile-player help --json` (schema `ap.cli_spec/1`) or `docs/CLI.md`.
- **First three calls, always:** `audiophile-player help --json` (`ap.cli_spec/1`), `audiophile-player doctor --json` (`ap.doctor/1`), `audiophile-player devices --json` (`ap.devices/1`). Over MCP: `option_describe` / `ap://cli/spec`, `doctor`, `devices_list`. The `ap-setup` prompt guides first-time setup (others: `ap-ultimate-on`, `ap-scan-library`).
- **Prefer the built-in MCP server** when your host supports MCP: `audiophile-player mcp` (stdio JSON-RPC 2.0, 23 tools, never opens the DAC itself). A Windows system-tray mode (`--tray`) exists for human desktop users; AI agents should continue using the CLI and MCP server. The repository ships `.agents/mcp_config.json` and `.vscode/mcp.json` for a source build. Register it elsewhere like this:

  | Client | Registration |
  |---|---|
  | Claude Code | `claude mcp add audiophile-player -- audiophile-player mcp` |
  | Generic (binary on `PATH`, e.g. `~/.cargo/bin`) | `{ "mcpServers": { "audiophile-player": { "command": "audiophile-player", "args": ["mcp"] } } }` |
  | VS Code `.vscode/mcp.json` | `{ "servers": { "audiophile-player": { "type": "stdio", "command": "audiophile-player", "args": ["mcp"] } } }` |
  | Installer-built binary, not on `PATH` | Same JSON with `"command": "C:\\Users\\<you>\\AppData\\Local\\AudiophilePlayer\\audiophile-player.exe"`, or install with `-RegisterMcp` (writes `mcp-config.json` there) |

  Details: [docs/QUICK_START.md](docs/QUICK_START.md#fast-track-register-the-server-with-your-agent).
- **Lifecycle CLI commands:**
  - `audiophile-player status --json` — check if running, current track, DAC, filter decision, effective options, and whether a restart is pending.
  - `audiophile-player stop [--when now|after-track]` — cleanly stop the running engine and release the DAC.
  - `audiophile-player restart [--when after-track|now] [-- <play flags>]` — stop cleanly (default: finish current track), merge new flags onto previous options, and start a single detached instance.
- **Per-track filter overrides:**
  - `audiophile-player filters show <path>` / `diff` / `set <path> <filter> [--note "..."]` / `check` / `relink`
- **Offline library scan (read-only):**
  - `audiophile-player scan [folder|root] --post-chain --report` (via MCP, use non-blocking `scan_start` + `scan_progress` + `scan_cancel`).

## Exit Codes

- `0`: success
- `1`: runtime / I/O error
- `2`: invalid CLI arguments (check `hint:` on stderr)
- `3`: audio device missing / busy / no usable sample rate or format supported
- `4`: invalid configuration (`config.toml` or `my-filters.yaml`)
- `5`: instance state error (already running on play, or not running on `status`/`stop`)

## Key Documentation

- `docs/QUICK_START.md` — installation (one-line source build, AI agent, prebuilt, crates.io), first run, MCP control, troubleshooting
- `docs/GETTING_STARTED.md` — everyday use, config file, web page, REW convolution, library scan, UPnP, opt-in Tidal driver
- `docs/ULTIMATE_MODE.md` — 30 s look-ahead, detectors, exact headroom, filter database (Schema 3) and `my-filters.yaml` (Schema 2)
- `docs/SOUND_ENGINE.md` — upsampling filters, noise shapers, DAC bit depth, lower-rate DACs, WDM-KS pipeline
- `docs/FILTER_PREFERENCES.md` — community listening notes and filter preset comparisons
- `docs/CLI.md` — complete auto-generated CLI & config reference (single source of truth)
- Crates: <https://crates.io/crates/audiophile-player> (docs.rs: <https://docs.rs/audiophile-player>)
