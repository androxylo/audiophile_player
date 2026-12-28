# Audiophile Player

**Home** · [Quick Start](docs/QUICK_START.md) · [Getting Started](docs/GETTING_STARTED.md) · [Ultimate Mode](docs/ULTIMATE_MODE.md) · [Sound Engine](docs/SOUND_ENGINE.md) · [CLI](docs/CLI.md) · [What's new](docs/WHATS_NEW.md)

[![crates.io](https://img.shields.io/crates/v/audiophile-player.svg)](https://crates.io/crates/audiophile-player) ![License](https://img.shields.io/badge/license-GPL--3.0--or--later-555) ![Platform](https://img.shields.io/badge/platform-Windows%2010%2022H2%20%2F%2011%20x64-1f6feb)

**Bit-perfect FLAC player for Windows with pure 64-bit float 8fS (352.8 / 384 kHz) upsampling, long polyphase FIR filters, optional stereo room convolution, and a single noise-shaped quantizer.** Sits in the system tray with a strictly local browser Web UI (`127.0.0.1` only) and a Private-network UPnP AV renderer for phone apps such as BubbleUPnP.

There is no digital volume control (use your DAC or amplifier), no EQ beyond your supplied convolution IR, and the Windows mixer is never in the path.

![Audiophile Player Web UI — Now Playing with exact upsampler, noise shaper, and headroom math](docs/img/web-ui-now-playing.jpg)

## Install

Requires **Windows 10 (22H2) or Windows 11, 64-bit (x64)** and a USB DAC.

**[⬇ Download Audiophile Player Setup (win-x64)](https://github.com/androxylo/audiophile_player/releases/latest/download/audiophile-player-setup-win-x64.exe)** — adds a Start-menu entry and tray icon, configures a **Private-only** Windows Firewall rule, puts `audiophile-player` optionally on `PATH`, and performs daily Minisign-verified update checks. Never bundles the opt-in kernel driver.

Prefer no installer? Download the **[portable zip](https://github.com/androxylo/audiophile_player/releases/latest/download/audiophile-player-win-x64.zip)**, unzip to a writable folder, and run `audiophile-player.exe`. See [Running without the installer](#running-without-the-installer).

> Release binaries are **not Authenticode-signed**. See [Windows warnings (unsigned app)](#windows-warnings-unsigned-app) and [Verifying downloads](#verifying-downloads).

<details><summary><b>Package managers and building from source</b></summary>

| Channel | Command | Status |
|---|---|---|
| One-line install (prebuilt, per-user, no admin) | `irm https://github.com/androxylo/audiophile_player/releases/latest/download/bootstrap.ps1 \| iex` | Available |
| Build from source instead | `& ([scriptblock]::Create((irm https://github.com/androxylo/audiophile_player/releases/latest/download/bootstrap.ps1))) -Source` | Available |
| `cargo-binstall` (prebuilt, win-x64) | `cargo binstall audiophile-player` | Available |
| crates.io (build from source) | `cargo install audiophile-player --locked` (Rust 1.88+, MSVC Build Tools) | Available |
| winget | `winget install --id androxylo.AudiophilePlayer -e` | Coming soon |
| Scoop | `scoop bucket add androxylo https://github.com/androxylo/scoop-bucket`<br>`scoop install androxylo/audiophile-player` | Available |
| Microsoft Store | `winget install 9PHQJ6KJL52F -s msstore` | Coming soon |

> **What the one-liner runs.** `irm … | iex` executes the `bootstrap.ps1` attached to the latest GitHub Release over HTTPS. That file is built by CI, never hand-edited after publishing, listed in the Minisign-signed `SHA256SUMS`, and covered by a GitHub build-provenance attestation. It installs to `%LOCALAPPDATA%\AudiophilePlayer` without admin rights, verifies the zip's SHA-256 before extracting (plus its Minisign 2.x signature if `minisign` 2.x is installed), and apart from a Start Menu shortcut only touches system state if you pass `-Firewall`. The SHA-256 file comes from the same release, so it proves integrity, not authorship—pass `-RequireSignature` or `-RequireAttestation` for authenticity. To read it first:
> `irm https://github.com/androxylo/audiophile_player/releases/latest/download/bootstrap.ps1 -OutFile bootstrap.ps1; notepad bootstrap.ps1; gh attestation verify bootstrap.ps1 -R androxylo/audiophile_player; powershell -ExecutionPolicy Bypass -File .\bootstrap.ps1`

All installation paths and trade-offs: [Quick Start](docs/QUICK_START.md).
</details>

**After installing:** open **Audiophile Player** from the Start Menu. The tray icon appears, the local Web UI opens, and you can select your music folder and USB DAC under **Settings**.

> [!TIP]
> Audiophile Player is free and open source. If you find it useful, you can support development at [github.com/sponsors/androxylo](https://github.com/sponsors/androxylo).

## For enthusiasts

- Pure `f64` 8fS pipeline with a single quantizer; filters are designed in double-double precision.
- Four clean-room error-feedback noise shapers up to order 15 (`ns-gentle-2`, `ns-sharp-5`, `ns-wide-9`, `ns-smooth-15`), evaluated from 384 kHz Levinson–Durbin AR design tables.
- Stereo room convolution up to 4M taps/ch via partitioned FFT (UPOLS), applied strictly after upsampling.
- Ultimate Mode: 30 s look-ahead per-track filter selection (`H`/`A`/`L`/`B` detectors + `tp8x-64` true peak) and exact post-chain whole-track headroom (`G = G_up + S <= 0 dB`).
- Zero-mixer output: event-driven WASAPI Exclusive (default), push fallback, or opt-in direct WDM-KS WaveRT (`--output wdm-ks` / `--kernel`).
- Built-in pure-Rust UPnP AV renderer with gapless playback and GENA eventing (remote sources only; SSRF-blocked against local host IPs).
- Stdio MCP server (25 tools) that never opens the DAC itself, with a safety allowlist and audit log.
- Machine-introspectable CLI (`help --json`, `doctor --json`, `setup`, `uninstall`, `licenses`) with stable exit codes.
- Opt-in exclusive capture of a desktop streaming app (for example the TIDAL desktop app) via a separate Rust ACX virtual driver.
- Independent loopback null-test verification suite (`audiophile-player-verify`).

---

## The signal path

```mermaid
flowchart LR
    SRC["🎵 FLAC file, UPnP,<br/>or exclusive capture<br/>44.1 … 384 kHz"]:::src
    UP["⬆️ Upsampling<br/>to 8fS (f64)<br/>Gaussian / sinc / apodizing<br/>up to 4M taps"]:::dsp
    DE["De-emphasis<br/>50/15 µs<br/><i>only when flagged</i>"]:::opt
    RC["🏠 Room correction<br/>convolution<br/>up to 4M-tap IR"]:::dsp
    DS["⬇️ Downsampling<br/>to your DAC's rate<br/><i>only for DACs below 8fS</i>"]:::opt
    Q["🎚️ One quantizer<br/>TPDF + noise shaping<br/>16 / 18 / 20 / 24 bit"]:::q
    DAC["🔊 Your DAC<br/>WASAPI Exclusive (default)<br/>or WDM-KS (opt-in) · 44.1 … 384 kHz"]:::dac

    SRC --> UP --> DE --> RC --> DS --> Q --> DAC

    classDef src fill:#fff3bf,stroke:#f08c00,color:#000
    classDef dsp fill:#d0ebff,stroke:#1c7ed6,color:#000
    classDef opt fill:#f1f3f5,stroke:#868e96,color:#000,stroke-dasharray: 4 3
    classDef q fill:#e5dbff,stroke:#7048e8,color:#000
    classDef dac fill:#d3f9d8,stroke:#2f9e44,color:#000
```

- Everything between decode and quantization runs in **IEEE 754 `f64`** — exactly **one** rounding step in the entire chain (the final dithered, noise-shaped quantizer).
- **Upsampling always precedes room correction**, so convolution runs at locked 8fS (352.8 / 384 kHz).
- **On a 352.8 / 384 kHz DAC there is no downsampling stage.** Lower-rate DACs still run the full DSP chain at 8fS, with one final linear-phase Kaiser downsampler immediately before quantization. [How that works →](docs/SOUND_ENGINE.md#lower-rate-dacs-below-8fs)

## Two ways to play

| | Normal (default) | Ultimate (`--ultimate`) |
|---|---|---|
| Filter choice | By sample rate: long Gaussian for 1×, hi-res Gaussian for 2×–4× | Per recording: apodizing, steep sinc, extended-sharp, min/intermediate phase… |
| Detects fake hi-res, pre-ringing, loud & clipped masters | — | yes |
| Uses your per-album / per-track filter choices (`my-filters.yaml`) | — | yes |
| Headroom | −3 dB or 0 dB, from peak tags | One exact gain per track, measured after the full chain |
| Start-up | Instant | First 30 s rendered before the first sample plays |

**[How Ultimate Mode thinks →](docs/ULTIMATE_MODE.md)**

---

## Running without the installer

`audiophile-player.exe` is self-contained: the Web UI, filters, MCP docs, and third-party crate license notices (`audiophile-player licenses`) are compiled in. Keep it in a writable folder (e.g. `%LOCALAPPDATA%\Programs\Audiophile Player\`) so in-app updates can swap it in place.

| What | Where |
|---|---|
| Settings | `%APPDATA%\audiophile-player\config.toml` (written on first save; `--config <file>` overrides) |
| Library analysis & filter choices | `%APPDATA%\audiophile-player\` (`trackdb\`, `filterdb\`, `my-filters.yaml`) |
| Logs, runtime state, setup record, updates | `%LOCALAPPDATA%\audiophile-player\` (`logs\player.log`, `run.json`, `setup.json`, `mcp-audit.log`, `updates\`) |
| Start with Windows | `HKCU\…\CurrentVersion\Run\AudiophilePlayer` |

> A file named `audiophile-player.toml` next to `audiophile-player.exe` overrides `%APPDATA%`. Run `audiophile-player doctor` to see which config file is active.

**Optional standalone setup:**
- `audiophile-player setup` — idempotent per-user setup: Start-menu shortcut, optional Start with Windows, and Private-only inbound Windows Firewall rule (elevates via UAC only for the firewall step).
- `audiophile-player doctor --fix` — applies fixable diagnostics (shortcut and firewall rule).
- `audiophile-player licenses` — displays all embedded third-party Rust crate license texts.
- AI agents (MCP): `claude mcp add audiophile-player -- "<full path>\audiophile-player.exe" mcp` (always use the full exe path in GUI clients).

## Uninstall

| Installed with | Remove the program | Optional user data |
|---|---|---|
| Setup | Settings → Apps → Audiophile Player → Uninstall (also removes shortcut, autostart, firewall rule, PATH entry) | `%APPDATA%\audiophile-player`, `%LOCALAPPDATA%\audiophile-player` |
| Portable / copied exe | `audiophile-player uninstall` (add `--purge` to delete user data too) | deleted by `--purge` |
| winget | `winget uninstall --id androxylo.AudiophilePlayer -e` | same two folders |
| Scoop | `scoop uninstall audiophile-player` (`pre_uninstall` stops the tray and clears autostart) | same two folders |
| cargo / binstall | `audiophile-player uninstall --keep-exe`, then `cargo uninstall audiophile-player` | same two folders |
| `bootstrap.ps1` | `bootstrap.ps1 -Uninstall` ([details](docs/QUICK_START.md#uninstalling)) | same two folders |

## Windows warnings (unsigned app)

Release binaries are **not Authenticode code-signed** (see [Verifying downloads](#verifying-downloads)).

- **"Windows protected your PC" (SmartScreen):** verify the release signature/hash first, then click **More info → Run anyway**. This prompt usually appears only for browser downloads; `cargo binstall`, winget, and Scoop generally avoid Mark-of-the-Web.
- **Blocked zip contents:** right-click the zip → Properties → **Unblock** before extracting, or run `Unblock-File .\audiophile-player-vX.Y.Z-win-x64.zip`.
- **Smart App Control (Windows 11):** when set to **On**, Windows blocks unsigned executables outright with no per-app bypass. A source build produces unsigned executables as well. To run unsigned software, Smart App Control must be turned off in Windows Security → App & browser control → Smart App Control.
- **Antivirus false positive:** verify against `SHA256SUMS`, then report it at <https://www.microsoft.com/wdsi/filesubmission> and open a GitHub issue.

## Verifying downloads

Each release ships `SHA256SUMS` and `SHA256SUMS.minisig` (post-quantum **SLH-DSA**, requires **minisign 2.x**). See full instructions and embedded rotation keys in [SECURITY.md](SECURITY.md#verifying-downloads).

## Code signing policy

Free code signing provided by [SignPath.io](https://signpath.io/), certificate by [SignPath Foundation](https://signpath.org/) (onboarding in progress; releases before onboarding completes remain unsigned).

| Role | Maintainer |
|---|---|
| Author / Committer | `androxylo` |
| Reviewer | `androxylo` |
| Approver | `androxylo` |

- **Build & approval:** Release binaries are built exclusively by GitHub Actions on GitHub-hosted runners from public git tags; each signing request is manually approved by the approver. The optional ACX kernel driver (`drivers/ap-exclusive-acx`) is excluded from code signing.
- **Privacy:** This program sends no telemetry or user data. The only outbound network request is an opt-out GitHub Releases update check (`--no-update-check` / `updates.check = false` / `AP_NO_UPDATE_CHECK=1`). See [SECURITY.md](SECURITY.md#code-signing-policy).

## Status and limits

- **Works today:** local FLAC (random or sequential, gapless); UPnP AV renderer; exclusive capture of desktop streaming apps via the opt-in ACX driver; Normal and Ultimate modes; stereo room convolution; offline library scan; local Web UI with exact DSP telemetry; DACs from 44.1 to 384 kHz; `setup` / `doctor --fix` / `uninstall` / `licenses`; stdio MCP (25 tools).
- **Output:** WASAPI Exclusive (default), WASAPI Push fallback, opt-in WDM-KS WaveRT (`--output wasapi|wasapi-push|wdm-ks`; `--kernel` aliases `--output wdm-ks`).
- **Filter data:** machine filter database Schema 3; user overrides `my-filters.yaml` (Schema 2).
- **Not supported, by design:** Windows shared mode, digital volume control, EQ/effects beyond supplied room-correction IR. Runtime audio playback is Windows 10 (22H2) / 11 x64 only (non-Windows builds support offline `scan`, `filters`, `doctor`, `licenses`, `help`, and `mcp`).
- **Developed and tested with:** Schiit Gungnir 2 (Unison USB, NOS, 352.8 / 384 kHz). Lower-rate DACs receive the locked 8fS pipeline through one final linear-phase Kaiser downsampler.
- **CPU note:** Ultimate Mode with 4M-tap filters starts slowly on modest CPUs; an offline [library scan](docs/GETTING_STARTED.md#scan-your-library-optional) caches post-chain peaks for instant startup.

## Documentation

[Quick Start](docs/QUICK_START.md) · [Getting Started](docs/GETTING_STARTED.md) · [Ultimate Mode](docs/ULTIMATE_MODE.md) · [Sound Engine](docs/SOUND_ENGINE.md) · [Filter Preferences](docs/FILTER_PREFERENCES.md) · [CLI Reference](docs/CLI.md) · [What's new](docs/WHATS_NEW.md) · [Security & Signing](SECURITY.md) · [Privacy](PRIVACY.md)

For AI assistants: [AGENTS.md](AGENTS.md) · [llms.txt](llms.txt). Maintainers: [docs/RELEASING.md](docs/RELEASING.md) · [packaging/README.md](packaging/README.md).

Companion tools for advanced users: [roomfir](https://github.com/androxylo/roomfir) (room-correction FIR & crossover designer) · [mqa_detector](https://github.com/androxylo/mqa_detector) (read-only FLAC library quality auditor).

## Community

- **Super Best Audio Friends:** [Opensource Audiophile Player](https://www.superbestaudiofriends.org/index.php?threads/opensource-audiophile-player.15837/)
- **Head-Fi:** [Free Audiophile Player](https://www.head-fi.org/threads/free-audiophile-player-%E2%80%94-headless-windows-wdm-ks-player-pure-f64-8fs-up-to-4m-taps-upnp.982084/)

## Trademarks

Room EQ Wizard (REW), MQA, TIDAL, foobar2000, BubbleUPnP, miniDSP, UMIK-1, Schiit, Gungnir, Equalizer APO, Inno Setup, Microsoft, and Windows are trademarks or registered trademarks of their respective owners. They are used here only to describe compatibility or interoperability. This project is independent and is not affiliated with, sponsored by, or endorsed by any of these owners.

## License

Copyright (C) 2026 **androxylo**. Free software under the **GNU General Public License**, version 3 or (at your option) any later version ([`GPL-3.0-or-later`](LICENSE)), with **no warranty**; see the license for details.

The optional kernel driver (`drivers/ap-exclusive-acx`) includes a GPLv3 Section 7 additional permission for linking with Microsoft WDK/KMDF/ACX static libraries; see [`drivers/ap-exclusive-acx/NOTICE`](drivers/ap-exclusive-acx/NOTICE).

The repository contains no copyrighted music and no proprietary filter or noise-shaper coefficients. All upsampling filters and error-feedback noise shapers (`ns-gentle-2`, `ns-sharp-5`, `ns-wide-9`, `ns-smooth-15`) are independent clean-room designs.
