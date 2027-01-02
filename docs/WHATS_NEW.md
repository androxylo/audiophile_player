# ✨ What's New

[🏠 Home](../README.md) · [🚀 Quick Start](QUICK_START.md) · [🧭 Getting Started](GETTING_STARTED.md) · [💎 Ultimate Mode](ULTIMATE_MODE.md) · [🎛️ Sound Engine](SOUND_ENGINE.md) · [⌨️ CLI](CLI.md)

Release highlights for Audiophile Player. For upgrade instructions, see [Quick Start → Updating](QUICK_START.md#updating).

## v0.7.4 (2027-01-01) — Microsoft Store (MSIX) Support

- **Microsoft Store (MSIX) support:** Added `InstallKind::Msix` detection (`GetCurrentPackageFullName` / `GetCurrentPackageFamilyName` + `package_family_name` in `doctor --json` and `--version --json`), disabled GitHub update polling and self-update/elevation helpers in Store builds (updates are delivered exclusively by Microsoft Store), made `setup`/`uninstall` no-op with Store guidance, routed tray startup control to `ms-settings:startupapps`, skipped `powershell.exe` / `cmd.exe` spawns in `doctor`/`diag` when packaged, and added [`PRIVACY.md`](../PRIVACY.md), `packaging/msix/AppxManifest.xml` (Private-only UPnP firewall rules, `AppExecutionAlias`, `StartupTask`), Store PNG logo assets, `scripts/build-msix.ps1`, and the `build-msix` CI artifact job.

## v0.7.3 (2026-12-28) — Binary-by-Default Bootstrap Installer

- **Bootstrap installer (`scripts/bootstrap.ps1`):** Now installs the SHA-256-verified prebuilt release zip by default (no compiler, no admin prompt); pass `-Source` to opt into a source build (`-Binary` is still accepted with a deprecation warning). Wrapped in an `iex`-safe entrypoint (`irm .../bootstrap.ps1 | iex` never closes the caller's PowerShell window), added direct `SHA256SUMS` fallback when GitHub API rate-limits, added `minisign >= 2.0` version guard (avoids exit 40 on legacy minisign 0.x), switched post-install setup to `audiophile-player setup --firewall=no --yes` (Start Menu shortcut only — no Desktop shortcut; pass `-Firewall` to add the Private-only UPnP rule), added `-RequireSignature`, updated `InstallKind::Bootstrap` update command, and added Pester + CI coverage.

## v0.7.2 (2026-12-26) — DSP Math Web UI, Self-Setup, Packaging & Brand Cleanup

**For listeners:** The Web UI now displays the exact upsampling algorithm, noise shaper, convolution IR, headroom equation, and Ultimate Mode decisions in real time. Standalone installs gain built-in `setup`, `doctor --fix`, `uninstall`, and `licenses` commands, cleaner UPnP AV discovery (no DLNA claim), and portable `audiophile-player.toml` lookup next to the executable.

- **Web GUI DSP math & telemetry (`status.dsp`):** Always displays the exact upsampling algorithm/ratio/`f64` rate, noise-shaper order/attenuation, convolution IR, headroom formula (`G = G_up + S`, `M_hat`, `m_q`, `tp8x-64`), Ultimate Mode decision metrics, math-first glossary, and exact CLI algorithm dropdown labels.
- **Standalone self-setup & embedded notices:** Added `audiophile-player setup`, `doctor --fix`, `uninstall [--purge] [--keep-exe]`, and `licenses` (embedded third-party Rust crate notices).
- **Packaging, config & diagnostics hardening:** Unified `InstallKind` detection (added `Bootstrap`, `Chocolatey`, marker-file checks for Scoop/Cargo/machine-scope winget), fixed winget upgrade command (`--id androxylo.AudiophilePlayer --exact`), fixed firewall `doctor` check (`Inbound` + `Block` override + final resolved paths), switched portable `audiophile-player.toml` lookup from CWD to `<exe dir>`, linked VCRuntime statically for `cargo install` (`static_vcruntime`), added optional Inno Setup `addtopath` task (`MinVersion=10.0.19045`, `ArchitecturesAllowed=x64os`), switched release zips to POSIX forward slashes, upgraded winget manifest templates to schema `1.28.0`, and added gated `publish-packages` CI automation (4-space CRLF `jq`).
- **Brand cleanup & notices:** Renamed driver zip to `ADVANCED-exclusive-capture-driver-v*-win-x64.zip`, `rew-fft-f64` → `conv-fft-f64`, mode label `"Exclusive Stream (Live capture)"`, Web UI labels (`Convolution`, `Desktop app exclusive capture`), persisted YAML key `ir_filter_hash` (still reads all legacy aliases), `source_kind` (`#[deprecated] pub mod tidal`), `with_convolution_config*` (`#[deprecated] with_rew_config*`), `upnp-av` keyword, removed `<dlna:X_DLNADOC>DMR-1.50</dlna:X_DLNADOC>` and `xmlns:dlna` from UPnP MediaRenderer description XML (standard UPnP AV 1.0 renderer), and added trademark notices across README, CLI footer, and Web UI footer.
- **Docs & polish:** Updated README hero screenshot, marked Scoop available, moved internal plans/notes into `docs/design/`, added release dates to `WHATS_NEW.md`, updated OS wording to `Windows 10 (22H2) / 11 x64`, and fixed Smart App Control wording in `QUICK_START.md`.

## v0.7.1 (2026-12-26) — Cross-Platform Crate Publish Fix

**For listeners:** Identical playback, Web UI, and Windows installer features to v0.7.0, with a small packaging fix so all 11 crates publish cleanly to crates.io (`cargo install audiophile-player --locked`).

| | |
|---|---|
| 📦 **Crates.io packaging fix** | Fixed `#[cfg(not(windows))]` visibility of `open_url_in_browser` and gated Windows-only imports/variables in `audiophile-player-engine` so `cargo publish` verification succeeds cleanly on Linux runners. |

## v0.7.0 (2026-12-26) — Web UI Settings, Wait-and-Retry, Minisign Updates & Hardening

**For listeners:** You can now change your music folder, DAC, sound settings, UPnP name, and startup options right in your browser without touching a terminal. If your DAC is turned off or a drive is unplugged, the player waits patiently in the tray and starts automatically when it reconnects, and updates are now one-click and cryptographically verified.

| | |
|---|---|
| 🎛️ **Redesigned Web UI & live Settings (`ap.settings/2`)** | Full Light/Dark/Auto theme, responsive narrow layout, interactive folder & DAC pickers (`/api/v1/devices`, `/api/v1/folders`), dry-run validation, CLI-lock indicators, in-process engine restart (*Now* or *After this track*), and enabled tray **Settings…** menu item. |
| 🔌 **Wait-and-retry startup & health banners** | Missing DACs, unplugged DACs mid-track, and missing music folders no longer exit fatally — the player waits in the tray (gray icon, balloon notifications, `WM_DEVICECHANGE` & `IMMNotificationClient` wakeups), resumes seamlessly within 5 minutes of a DAC replug, and warns when Windows marks your network **Public**. |
| 🖼️ **Rich Now Playing** | Displays embedded FLAC album art (`/api/v1/art/current`, `/api/v1/art`, JPEG/PNG ≤ 2 MiB), structured track metadata, upcoming queue (`/api/v1/queue`), click-to-play from track (`start_file_token`), numeric format fields, signed dBFS peak reporting, and mid-track pause/resume position retention. |
| 🔐 **Minisign 2.x (SLH-DSA) one-click updates** | Daily privacy-friendly GitHub release check (WinHTTP, `If-None-Match`, no telemetry), dual compiled-in SLH-DSA public keys (`minisign-verify 0.3.2`), strict trusted-comment and anti-rollback checks, BCrypt SHA-256 verification, owner-only session handoff across restarts, UAC-safe Inno Setup helper (`/NORELAUNCH`), writable portable swap + `.old` rollback watchdog, and `audiophile-player update [--install] [--json]`. |
| 🪟 **Installer & release pipeline polish** | Wizard defaults to **Automatic** DAC (no longer silently pins one device), resolves `FOLDERID_Music` (OneDrive-safe), checks mapped drives & bounded FLAC presence as the original user, offers damaged `config.toml` backup/reset, adds a **Refresh list** button, relaunches tray on silent upgrades (unless `/NORELAUNCH`), adds portable UPnP firewall check in `doctor`, pins CI/release runners (`windows-2025`), adds prerelease/immutable/draft-then-publish guards, stable version-less latest assets, `SECURITY.md`, `docs/RELEASING.md`, `cargo-binstall` metadata, and Scoop/winget templates. |
| 🏷️ **Notable renames / breaking notes** | Standalone opt-in kernel driver zip renamed from `audiophile-player-driver-v*-win-x64.zip` to `ADVANCED-tidal-kernel-driver-v*-win-x64.zip`; per-file `.sha256` assets dropped in favor of signed `SHA256SUMS` + `SHA256SUMS.minisig`. |

## v0.6.1 (2026-12-25) — Deep-Review Hardening, Compact Web UI & Round-Trip Test Harness

| | |
|---|---|
| 🛡️ **Engine, DSP, UPnP & HTTP hardening** | Fixed `FilterDb::load` malformed-entry retention, E3 fast-scan pre-cap and timeout consistency, `dsd128`/DSD rate guards, FLAC/WAV/Cue edge parsing, UPnP/HTTP stream redirect & SSRF hardening, control-server session & CSRF edge cases, and installer/tray robustness from deep code review (#28). |
| 🎨 **Compact Web UI layout** | Removed the redundant "Now Playing" header line and compacted DAC, Mode, Peak, and Peak Source into a single horizontal metadata row. |
| 🧪 **Round-trip, OpenAPI & corpus verification** | Added internal `audiophile-player-testkit` (`AP_CORPUS_DIR`), OpenAPI schema conformance tests, workspace clippy cleanups (`-D warnings`), and nightly extended verification workflow. |

## v0.6.0 (2026-12-24) — Windows Installer, Tray Mode & Web UI Hardening

| | |
|---|---|
| 🪟 **Windows Inno Setup installer & static CRT** | Added `installer/audiophile-player.iss` (per-machine install, music folder & DAC wizard pages, **Private-only** firewall rule, zero bundled kernel driver, silent switches `/MUSICDIR=`, `/DEVICE=`, `/AUTOSTART=1`), embedded Win32 icon/version/manifest (`consoleAllocationPolicy=detached`), and static MSVC CRT (`+crt-static`, no `VCRUNTIME140.dll`). Portable zip, `bootstrap.ps1`, and `cargo install` stay supported permanently. |
| 🔔 **System tray mode (`--tray`)** | Added native Win32 tray host with zero extra crates (Open player, Pause/Resume, Next track, Start with Windows via `--tray-autostart on|off`, Show log folder, Quit), Explorer auto-tray detection, `TaskbarCreated` recovery, `WM_QUERYENDSESSION`/`WM_ENDSESSION` clean DAC release, second-launch Web UI handoff, `MessageBoxW` error dialogs, and rotating `player.log` (1 MiB × 3). |
| 🩺 **Installer & network diagnostics** | Added `devices --names` (`* ` prefix on auto-selected DAC) and `doctor` checks for Windows network profile (warns on Public), Private-only firewall rule, tray autostart target, and `setup`/`zip` install kinds. |
| 🌐 **Authenticated SPA Web UI & UPnP hardening** | Replaced legacy server-rendered HTML with an embedded dark-only SPA using single-use 60 s login nonces, ephemeral `HttpOnly; SameSite=Strict` cookies, CSRF header validation, `GET /api/v1/browse`, SSRF destination blocking on UPnP/HTTP streams, and `Next` advertisement in `CurrentTransportActions`. |

## v0.5.1 (2026-12-24) — Crates.io Keywords, Refreshed Crate READMEs & Doc Fixes

| | |
|---|---|
| 🏷️ **Crates.io discoverability** | Added `signal-processing`, `dsp`, and `fft` keywords to workspace crates. |
| 📄 **Refreshed crates.io READMEs & docs** | Updated READMEs across all 11 crates (including `--locked` on `cargo install roomfir`), fixed `Schema-3` / `tp8x-64` and `cli_spec.rs` / `tidal.rs` doc drift, added missing `[filters.roots]` / `[trackdb]` CLI reference entries, and added `docs/design/PRODUCTIZATION.md` (formerly `docs/PRODUCTIZATION.md`). |
| 🧪 **CI test stability** | Raised `e3_scan_deadline` in non-deadline E3 unit tests (`t1`, `t3`, `t5`, `t9`, `t13`) to avoid timeouts on contended CI runners (production 2 s deadline unchanged). |

## v0.5.0 (2026-12-24) — Published on crates.io

| | |
|---|---|
| 📦 **Install with `cargo install`** | All 11 crates are on crates.io. `cargo install audiophile-player --locked` builds the player (Windows 10/11 x64; Rust 1.88+, MSVC toolchain). `cargo install audiophile-player-verify --locked` installs the loopback verification tools (`audiophile-player-null`). |
| 🏷️ **Crates renamed** | The internal `ap-*` crates are now `audiophile-player-*` (`-core`, `-dsp`, `-source`, `-output-win`, `-capture`, `-control`, `-upnp`, `-engine`, `-verify`, `-stream-protocol`, plus the `audiophile-player` binary crate), so the names are unique on crates.io. The `audiophile-player` binary and CLI are unchanged. |
| 📄 **Crate READMEs** | Each crate has its own README with install, requirements and links for crates.io and docs.rs. |

This is a packaging release: audio processing, CLI flags and config keys are unchanged.

## v0.4.1 (2026-12-23) — UPnP Race & Resume Fixes, Virtual Capture Exclusion & Hardening

| | |
|---|---|
| 📡 **UPnP transport-generation & gapless resume fixes** | Prevented `Stop`/`Pause` → `Play` state clobbers and stale `TrackStart`/`EndOfQueue`/`FatalError` callbacks via monotonic `transport_gen` tracking and serialized `PauseUpnp` routing (`7271084`). Stamped `transport_gen` on local `Resume` (`PLY-2`), kept `last_play` synced across gapless `NextURI` promotions, reconciled `seek_offset_s` with `accumulated_elapsed_s`, refused local resume across concurrent control-point transitions (`AP-R3-1..3`), and serialized `LastChange` GENA `SEQ` emission (`AP-R3-4`). |
| 🛑 **Clean W0/W4 HTTP cancel handling** | Checked abort/epoch state on streaming FLAC decode error arms so intentional UPnP cancellations report `Aborted` instead of spurious `W0` / `W4` decode error logs. |
| 🎙️ **Capture virtual endpoint exclusion (`PLY-4`)** | Read immutable `PKEY_DeviceInterface_FriendlyName` alongside `PKEY_Device_FriendlyName` and excluded the player's own virtual endpoint by adapter name and friendly name even with opaque GUID IDs or user-renamed devices. |
| 🛡️ **Filter DB, XML & duration sanitization (`T3-AP-1..6`)** | Preserved leading/trailing spaces and literal backslashes in `normalize_rel_path`/`split_root_key`, filtered non-finite floats when serializing analysis entries, replaced XML 1.0 invalid control characters with `U+FFFD`, and clamped/validated UPnP duration formatting and parsing. |
| 🧪 **Non-Windows build gates & Stage-3 review tests** | Fixed non-Windows stubs, Windows-only test gates, and `approx_constant` (`B-1..B-4`), added Stage-3 roundtrip review tests across core, control, DSP, source, player, UPnP, WASAPI, and capture, and linked the SBAF and Head-Fi community threads in `README.md`. |

## v0.4.0 (2026-11-29) — Calibrated WASAPI Exclusive Mic Capture (`audiophile-player-capture`) & Multi-Position Passthrough

| | |
|---|---|
| 🎙️ **New `audiophile-player-capture` crate (WASAPI `eCapture` / UMIK-1)** | Added calibrated mono `f64` microphone capture reusing `audiophile-player-output-win`'s COM scaffolding, preferring WASAPI Exclusive (`AUDCLNT_SHAREMODE_EXCLUSIVE`) with Shared-RAW fallback (`AUDCLNT_STREAMOPTIONS_RAW`) to bypass Windows mic APOs and Voice Clarity processing. |
| 🛡️ **CAP1–CAP5 capture integrity hardening** | Added `CaptureStreamAccumulator` enforcing strict capture completeness (rejecting short/timed-out captures), failing immediately on mid-stream `AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY`, excluding virtual loopback endpoints from mic auto-selection, and bounding initial frame preallocation. |
| ⏱️ **Long multi-pass capture & position metadata** | Widened Exclusive capture deadline slack (`duration_s * 1.15 + 5.0`) for long 6-pass continuous room-verification sweeps and added optional `position_label` / `position_m` passthrough metadata (`CapturedAudio::with_position`) for multi-position `roomfir` campaigns. |

## v0.3.0 (2026-11-28) — Known-Peak Headroom v2, Schema-3 Cache, Exact Gapless & Hardening

| | |
|---|---|
| 📐 **Known-peak headroom v2, E2/E3 scanning & `tp8x-64` meter** | Replaced legacy 4x cached peaks with a 64-tap/phase Kaiser 8x gated true-peak scanner (`tp8x-64`, ≤ 0.1 dB error across worst-phase bursts), binary `0 / -3 dB` upsampler headroom with exact excess scaling `S`, cancellable low-priority whole-file E3 peak scan, E2 next-track post-chain pre-scan, and DTFT-refined room-FIR peak gain $G_c$ measurement. |
| 🗄️ **Schema-3 Filter DB cache** | Upgraded the machine-managed filterdb cache to Schema 3 (decoupled from user-owned `my-filters.yaml` Schema 2 so user filter choices are never touched), enforcing Invariants I1/I2, 4 MiB YAML caps, and resumable `--post-chain` skips. |
| 🎶 **Exact linear-phase gapless & continuous hardware sink** | Added exact pre-boundary pre-ringing across upsamplers/downsampler and additive tail handoff on `NullConvolver` (verified to `-168 dBFS`), kept the hardware audio sink open continuously across same-rate/same-wire-format tracks, drained RT deferred drops before `VirtualLock` pinning, fixed WASAPI event-mode 2-period drain + automatic event→push fallback, and exposed WDM-KS via `--kernel`. |
| 🛡️ **Security, installer & control-surface hardening** | Fixed `ShutdownController::trigger` deadlock, non-retryable HTTP cancel (`SR1`), Ogg/WAV/GENA/XML bounds, MCP/CLI/config path confinement (rejecting UNC/device paths and writable DB paths inside `music_dir`), `after_track` default for MCP `player_stop`, `phase:` vs `filter:` specificity ordering, $O(n)$ JSON parsing, driver SHA-256/BitLocker/cert trust hardening, and least-privilege split CI/release workflows with mandatory `-Binary` attestation. |
| 🧪 **Non-tautological verification & cepstrum ceiling** | Switched `audiophile-player-verify` to use pipeline headroom verbatim (`TV1`), enabled full L+R coherence and `±1 dB` NTF PSD checks on all L10 matrix cells (`TV2`/`TV12`), hardened the WaveRT drift simulator, marked live hardware tests `#[ignore = "hardware"]`, and raised `MAX_CEPSTRUM_K` to `2^21` for 2x oversampling at 1M-tap minimum-phase FIR designs. |

## v0.2.0 (2026-11-27) — WASAPI Exclusive Default, Timing Hardening & Pipeline Verification

| | |
|---|---|
| 🔌 **WASAPI Exclusive default (`--output wasapi`)** | Zero-dependency, event-driven WASAPI Exclusive (`AUDCLNT_SHAREMODE_EXCLUSIVE`) is now the default Windows output transport — bit-perfect with zero mixer/APO/SRC and automatic format negotiation (`Int32`/`Int24`/`Int16` + channel-mask fallback). Polling WASAPI Push (`--output wasapi-push`) and WDM-KS WaveRT (`--output wdm-ks`) remain available as fallbacks. |
| ⏱️ **WaveRT timing simulator, S2/S5/S6 fixes & observability** | Added a deterministic causal DMA simulator (`FakeWaveRtDevice`) covering coalesced/spurious wakes, partial underruns, 32-bit monotonic cursor wraparound, and ±600 ppm clock drift; fixed WDM-KS clock-rescue threshold, partial-half accounting, and 32-bit rollover handling; exposed timing counters & wake-interval histogram via `GET /api/v1/status` (`last_playback_stats`) and `--trace-wavert`. |
| 🧪 **End-to-end DSP verification suite (`audiophile-player-verify` / `audiophile-player-null`)** | Added the `audiophile-player-verify` crate and `audiophile-player-null` loopback null verifier (Layers A–D), L1–L12 structural invariants (chunk independence, gapless seams, linearity, anti-aliasing, determinism, engine queue/pause-resume), and automated push + nightly CI verification workflows. |
| 🎵 **FLAC zero-residual decode fix** | Added `SafeFlacSampleReader` to cleanly decode valid FLAC subframes whose first Rice partition has zero residual samples (working around an upstream `flac-codec 1.3.3` panic) and tightened Ultimate Mode DAC headroom margin + quantizer overs reporting. |
| 🎛️ **Room-FIR DSP building blocks (`audiophile-player-dsp`)** | Added stereo WAV writer, mono WAV loader, gain metrics, and generalized cepstrum helpers with full unit coverage. |

## v0.1.0 (2026-11-26) — Initial Public Release

| | |
|---|---|
| 🎚️ **Pure-f64 8fS DSP engine** | Locks upsampling (Gaussian, poly-sinc, apodizing, minimum/intermediate phase, up to 4M taps), 50/15 µs de-emphasis, and REW stereo room convolution (up to 4M-tap IRs) at 352.8 / 384 kHz in 64-bit float, with a single noise-shaped quantizer (`tpdf`, `ns-gentle-2`, `ns-sharp-5`, `ns-wide-9`, `ns-smooth-15`) and WDM-KS WaveRT exclusive output. |
| 🔽 **DACs below 352.8 / 384 kHz supported** | 192, 176.4, 96, 88.2, 48 and 44.1 kHz DACs (32-, 24- or 16-bit containers) work automatically via a last-stage pure-f64 downsampler ([how it works](SOUND_ENGINE.md#lower-rate-dacs-below-8fs)). 176.4 / 192 kHz outputs get proper 4fS noise shapers; `--max-rate` caps the output rate by hand. |
| 💎 **Ultimate Mode & Schema-2 Filter DB** | 30-second look-ahead recording analysis (fake hi-res, pre-ringing, clipped/loud masters), exact post-chain headroom, offline parallel `scan`, and user-owned per-album/track choices in `my-filters.yaml` ([details](ULTIMATE_MODE.md)). |
| 📡 **UPnP renderer & opt-in Tidal Exclusive** | Gapless lossless UPnP AV renderer plus an optional standalone pure-Rust ACX 1.1 virtual render driver (`audiophile-player-driver-v0.1.0-win-x64.zip`) for zero-mixer Tidal Desktop Exclusive Mode ([details](GETTING_STARTED.md#tidal-desktop-exclusive-mode-opt-in)). |
| 🤖 **Control it by asking (MCP)** | Built-in stdio MCP server (`audiophile-player mcp`) lets a free AI agent install, configure and run the player: *"turn on ultimate mode"*, *"use apodizing for this album"*, *"what's playing?"* ([details](QUICK_START.md#controlling-the-player-through-mcp)). |
| 🩺 **Self-diagnosing CLI & generated reference** | `doctor`, `devices`, `config show/set`, `status`, `stop`, `restart` (default: after current track), and `help` — all with `--json` and generated from the same table as [CLI Reference](CLI.md). |
| 🧰 **One-line installer & attested releases** | `bootstrap.ps1` builds from source by default (locked to `Cargo.lock`) with opt-in `-Binary` verified by `SHA256SUMS` and GitHub Build Provenance attestations, shipping app-only and opt-in driver zips separately ([details](QUICK_START.md)). |

---

[← Quick Start (Updating)](QUICK_START.md#updating) · [🏠 Home](../README.md)
