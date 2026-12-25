# audiophile-player

[![crates.io](https://img.shields.io/crates/v/audiophile-player.svg)](https://crates.io/crates/audiophile-player)

A free, headless upsampling player for Windows. Every track is processed in 64-bit float at 8fS (352.8 / 384 kHz) with long filters, optional REW room correction and a single noise-shaped quantizer, then sent to your DAC in WASAPI Exclusive mode (or opt-in WDM-KS). It has no GUI and no volume knob, and the Windows mixer is never in the path. Installing this crate gives you the `audiophile-player` binary.

## Killer features

- Pure `f64` 8fS pipeline with a single quantizer; filters designed in double-double precision.
- Four clean-room noise shapers up to order 15.
- REW room convolution up to 4M taps after upsampling (UPOLS).
- Ultimate Mode: per-track filter selection, 30 s look-ahead, exact known-peak headroom.
- Zero-mixer output: WASAPI Exclusive (default), push fallback, direct WDM-KS WaveRT.
- Built-in UPnP AV renderer with gapless playback and GENA events.
- Stdio MCP server (25 tools) that never opens the DAC itself, with a safety allowlist and audit log.
- Introspectable CLI with stable exit codes.
- Opt-in Tidal Exclusive capture via a Rust ACX virtual driver (separate install).
- Independent loopback null-test suite: [`audiophile-player-verify`](https://crates.io/crates/audiophile-player-verify).

## Requirements

- Windows 10/11 x64 and a USB DAC. This is the only supported runtime: the code compiles on macOS, but `doctor` reports the OS as unsupported.
- Rust 1.88 or newer with the MSVC toolchain, and Visual Studio Build Tools with "Desktop development with C++".
- FLAC files in a folder.

## Install

```powershell
cargo install audiophile-player --locked
audiophile-player doctor
```

This puts `audiophile-player.exe` in `%USERPROFILE%\.cargo\bin`. It does not create shortcuts or install the Tidal driver; for those, use the [installer](https://github.com/androxylo/audiophile_player/blob/main/docs/QUICK_START.md). The optional `verify` Cargo feature (`--features verify`) only adds hardware-free test hooks used by the verification tools. You do not need it to play.

## Configure

The config file is `%APPDATA%\audiophile-player\config.toml`. A file named `audiophile-player.toml` in the folder you start from takes priority, and so does `--config <file>`. Command-line options override the file. Minimal config:

```toml
[player]
device = 'Gungnir 2'      # any unique part of the DAC name
music_dir = 'D:\Music'
```

Or from the command line (comments are kept, a `.bak` is saved):

```powershell
audiophile-player config set device "Gungnir 2"
audiophile-player config set music_dir "D:\Music"
```

Full template: [audiophile-player.example.toml](https://github.com/androxylo/audiophile_player/blob/main/audiophile-player.example.toml).

## First play

```powershell
audiophile-player devices          # list DACs and the rates they accept
audiophile-player                  # play random FLACs; prints the web page URL
audiophile-player --ultimate       # per-track filter choice with 30 s look-ahead
audiophile-player --output wdm-ks  # direct WDM-KS instead of WASAPI Exclusive (--kernel is an alias)
audiophile-player status           # what is playing, web UI URL
audiophile-player stop             # stop and release the DAC
```

Other subcommands: `scan` (read-only library analysis), `filters`, `config`, `restart`, `doctor`, `help`, `mcp`. Reference: [docs/CLI.md](https://github.com/androxylo/audiophile_player/blob/main/docs/CLI.md).

## UPnP renderer

The player announces itself on the LAN as "Audiophile Player" at start-up. Pick it in foobar2000, BubbleUPnP or any UPnP controller. Rename it with `--upnp-name "Living room"`, or disable it with `--no-upnp`.

## Room correction

Export a stereo REW filter as WAV at 352,800 Hz and 384,000 Hz, then point the player at them:

```powershell
audiophile-player config set convolution.dir "D:\REW"
audiophile-player restart
```

[roomfir](https://github.com/androxylo/roomfir) can create such filters from measurements: `cargo install roomfir --locked`.

## AI agent fast track

Make these calls first: `audiophile-player help --json`, `audiophile-player doctor --json`, `audiophile-player devices --json`. Over MCP, the `ap-setup` prompt guides first-time setup.

```powershell
claude mcp add audiophile-player -- audiophile-player mcp
```

Generic MCP client (`~/.cargo/bin` on `PATH`):

```json
{ "mcpServers": { "audiophile-player": { "command": "audiophile-player", "args": ["mcp"] } } }
```

VS Code, `.vscode/mcp.json`:

```json
{ "servers": { "audiophile-player": { "type": "stdio", "command": "audiophile-player", "args": ["mcp"] } } }
```

Agent runbook and safety rules: [AGENTS.md](https://github.com/androxylo/audiophile_player/blob/main/AGENTS.md).

## Machine interfaces

- `audiophile-player help --json` (`ap.cli_spec/1`), `doctor --json` (`ap.doctor/1`), `devices --json` (`ap.devices/1`).
- `audiophile-player mcp`: stdio JSON-RPC 2.0 MCP server; the docs are also served as resources `ap://docs/*`.
- Exit codes: `0` ok, `1` runtime error, `2` bad arguments, `3` DAC problem, `4` config error, `5` instance state error.

## Verification

`cargo install audiophile-player-verify --locked` installs `audiophile-player-null`, an independent loopback null-test and harshness/noise-transfer tool for checking the player's output.

## Links

- [Documentation and source](https://github.com/androxylo/audiophile_player#readme)
- [Quick Start](https://github.com/androxylo/audiophile_player/blob/main/docs/QUICK_START.md) · [Getting Started](https://github.com/androxylo/audiophile_player/blob/main/docs/GETTING_STARTED.md) · [Ultimate Mode](https://github.com/androxylo/audiophile_player/blob/main/docs/ULTIMATE_MODE.md) · [Sound Engine](https://github.com/androxylo/audiophile_player/blob/main/docs/SOUND_ENGINE.md)
- Forum: [Super Best Audio Friends](https://www.superbestaudiofriends.org/index.php?threads/opensource-audiophile-player.15837/)

## License

GPL-3.0-or-later. See [LICENSE](https://github.com/androxylo/audiophile_player/blob/main/LICENSE).
