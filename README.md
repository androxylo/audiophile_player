# Audiophile Player

**Home** · [Quick Start](docs/QUICK_START.md) · [Getting Started](docs/GETTING_STARTED.md) · [Ultimate Mode](docs/ULTIMATE_MODE.md) · [Sound Engine](docs/SOUND_ENGINE.md) · [CLI](docs/CLI.md) · [What's new](docs/WHATS_NEW.md)

[![crates.io](https://img.shields.io/crates/v/audiophile-player.svg)](https://crates.io/crates/audiophile-player) ![License](https://img.shields.io/badge/license-GPL--3.0--or--later-555) ![Platform](https://img.shields.io/badge/platform-Windows%2010%2F11%20x64-1f6feb)

**Plays your FLAC library through your USB DAC, bit-perfect.** Control it from your browser on the same PC (system tray + local Web UI with full Settings) or from your phone's UPnP app. Every track is processed in 64-bit float at 8fS (352.8 / 384 kHz) with long filters, optional REW room correction, and a single noise-shaped quantizer, then sent to your DAC in WASAPI Exclusive mode (or opt-in WDM-KS Kernel Streaming).

There is no volume knob (use your DAC or amplifier), no EQ beyond your REW filter, and the Windows mixer is never in the path.

**Who it's for:** music lovers who want a free, set-and-forget bit-perfect player on Windows, and enthusiasts who think in terms of poly-sinc, apodizing, and noise shapers (HQPlayer users will feel at home). You don't need to be a programmer.

> [!TIP]
> Audiophile Player is free and open source. If you like it, you can support development at [github.com/sponsors/androxylo](https://github.com/sponsors/androxylo).

## Killer features

- Pure `f64` 8fS pipeline with a single quantizer; filters are designed in double-double precision.
- Four clean-room noise shapers up to order 15.
- REW room convolution up to 4M taps, applied after upsampling (UPOLS).
- Ultimate Mode: per-track filter selection with a 30 s look-ahead and exact known-peak headroom (gated 8x true-peak scan).
- Zero-mixer output: event-driven WASAPI Exclusive, push fallback, or direct WDM-KS WaveRT.
- Built-in pure-Rust UPnP AV renderer with gapless playback and GENA events.
- Stdio MCP server (25 tools) that never opens the DAC itself, with a safety allowlist and an audit log.
- Machine-introspectable CLI (`help --json`, `doctor --json`) with stable exit codes.
- Opt-in Tidal Desktop Exclusive capture through a Rust ACX virtual driver.
- Independent loopback null-test verification suite (`audiophile-player-verify`).

## Get started

Windows 10/11 x64 and a USB DAC.

### Download for Windows

**[Download Audiophile Player Setup (Windows 10/11 x64)](https://github.com/androxylo/audiophile_player/releases/latest/download/audiophile-player-setup-win-x64.exe)** — installs to `Program Files`, adds a tray icon, Start Menu shortcut, and **Private-only** firewall rule, with automatic daily Minisign-verified updates. Never includes the opt-in kernel driver.

> Unsigned for now: if Windows SmartScreen says *"Windows protected your PC"*, verify the release checksum ([SECURITY.md](SECURITY.md)) and click **More info → Run anyway**. On clean Windows 11 22H2+ PCs with **Smart App Control** enabled, unsigned installers may be blocked without a Run-anyway button — use the source build below instead.

Companion tools (same author):

| Tool | Direct download (Windows x64) | Package / Cargo |
|---|---|---|
| **Audiophile Player** | [audiophile-player-setup-win-x64.exe](https://github.com/androxylo/audiophile_player/releases/latest/download/audiophile-player-setup-win-x64.exe) | `winget install androxylo.AudiophilePlayer` · `scoop install audiophile-player` · `cargo binstall audiophile-player` *(once submitted)* |
| **RoomFIR** *(room correction & crossover CLI)* | [roomfir-win-x64.zip](https://github.com/androxylo/roomfir/releases/latest/download/roomfir-win-x64.zip) | `cargo binstall roomfir` · `cargo install roomfir --locked` |
| **MQA Detector** *(read-only FLAC quality scanner)* | [mqa-detector-win-x64.zip](https://github.com/androxylo/mqa_detector/releases/latest/download/mqa-detector-win-x64.zip) | `cargo binstall mqa-detector` · `cargo install mqa-detector --locked` |

<details>
<summary><b>Advanced / no-Setup / source build (supported permanently)</b></summary>

| Way in | You do | Good for |
|---|---|---|
| **Build from source** | Paste the PowerShell line below, approve the admin prompt(s), wait 10–30 min | Transparent build on your PC from readable source (also works with Smart App Control ON) |
| **Portable / prebuilt zip** | Run the script with `-Binary`, or download [audiophile-player-win-x64.zip](https://github.com/androxylo/audiophile_player/releases/latest/download/audiophile-player-win-x64.zip) | No Setup exe, no compiler, no admin prompt |
| **Ask a free AI** | Install a free AI agent (Antigravity CLI or VS Code + Copilot Free), then type *"Install and set up https://github.com/androxylo/audiophile_player on this PC"* | People who'd rather ask than type; the AI can also control the player via MCP |
| **crates.io** | `cargo install audiophile-player --locked` | Rust 1.88+ with MSVC Build Tools ("Desktop development with C++") |

```powershell
$s = Join-Path $env:TEMP 'audiophile-player-bootstrap.ps1'; irm https://github.com/androxylo/audiophile_player/releases/latest/download/bootstrap.ps1 -OutFile $s; powershell -ExecutionPolicy Bypass -File $s
```

</details>

Then click **Audiophile Player** in the Start Menu (tray icon + browser Web UI with built-in Settings), or run `audiophile-player` if installed via Cargo. Details for every path: **[Quick Start](docs/QUICK_START.md)**. For AI agents (Claude Code, VS Code, any MCP client), see [Control it from an AI agent](docs/QUICK_START.md#fast-track-register-the-server-with-your-agent).

---

## The signal path

```mermaid
flowchart LR
    SRC["🎵 FLAC file, UPnP,<br/>or Tidal Exclusive<br/>44.1 … 384 kHz"]:::src
    UP["⬆️ Upsampling<br/>to 8fS<br/>Gaussian / sinc / apodizing<br/>up to 4M taps"]:::dsp
    DE["De-emphasis<br/>50/15 µs<br/><i>only when flagged</i>"]:::opt
    REW["🏠 REW room<br/>convolution<br/>up to 4M-tap IR"]:::dsp
    DS["⬇️ Downsampling<br/>to your DAC's rate<br/><i>only for DACs below 8fS</i>"]:::opt
    Q["🎚️ One quantizer<br/>TPDF + noise shaping<br/>16 / 18 / 20 / 24 bit"]:::q
    DAC["🔊 Your DAC<br/>WASAPI Exclusive (default)<br/>or WDM-KS (opt-in) · 44.1 … 384 kHz"]:::dac

    SRC --> UP --> DE --> REW --> DS --> Q --> DAC

    classDef src fill:#fff3bf,stroke:#f08c00,color:#000
    classDef dsp fill:#d0ebff,stroke:#1c7ed6,color:#000
    classDef opt fill:#f1f3f5,stroke:#868e96,color:#000,stroke-dasharray: 4 3
    classDef q fill:#e5dbff,stroke:#7048e8,color:#000
    classDef dac fill:#d3f9d8,stroke:#2f9e44,color:#000
```

- Everything between the source and the DAC runs in **f64**. The DAC sees exactly **one** rounding step in the whole chain: the final dithered, noise-shaped quantization.
- **Upsampling always comes before room correction**, so your REW filter works at the full 8fS rate and covers the whole spectrum.
- **On a 352.8 / 384 kHz DAC there is no downsampling at all.** On a slower DAC, the whole chain still runs at 8fS. Only the very last stage, right before the quantizer, converts down to the highest rate the DAC accepts. [How that works →](docs/SOUND_ENGINE.md#lower-rate-dacs-below-8fs)

---

## Two ways to play

| | Normal (default) | Ultimate (`--ultimate`) |
|---|---|---|
| Filter choice | By sample rate: long Gaussian for 1×, hi-res Gaussian for 2×–4× | Per recording: apodizing, steep sinc, extended-sharp, min/intermediate phase… |
| Detects fake hi-res, pre-ringing, loud & clipped masters | — | yes |
| Uses your per-album / per-track filter choices (`my-filters.yaml`) | — | yes |
| Headroom | −3 dB or 0 dB, from peak tags | One exact gain per track, measured after the full chain |
| Start-up | Instant | The first 30 s are rendered before the first sample plays |

**[How Ultimate Mode thinks →](docs/ULTIMATE_MODE.md)**

---

## Status and limits

- **Works today:** local FLAC (random or sequential, gapless); UPnP renderer; Tidal Desktop Exclusive via the opt-in ACX driver; normal and Ultimate modes; REW convolution; offline library scan; local web page; DACs from 44.1 to 384 kHz; diagnostics; AI control over stdio MCP.
- **Output:** WASAPI Exclusive (default), WASAPI Push fallback, opt-in WDM-KS WaveRT: `--output wasapi|wasapi-push|wdm-ks`. `--kernel` is an alias of `--output wdm-ks`.
- **Filter data:** the machine filter database is Schema 3; your own choices live in `my-filters.yaml` (Schema 2).
- **Planned:** per-channel delay. An HTTP transport for MCP is deferred until someone asks.
- **Not supported, by design:** Windows shared mode, volume control, DSP effects. Windows 10/11 x64 is the only supported runtime: the code compiles on macOS, but `doctor` reports the OS as unsupported.
- **Prebuilt binaries** come with some release tags only and can lag behind the source.
- **Reference DAC:** Schiit Gungnir 2 (Unison USB, NOS, 352.8 / 384 kHz). Lower-rate DACs hear the 8fS chain through one extra, very clean, conversion step.
- **Ultimate mode is CPU-hungry.** 4M-tap filters start slowly on a modest PC; a [library scan](docs/GETTING_STARTED.md#scan-your-library-optional) fixes that for later plays.

## Documentation

[Quick Start](docs/QUICK_START.md) (install, first run, AI/MCP, troubleshooting) · [Getting Started](docs/GETTING_STARTED.md) (config, REW, library scan, UPnP, Tidal) · [Ultimate Mode](docs/ULTIMATE_MODE.md) · [Sound Engine](docs/SOUND_ENGINE.md) · [Filter Preferences](docs/FILTER_PREFERENCES.md) · [CLI Reference](docs/CLI.md) (generated from the code) · [What's new](docs/WHATS_NEW.md) · [Security & Signing](SECURITY.md) · [Releasing](docs/RELEASING.md) · [AGENTS.md](AGENTS.md) (runbook for AI assistants) · [Productization](docs/PRODUCTIZATION.md) (HTTP API review, web UI roadmap, open questions)

## Community

Discussion threads for **Audiophile Player** and its companion room-correction tool **[roomfir](https://github.com/androxylo/roomfir)** (`cargo install roomfir`):

- **Super Best Audio Friends:** [Opensource Audiophile Player](https://www.superbestaudiofriends.org/index.php?threads/opensource-audiophile-player.15837/)
- **Head-Fi:** [Free Audiophile Player](https://www.head-fi.org/threads/free-audiophile-player-%E2%80%94-headless-windows-wdm-ks-player-pure-f64-8fs-up-to-4m-taps-upnp.982084/)

## License

Copyright (C) 2026 **androxylo**. Free software under the **GNU General Public License**, version 3 or (at your option) any later version ([`GPL-3.0-or-later`](LICENSE)), with **no warranty**; see the license for details.

The optional kernel driver (`drivers/ap-exclusive-acx`) includes a GPLv3 Section 7 additional permission for linking with Microsoft WDK/KMDF/ACX static libraries; see [`drivers/ap-exclusive-acx/NOTICE`](drivers/ap-exclusive-acx/NOTICE).

The repository contains no copyrighted music and no proprietary filter or noise-shaper coefficients. All upsampling filters and error-feedback noise shapers (`ns-gentle-2`, `ns-sharp-5`, `ns-wide-9`, `ns-smooth-15`) are independent clean-room designs.
