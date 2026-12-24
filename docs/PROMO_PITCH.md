# Audiophile Player v0.5.0 — Forum Thread Starter & Social Pitch

## Suggested Thread Title

**[Free / Open Source] Audiophile Player v0.5.0 — Headless Windows player (pure f64 8fS up to 4M taps, REW convolution, WASAPI Exclusive / WDM-KS, UPnP, per-track Ultimate Mode)**

---

## Forum Post (Audiophile Style / Head-Fi / Reddit)

Hi everyone,

**Audiophile Player** v0.5.0 is out: a free, open-source (`GPL-3.0-or-later`), headless Windows 10/11 x64 player written in Rust, for people who already think in terms of poly-sinc, apodizing, noise shapers and room convolution.

There is no GUI, no volume knob, no EQ beyond your REW filter, and no Windows mixer in the path.

**GitHub:** https://github.com/androxylo/audiophile_player
**crates.io:** `cargo install audiophile-player --locked` (needs Rust 1.88+ and the MSVC toolchain; a one-line PowerShell installer and a prebuilt zip also exist)

### The Signal Path

```text
FLAC / UPnP / Tidal Exclusive (44.1–384 kHz)
  → Upsampling to 8fS (352.8 / 384 kHz, pure f64, up to 4M taps)
  → 50/15 µs de-emphasis (only when flagged)
  → REW stereo room convolution (up to 4M-tap IR at full 8fS)
  → [Last-stage f64 downsampler, only if your DAC tops out below 8fS]
  → Single dithered, noise-shaped quantizer (16 / 18 / 20 / 24-bit)
  → WASAPI Exclusive (default) or direct WDM-KS WaveRT (opt-in)
```

- **Pure `f64` end to end:** the DAC sees exactly one rounding step.
- **Output:** event-driven WASAPI Exclusive by default, with a push-mode fallback. Direct WDM-KS WaveRT is opt-in (`--kernel`, same as `--output wdm-ks`).
- **8fS first, lower-rate DACs supported:** developed on a Schiit Gungnir 2 (Unison USB, NOS, 352.8/384 kHz), where nothing is downsampled. DACs limited to 44.1–192 kHz get a linear-phase last-stage downsampler just before the quantizer.
- **Filters and shapers:** Gaussian, steep sinc, apodizing, extended-sharp and minimum/intermediate-phase filters up to 4M taps, designed in double-double precision. Four clean-room noise shapers (`ns-gentle-2`, `ns-sharp-5`, `ns-wide-9`, `ns-smooth-15`) plus plain TPDF.
- **Ultimate Mode (`--ultimate`):** a 30-second look-ahead analyses each recording (fake hi-res, pre-ringing, clipped or loud masters), picks a filter and applies exact post-chain headroom. An offline read-only `scan` and your own per-album/per-track choices (`my-filters.yaml`) are supported.
- **Sources:** local FLAC (gapless), a built-in UPnP AV renderer (works with foobar2000, BubbleUPnP, etc.), and opt-in zero-mixer **Tidal Desktop Exclusive** capture through a Rust ACX virtual driver (Windows 11 22H2+, Secure Boot off / Test Mode on).
- **Control:** a minimal localhost web page, a stable machine-readable CLI (`help --json`, `doctor --json`), and a stdio MCP server (23 tools) so a free AI assistant can set it up or control playback.
- **Verification:** the separate `audiophile-player-verify` crate runs loopback null tests against the pipeline.

### Honest Limits
- Windows 10/11 x64 only. The code compiles on macOS but there is no supported runtime there or on Linux.
- No digital volume control (use your preamp or amp).
- Ultimate Mode's 4M-tap filters are CPU-hungry on modest PCs. An offline library scan makes later plays start faster, with exact headroom from the first second.

### Looking for Feedback
1. **DAC compatibility reports** (native 352.8/384 kHz, 192 kHz, NOS R-2R).
2. **Listening impressions:** Normal vs. Ultimate, filter and noise-shaper choices, compared with HQPlayer / PGGB.
3. **Setup friction:** whether the one-line installer, `cargo install`, `-Binary` or the AI-assisted path worked on your machine.

Happy to answer technical questions about the DSP, headroom policy or output paths in the thread.

---

## Short Social Blurb (X / Bluesky / Mastodon)

**Audiophile Player v0.5.0**: a free, open-source (GPLv3), headless Windows player in Rust, now on crates.io.

- Pure `f64` 8fS (352.8/384 kHz) pipeline, filters up to 4M taps, REW convolution
- One noise-shaped quantizer (16–24 bit); works on 44.1–384 kHz DACs
- Ultimate Mode: 30 s look-ahead, per-track filter and exact headroom
- WASAPI Exclusive (default) or WDM-KS, local FLAC, UPnP renderer, opt-in Tidal Exclusive
- No GUI, no volume knob, no Windows mixer

https://github.com/androxylo/audiophile_player
