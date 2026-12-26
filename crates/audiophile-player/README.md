# audiophile-player

[![crates.io](https://img.shields.io/crates/v/audiophile-player.svg)](https://crates.io/crates/audiophile-player)

A free, headless upsampling player for Windows. Every track is processed in 64-bit float at 8fS (352.8 / 384 kHz) with long filters, optional stereo room convolution and a single noise-shaped quantizer, then sent to your DAC in WASAPI Exclusive mode (or opt-in WDM-KS). It has no volume knob, and the Windows mixer is never in the path. Installing this crate gives you the `audiophile-player` binary.

## Killer features

- Pure `f64` 8fS pipeline with a single quantizer; filters designed in double-double precision.
- Four clean-room noise shapers up to order 15.
- Stereo room convolution up to 4M taps after upsampling (UPOLS).
- Ultimate Mode: per-track filter selection, 30 s look-ahead, exact known-peak headroom.
- Zero-mixer output: WASAPI Exclusive (default), push fallback, direct WDM-KS WaveRT.
- Built-in UPnP AV renderer with gapless playback and GENA events.
- Stdio MCP server (25 tools) that never opens the DAC itself, with a safety allowlist and audit log.
- Introspectable CLI with stable exit codes.
- Opt-in exclusive capture of a desktop streaming app (e.g. TIDAL) via a separate Rust ACX virtual driver.
- Independent loopback null-test suite: [`audiophile-player-verify`](https://crates.io/crates/audiophile-player-verify).

## Requirements

- Windows 10 (22H2) or Windows 11, 64-bit (x64), and a USB DAC for playback. Offline commands (`scan`, `filters`, `doctor`, `licenses`, `help`, `mcp`) also compile and run on macOS and Linux.
- Rust 1.88 or newer with the MSVC toolchain, and Visual Studio Build Tools with "Desktop development with C++".
- FLAC files in a folder.

## Install

```powershell
cargo binstall audiophile-player          # prebuilt win-x64 (or cargo install audiophile-player --locked)
audiophile-player doctor
```

For Start Menu shortcut and Private-only firewall rule on a standalone binary, run `audiophile-player setup`. See full install options in [README.md#install](https://github.com/androxylo/audiophile_player#install).

## Configure

The config file is `%APPDATA%\audiophile-player\config.toml`. A file named `audiophile-player.toml` next to `audiophile-player.exe` takes priority, and so does `--config <file>`. Command-line options override the file. Minimal config:

```toml
[player]
device = 'USB DAC'        # any unique part of the DAC name
music_dir = 'D:\Music'
```

Or from the command line (comments are kept, a `.bak` is saved):

```powershell
audiophile-player config set device "USB DAC"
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

Other subcommands: `scan` (read-only library analysis), `filters`, `config`, `restart`, `open`, `update`, `setup`, `uninstall`, `licenses`, `doctor`, `help`, `mcp`. Reference: [docs/CLI.md](https://github.com/androxylo/audiophile_player/blob/main/docs/CLI.md).

## UPnP renderer

The player announces itself on the LAN as "Audiophile Player" at start-up. Pick it in foobar2000, BubbleUPnP or any UPnP controller. Rename it with `--upnp-name "Living room"`, or disable it with `--no-upnp`.

## Room correction

Export a stereo FIR filter (e.g. from Room EQ Wizard or roomfir) as WAV at 352,800 Hz and 384,000 Hz, then point the player at them:

```powershell
audiophile-player config set convolution.dir "D:\RoomFilters"
audiophile-player restart
```

[roomfir](https://github.com/androxylo/roomfir) can create such filters from measurements: `cargo install roomfir --locked`.

## AI agent fast track

Make these calls first: `audiophile-player help --json`, `audiophile-player doctor --json`, `audiophile-player devices --json`. Over MCP, the `ap-setup` prompt guides first-time setup.

```powershell
claude mcp add audiophile-player -- "C:\Users\you\.cargo\bin\audiophile-player.exe" mcp
```

Generic MCP client (use the full path so GUI clients without your shell `PATH` find it):

```json
{ "mcpServers": { "audiophile-player": { "command": "C:\\Users\\you\\.cargo\\bin\\audiophile-player.exe", "args": ["mcp"] } } }
```

VS Code, `.vscode/mcp.json`:

```json
{ "servers": { "audiophile-player": { "type": "stdio", "command": "C:\\Users\\you\\.cargo\\bin\\audiophile-player.exe", "args": ["mcp"] } } }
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

## Trademarks

Third-party names are trademarks of their owners, used only to describe compatibility; not affiliated or endorsed.

## License

GPL-3.0-or-later. See [LICENSE](https://github.com/androxylo/audiophile_player/blob/main/LICENSE).
