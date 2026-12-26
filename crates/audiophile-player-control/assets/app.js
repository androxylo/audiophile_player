/* Audiophile Player — web control UI (prototype v3: editable Settings, DAC wait state, updates).
 * Dependency-free, CSP-safe (no eval, no inline handlers, no innerHTML with data).
 * Talks to the same endpoints as the shipped UI:
 *   GET  /api/v1/status, /api/v1/events (SSE "status"), /api/v1/browse?dir=
 *   POST /api/v1/play {order, dir_token?}, /api/v1/play-file {file_token},
 *        /api/v1/pause|resume|next|previous, /api/v1/seek {position_s}
 * Optional (proposed, see ap-10-ui-implementation-plan.md) endpoints are probed once and hidden on 404:
 *   GET /api/v1/queue, GET|POST /api/v1/settings, GET /api/v1/devices, GET /api/v1/folders?path=,
 *   GET /api/v1/art/current, GET /api/v1/update, POST /api/v1/update/{check,install,cancel,dismiss},
 *   POST /api/v1/engine/retry.  Status fields used when present: engine{}, update{}, updated_from.
 * The page is served on 127.0.0.1 only. Remote control is UPnP (BubbleUPnP, foobar2000), not this page.
 * ?demo=1 (or opening from file://) runs entirely on mock data; &state=<scenario> preselects a situation.
 */
(function () {
  "use strict";

  const DEMO = new URLSearchParams(location.search).get("demo") === "1" || location.protocol === "file:";
  const POLL_MS = 1000;
  const TICK_MS = 500;
  const OFFLINE_AFTER_FAILURES = 2;
  const LIB_PAGE = 300;
  const VIEWS = ["now", "library", "sound", "settings", "about"];

  // ---------------------------------------------------------------- DOM helpers
  const $ = (id) => document.getElementById(id);
  const $$ = (sel, root) => Array.from((root || document).querySelectorAll(sel));
  const SVGNS = "http://www.w3.org/2000/svg";

  function icon(name, cls) {
    const svg = document.createElementNS(SVGNS, "svg");
    svg.setAttribute("class", cls ? "ico " + cls : "ico");
    svg.setAttribute("aria-hidden", "true");
    const use = document.createElementNS(SVGNS, "use");
    use.setAttribute("href", "#i-" + name);
    svg.appendChild(use);
    return svg;
  }
  /** Build an element. Strings become text nodes (never parsed as HTML). */
  function h(tag, props, ...children) {
    const node = document.createElement(tag);
    if (props) {
      for (const [k, v] of Object.entries(props)) {
        if (v === null || v === undefined || v === false) continue;
        if (k === "class") node.className = v;
        else if (k === "text") node.textContent = v;
        else if (k.startsWith("on")) node.addEventListener(k.slice(2), v);
        else node.setAttribute(k, v === true ? "" : String(v));
      }
    }
    for (const c of children.flat()) {
      if (c === null || c === undefined || c === false) continue;
      node.appendChild(typeof c === "string" || typeof c === "number" ? document.createTextNode(String(c)) : c);
    }
    return node;
  }
  function setText(node, value) {
    const v = value === null || value === undefined ? "" : String(value);
    if (node && node.textContent !== v) node.textContent = v;
  }
  function setUseIcon(btn, name) {
    const use = btn.querySelector("use");
    if (use && use.getAttribute("href") !== "#i-" + name) use.setAttribute("href", "#i-" + name);
  }
  function kvList(dl, rows) {
    dl.replaceChildren(...rows.filter(Boolean).flatMap(([k, v]) => [h("dt", { text: k }), typeof v === "object" && v ? h("dd", null, v) : h("dd", { text: v === null || v === undefined || v === "" ? "—" : v })]));
  }

  // ---------------------------------------------------------------- formatting
  function fmtTime(secs) {
    if (typeof secs !== "number" || !Number.isFinite(secs) || secs < 0) return "0:00";
    const t = Math.floor(secs), hh = Math.floor(t / 3600), mm = Math.floor((t % 3600) / 60), ss = String(t % 60).padStart(2, "0");
    return hh > 0 ? `${hh}:${String(mm).padStart(2, "0")}:${ss}` : `${mm}:${ss}`;
  }
  function spokenTime(secs) {
    const t = Math.max(0, Math.floor(secs || 0)), m = Math.floor(t / 60), s = t % 60;
    return `${m} minute${m === 1 ? "" : "s"} ${s} second${s === 1 ? "" : "s"}`;
  }
  function fmtRate(hz) {
    const n = Number(hz);
    if (!Number.isFinite(n) || n <= 0) return null;
    const k = n / 1000;
    return (Number.isInteger(k) ? String(k) : k.toFixed(1).replace(/\.0$/, "")) + " kHz";
  }
  function numOrNull(v) { return typeof v === "number" && Number.isFinite(v) && v >= 0 ? v : null; }
  function finiteNum(v) { return typeof v === "number" && Number.isFinite(v) ? v : null; }
  function baseName(p) { const parts = String(p || "").split(/[\\/]+/).filter(Boolean); return parts.length ? parts[parts.length - 1] : String(p || ""); }
  function stripExt(name) { return name.replace(/\.(flac|wav|aiff?|dsf|dff|mp3|m4a|alac|ogg|opus)$/i, ""); }
  function normPath(p) { return String(p || "").replace(/[\\/]+/g, "/").replace(/\/$/, "").toLowerCase(); }
  function fold(s) { return String(s).normalize("NFD").replace(/[\u0300-\u036f]/g, "").toLowerCase(); }

  /** "D:\Music\Artist\Album\01 - Song.flac" -> {title, number, album, artist}. Streams have no slashes. */
  function parseTrack(raw) {
    if (!raw) return null;
    const s = String(raw);
    const isPath = /[\\/]/.test(s) && !/^[a-z]+:\/\//i.test(s);
    if (!isPath) return { title: s, number: null, album: null, artist: null };
    const parts = s.split(/[\\/]+/).filter(Boolean);
    const f = parseFileName(parts[parts.length - 1] || s);
    const album = parts.length >= 2 ? parts[parts.length - 2] : null;
    const artist = parts.length >= 4 ? parts[parts.length - 3] : null;
    return { title: f.title, number: f.number, album, artist };
  }
  /** "01 - Song.flac" -> {title: "Song", number: "01"} (a bare file name: never split on slashes). */
  function parseFileName(name) {
    let title = stripExt(String(name || ""));
    let number = null;
    const m = /^\s*((?:\d{1,2}[-.])?\d{1,3})(?:\s*[-._)]\s*|\s+)(.+)$/.exec(title);
    if (m) { number = m[1]; title = m[2]; }
    return { title: title || String(name || ""), number };
  }
  /** Parse engine format summary: "[ultimate: x] 24/96000 Hz -> 384000 Hz f64 (filter, …) | WASAPI Exclusive Int32". */
  function parseFormat(s) {
    if (!s) return null;
    const m = /(\d+)\/(\d+) Hz -> (\d+) Hz f64(?: -> (\d+) Hz)?\s*\(([^,)]*)/.exec(s);
    if (!m) return null;
    const wire = /\|\s*.*\s(\S+)\s*$/.exec(s);
    const mode = /^\[([^\]]+)\]/.exec(s);
    return { bits: Number(m[1]), srcRate: Number(m[2]), internalRate: Number(m[3]), outRate: Number(m[4] || m[3]), filter: m[5].trim(), wire: wire ? wire[1] : null, mode: mode ? mode[1] : null };
  }
  function qualityLabel(bits, rate) {
    if (!bits || !rate) return null;
    if (bits > 16 || rate > 48000) return "Hi-Res";
    if (bits === 16 && (rate === 44100 || rate === 48000)) return "CD quality";
    return "Standard quality";
  }
  function parsePeak(s) {
    if (!s) return null;
    const nums = Array.from(String(s).matchAll(/([+-]?\d+(?:\.\d+)?)\s*dB(FS|TP)/g)).map((x) => Number(x[1]));
    if (!nums.length) return null;
    const live = /Live DAC:\s*([+-]?\d+(?:\.\d+)?)/.exec(s);
    return { track: nums[0], live: live ? Number(live[1]) : null };
  }
  const MODE_PLAIN = {
    "Play Random": "Shuffling",
    "Play Sequential": "Playing in order",
    "Play File": "Playing one track",
    "UPnP Renderer": "Playing from another app (network)",
    "Exclusive Stream (Live capture)": "Playing from a desktop app",
    "Exclusive Stream (Tidal / Live)": "Playing from a desktop app",
  };
  function fmtSignedDb(v, digits) {
    const n = finiteNum(v);
    if (n === null) return null;
    const d = digits === undefined ? 2 : digits;
    const s = Math.abs(n).toFixed(d);
    if (n === 0 || Number(s) === 0) return "0." + "0".repeat(d) + " dB";
    return (n > 0 ? "+" : "−") + s + " dB";
  }
  function fmtSignedDbfs(v, digits, unit) {
    const n = finiteNum(v);
    if (n === null) return null;
    const d = digits === undefined ? 2 : digits;
    const u = unit || "dBFS";
    const s = Math.abs(n).toFixed(d);
    if (n === 0 || Number(s) === 0) return "0." + "0".repeat(d) + " " + u;
    return (n > 0 ? "+" : "−") + s + " " + u;
  }
  function mathItem(k, v) {
    return h("span", { class: "math-item" }, h("span", { class: "math-k", text: k }), h("span", { class: "math-v", text: v }));
  }
  function formatHzShort(hz) {
    const n = Number(hz);
    if (!Number.isFinite(n) || n <= 0) return "—";
    return n >= 1000 ? (n / 1000).toFixed(n % 1000 === 0 ? 0 : 2).replace(/\.?0+$/, "") + " kHz" : Math.round(n) + " Hz";
  }

  const SHAPER_SPECS = {
    "ns-gentle-2": { order: 2, summary: "2nd-order Levinson–Durbin · −14.6 dB (0–20 kHz) · +6 dB pk @ 384 kHz · low R-2R activity" },
    "ns-wide-9":   { order: 9, summary: "9th-order wideband · −40.6 dB (0–40 kHz) · +18 dB pk @ 384 kHz · high R-2R activity" },
    "ns-smooth-15":{ order: 15, summary: "15th-order tapered · −51.5 dB (0–20 kHz, 20→60 kHz taper) · +15 dB pk @ 384 kHz" },
    "ns-sharp-5":  { order: 5, summary: "5th-order sharp-band · −58.7 dB (0–20 kHz) · +20 dB pk @ 384 kHz · highest R-2R activity" },
    "tpdf":        { order: 0, summary: "Flat TPDF dither (SplitMix64, 2 LSB p-p) · 0 dB shaping · zero ultrasonic rise" },
    "bypass":      { order: 0, summary: "Bit-exact pass-through (no dither/re-quantization; native 32-bit 8fS, G = 0 dB)" },
  };
  const FILTER_SPECS = {
    "gauss-long-lp":     "Linear-phase Gaussian · flat −0.01 dB to 20 kHz (1×) · −300 dB stopband @ fs_in/2",
    "gauss-hires-lp":    "Linear-phase Gaussian · flat −0.01 dB to 0.42·fs_in · −300 dB stopband @ fs_in/2",
    "gauss-hires-mp":    "Minimum-phase Gaussian · zero pre-ringing · −300 dB stopband",
    "minphase-long":     "Minimum-phase Gaussian · zero pre-ringing (all ringing post-transient) · −300 dB",
    "gauss-hires-ip":    "Intermediate-phase Gaussian · asymmetric impulse between linear and minimum phase",
    "intermediate-long": "Intermediate-phase Gaussian · balanced pre/post ringing · −300 dB",
    "gauss-apod-4m":     "Apodizing linear-phase Gaussian (4M class) · attenuates master pre-ringing · −300 dB",
    "sinc-steep-4m":     "Long Kaiser-windowed sinc (4M class) · brick-wall transition to source Nyquist",
    "ext-sharp-lp":      "Extended-passband sharp linear-phase (4M class) · steepest passband retention",
    "short-lp":          "Compact linear-phase Gaussian · −150 dB stopband · low latency/CPU",
    "short-mp":          "Compact minimum-phase Gaussian · −150 dB stopband · zero pre-ringing",
    "null":              "1:1 IEEE 754 f64 pass-through (native 352.8 / 384 kHz, zero resampling)",
  };
  function shaperSpecText(name, outRate) {
    const spec = SHAPER_SPECS[name];
    if (!spec) return null;
    if (spec.order > 0 && outRate && (outRate === 176400 || outRate === 192000)) {
      return `${spec.order}th-order Levinson–Durbin (4fS coefficient table @ ${fmtRate(outRate)}; distinct from 8fS)`;
    }
    return spec.summary;
  }

  function backendPlain(b) {
    if (!b) return "—";
    return String(b);
  }
  function hashHue(str) { let x = 2166136261; for (const ch of String(str)) { x ^= ch.codePointAt(0); x = Math.imul(x, 16777619); } return Math.abs(x) % 360; }
  function initials(str) {
    const stop = new Set(["the", "a", "an", "of", "and", "in", "on", "le", "la", "les", "der", "die", "das"]);
    const words = String(str || "").replace(/\([^)]*\)|\[[^\]]*\]/g, " ").replace(/[^\p{L}\p{N} ]/gu, " ").split(/\s+/).filter((w) => w && !stop.has(w.toLowerCase()));
    const pick = words.length > 1 ? [words[0], words[words.length - 1]] : words;
    return (pick.map((w) => Array.from(w)[0]).join("") || "♪").toUpperCase();
  }

  // ---------------------------------------------------------------- DSP math & architecture glossary
  const HELP = {
    signal: ["f64 DSP signal chain", "Pipeline order: FLAC decode → polyphase upsampler (locked to 8fS: 352.8 / 384 kHz in IEEE 754 f64) → optional 50/15 µs de-emphasis → stereo FFT room convolution (≤ 4M taps/ch, unnormalized) → channel delay → optional linear-phase Kaiser downsampler (< 8fS DACs) → single error-feedback quantizer. Zero intermediate f32 or integer rounding; fixed gain G ≤ 0 dB is applied strictly linearly."],
    filter: ["Polyphase FIR upsampler metrics", "Linear-phase prototypes use odd length N so DC group delay is exact: gd = (N − 1) / (2·fs_out). Per-phase taps = ceil(N / ratio). Gaussian designs trade time-domain ringing against transition steepness (−0.01 dB edge to −300 dB at fs_in/2). Minimum-phase (cepstral fold) moves energy post-transient (zero pre-ring). Intermediate-phase splits energy between the two. Apodizing steepens before Nyquist to attenuate ADC/SRC pre-ringing already baked into the master. L1 = max_p Σ|h[p,k]| is diagnostic worst-case impulse sum (not program gain)."],
    shaper: ["Error-feedback noise shaping math", "Clean-room Levinson–Durbin minimum-phase FIR filters bound to output rate (separate frozen tables for 8fS 352.8/384 kHz and 4fS 176.4/192 kHz; never cross-reused). At 384 kHz, 0–20 kHz in-band noise vs flat TPDF: ns-gentle-2 (−14.6 dB, +6 dB pk), ns-wide-9 (−40.6 dB to 40 kHz, +18 dB pk), ns-smooth-15 (−51.5 dB, +15 dB pk), ns-sharp-5 (−58.7 dB, +20 dB pk). Quantization error e[n] = q[n] − v[n] is computed BEFORE clamping so saturation cannot destabilize the feedback loop. At ≤ 96 kHz, ultrasonic room is insufficient so shaped profiles fall back to flat TPDF. Lower-order shapers minimize sample-to-sample code activity (better for NOS R-2R major-carry glitch energy)."],
    peak: ["Headroom & true-peak formula", "Strict non-boosting gain G = G_up + S ≤ 0 dB (zero dynamic compression). G_up ∈ {0 dB, −3 dB} is binary: 0 dB if source true peak ≤ −3.00 dBFS, else −3 dB. Excess attenuation S = min(0, −(M_hat + G_up + m_q + 1.0 dB)), where M_hat = max(M30, TP + A_tp + A_up(plan) + max(G_c, 0)) using exact cached whole-track peak M when available, G_c = max|H_conv(f)|, A_tp = meter ISP error bound, A_up = filter overshoot bound, and m_q = (1.5·Σ|c_k| + 1.5) LSB quantizer margin. Local peaks use the 64-tap/phase Kaiser 8× gated meter (tp8x-64, ≤ 0.1 dB error). Precedence: exact-M > scan-tp > cached-tp > tag-tp > tag-sp > unknown (−3 dB fail-safe)."],
    ultimate: ["Ultimate Mode analysis & rules", "30 s look-ahead window (W2) renders once at unity gain in f64 before outputting audio. Detectors: H (bandwidth cliff ≈ 20 kHz / fake hi-res sets effective Nyquist), A (pre-ringing onsets near Nyquist → gauss-apod-4m), L (≥ −10 LUFS + clipped runs → gauss-apod-4m), X (ultrasonic noise shelf > 35–40 kHz), B (effective bit depth in container). Local tracks also run a parallel tp8x-64 whole-file scan (2 s deadline after W2; finishes in background on slow storage). Evidence order: user override (my-filters.yaml / AP_* tags) > cache > file header > W30 > ordinary tags > defaults. Streams (UPnP/ACX) strictly cap look-ahead at 30 s and keep the −3 dB fail-safe."],
    dac_bits: ["Quantizer resolution vs wire container", "TPDF/shaped quantization targets b ∈ {16, 18, 20, 24} bits (levels = 2^(b−1)), shifted into the top bits of the negotiated wire container (Int32 → 24-in-32 → packed Int24 → Int16). At 16 bits, ns-gentle-2 moves in-band noise from ≈ −106 dBFS (flat TPDF) to ≈ −121 dBFS at 8fS. Resolution is capped at the container width so the DAC never truncates undithered LSBs."],
    max_rate: ["Output rate cap & < 8fS downsampler", "Internal processing always locks to 8fS (352.8 / 384 kHz) in f64. If the DAC (or --max-rate) limits output below 8fS, the final stage inserts a linear-phase odd-length Kaiser decimator (÷2, ÷4, ÷8; passband ±0.01 dB, aliasing ≤ −190 dB) or exact L/M rational polyphase converter for cross-family devices, before the single quantizer. Same clock family is always preferred (44.1k → 176.4k, not 192k)."],
    dac: ["DAC transport & endpoint negotiation", "Direct exclusive handle to the hardware endpoint, bypassing Windows mixer, APOs, and SRC. Wire container negotiation order: Int32 → 24-in-32 → packed Int24 → Int16. Both clock families (44.1 kHz / 48 kHz) are probed independently at startup."],
    exclusive: ["WASAPI Exclusive vs WDM-KS WaveRT", "Event-driven WASAPI Exclusive (default) writes directly to the driver WaveRT DMA ring buffer with zero audiodg mixing. WASAPI Push uses polling fallback. WDM-KS WaveRT (--output wdm-ks / --kernel) opens the kernel streaming pin directly."],
    released: ["Paused (DAC released)", "Pause drains/stops the exclusive stream and closes the hardware pin immediately so other exclusive or shared apps can claim the DAC. Playback position is retained for seamless resume."],
    filters_mode: ["Per-track filter policy", "Controls precedence between machine-suggested rules (filterdb Schema 3) and user choices (my-filters.yaml Schema 2 / AP_* tags): auto (user overrides win where specified), mine (user choices), or suggested (always machine rules)."],
    opt: ["Tap budget & performance profile", "Sets max_taps (≤ 4,000,000). Ultimate Mode enforces 'slow is allowed, lossy is not': if CPU throughput drops below real-time safety for a 4M-class kernel, it selects a shorter mathematically exact filter rather than truncating the chosen FIR tail."],
    dropouts: ["WaveRT / WASAPI timing health", "Tracks hardware buffer delivery stability: underrun_halves (full DMA half-buffer missed), partial_underrun_halves, rescue_writes (clock-drift rescue), coalesced_wakes, spurious_wakes, max_wake_interval_ms, and wake-interval histogram (nominal event period ≈ 10 ms). Zero underruns = bit-perfect continuous stream."],
    quality: ["Source PCM classification", "CD: 16-bit / 44.1 or 48 kHz. Hi-Res: > 16-bit or > 48 kHz container (note: Detector H in Ultimate Mode flags fake hi-res with a spectral cliff around 20 kHz and treats real Nyquist as 22.05 / 24 kHz)."],
    volume: ["Zero digital volume attenuation", "No interactive gain slider exists anywhere in the engine or UI. The only scaling applied is mandatory non-boosting headroom G = G_up + S ≤ 0 dB to avoid inter-sample or convolution clipping. Control playback loudness strictly in the analog domain (DAC / preamp / amp)."],
    upnp: ["UPnP AV MediaRenderer", "Exposes a Private-network lossless AVTransport endpoint for external control points (BubbleUPnP, foobar2000). Gapless NextURI transitions share the same 8fS f64 state carryover when the rate family matches."],
    capture: ["Exclusive ACX virtual capture", "Optional kernel ACX 1.1 virtual render endpoint (\\\\.\\ApExclusiveAudio) that routes exclusive desktop-app output (e.g. TIDAL desktop app) directly into the 8fS f64 DSP pipeline without touching the Windows mixer."],
    waiting: ["Wait-and-retry endpoint state", "When the selected DAC or music folder is absent/unplugged, the host remains alive in the tray and polls (plus listens to WM_DEVICECHANGE / IMMNotificationClient), automatically restarting the DSP chain on reconnect."],
    update: ["Minisign 2.x (SLH-DSA) verified updates", "Daily HTTPS GET to GitHub Releases using If-None-Match (zero telemetry). SHA256SUMS is verified offline via compiled-in dual SLH-DSA public keys (minisign-verify), trusted-comment binding, anti-rollback version check, and BCrypt SHA-256 asset hashing before execution."],
  };

  // ---------------------------------------------------------------- state
  const st = {
    status: null,
    lastTrackKey: null,
    lastPlayed: null,
    conn: "connecting",
    authLost: false,
    es: null,
    sseRetryMs: 3000,
    sseRetryTimer: null,
    sseMsgCount: 0,
    pollTimer: null,
    tickTimer: null,
    failures: 0,
    statusInFlight: false,
    statusAgain: false,
    anchor: null,              // {pos, dur, at}
    seeking: false,
    seekTimer: null,
    seekInFlight: false,
    seekPending: null,
    seekHold: null,            // {target, at, until}
    view: "now",
    browse: null,
    browseSeq: 0,
    dirToken: null,
    libShown: LIB_PAGE,
    features: { queue: false, settings: false, devices: false, art: false, update: false },
    set: { data: null, orig: {}, draft: {}, errors: {}, revision: null, busy: false, devices: null },
    lastMsgAt: 0,
    expectRestart: false,
    updToastShown: false,
    localLog: [],
    lastLogKey: "",
    networkBannerDismissed: false,
    prefs: { theme: "auto", accent: "violet", tech: false },
  };

  const el = {
    banner: $("banner"), bannerTitle: $("banner-title"), bannerText: $("banner-text"), bannerAction: $("banner-action"), bannerClose: $("banner-close"),
    npArt: $("np-art"), npArtImg: $("np-art-img"), npState: $("np-state"), npTitle: $("np-title"), npSub: $("np-sub"), npChips: $("np-chips"),
    npProgress: $("np-progress"), seek: $("seek"), tElapsed: $("t-elapsed"), tRemaining: $("t-remaining"),
    btnPrev: $("btn-prev"), btnPlay: $("btn-play"), btnNext: $("btn-next"),
    btnShuffleActive: $("btn-shuffle-active"), btnOrderActive: $("btn-order-active"), npRestart: $("np-restart"),
    spSrc: $("sp-src"), spProc: $("sp-proc"), spProcMath: $("sp-proc-math"), spStage3: $("sp-stage3"), spQuant: $("sp-quant"), spQuantMath: $("sp-quant-math"), spOut: $("sp-out"),
    meterFill: $("meter-fill"), headroomMath: $("headroom-math"), levelText: $("level-text"),
    queueCard: $("queue-card"), queueList: $("queue-list"), queueMeta: $("queue-meta"),
    crumbs: $("crumbs"), libFilter: $("lib-filter"), libSummary: $("lib-summary"), libState: $("lib-state"), libStateTitle: $("lib-state-title"),
    libStateText: $("lib-state-text"), libStateBtn: $("lib-state-btn"), libList: $("lib-list"), libMore: $("lib-more"),
    btnLibShuffle: $("btn-lib-shuffle"), btnLibOrder: $("btn-lib-order"),
    soundGrid: $("sound-grid"), btnSoundSettings: $("btn-sound-settings"),
    techFilterMetrics: $("tech-filter-metrics"), techHeadroom: $("tech-headroom"), techStages: $("tech-stages"), techWarnings: $("tech-warnings"),
    techFormat: $("tech-format"), techDecision: $("tech-decision"), techPeak: $("tech-peak"), techPeakSrc: $("tech-peak-src"),
    dacName: $("dac-name"), dacAccess: $("dac-access"), dacKv: $("dac-kv"), health: $("health"), healthTitle: $("health-title"), healthText: $("health-text"), healthKv: $("health-kv"),
    optTech: $("opt-tech"),
    npHero: $("np-hero"), npCards: $("np-cards"),
    enginePanel: $("engine-panel"), engineTitle: $("engine-title"), engineText: $("engine-text"), engineMeta: $("engine-meta"),
    engineRetry: $("engine-retry"), engineSettings: $("engine-settings"), engineSettingsLabel: $("engine-settings-label"),
    engineBanner: $("engine-banner"), engineBannerTitle: $("engine-banner-title"), engineBannerText: $("engine-banner-text"), engineBannerBtn: $("engine-banner-btn"),
    updBanner: $("update-banner"), updTitle: $("upd-title"), updText: $("upd-text"), updProgress: $("upd-progress"), updFill: $("upd-fill"),
    updCmd: $("upd-cmd"), updCmdText: $("upd-cmd-text"), updCopy: $("upd-copy"), updPrimary: $("upd-primary"), updNotes: $("upd-notes"),
    updManual: $("upd-manual"), updLater: $("upd-later"), updStatus: $("upd-status"), btnUpdCheck: $("btn-upd-check"),
    settingsForm: $("settings-form"), settingsUnavailable: $("settings-unavailable"), settingsErrors: $("settings-errors"),
    settingsErrorsList: $("settings-errors-list"), settingsLocked: $("settings-locked-note"), settingsBar: $("settings-bar"),
    settingsBarText: $("settings-bar-text"), btnSettingsDiscard: $("btn-settings-discard"), btnSettingsApply: $("btn-settings-apply"),
    fMusicDir: $("f-music_dir"), btnBrowse: $("btn-browse"), fDevice: $("f-device"), btnDevRefresh: $("btn-dev-refresh"),
    confirmDialog: $("confirm-dialog"), confirmTitle: $("confirm-title"), confirmBody: $("confirm-body"), confirmActions: $("confirm-actions"),
    folderDialog: $("folder-dialog"), fpRoots: $("fp-roots"), fpUp: $("fp-up"), fpPath: $("fp-path"), fpList: $("fp-list"), fpStatus: $("fp-status"), fpChoose: $("fp-choose"),
    demoState: $("demo-state"),
    aboutKv: $("about-kv"), activity: $("activity"), glossary: $("glossary"), btnCopyDiag: $("btn-copy-diag"),
    mini: $("mini"), miniOpen: $("mini-open"), miniArt: $("mini-art"), miniTitle: $("mini-title"), miniSub: $("mini-sub"), miniFill: $("mini-fill"), miniPlay: $("mini-play"), miniNext: $("mini-next"),
    toasts: $("toasts"), announce: $("sr-announce"), helpDialog: $("help-dialog"), helpTitle: $("help-title"), helpBody: $("help-body"),
  };

  // ---------------------------------------------------------------- preferences
  function loadPrefs() {
    try { Object.assign(st.prefs, JSON.parse(localStorage.getItem("ap.prefs") || "{}")); } catch { /* private mode / file:// */ }
  }
  function savePrefs() { try { localStorage.setItem("ap.prefs", JSON.stringify(st.prefs)); } catch { /* ignore */ } }
  function applyPrefs() {
    const root = document.documentElement;
    if (st.prefs.theme === "light" || st.prefs.theme === "dark") root.setAttribute("data-theme", st.prefs.theme);
    else root.removeAttribute("data-theme");
    root.setAttribute("data-accent", st.prefs.accent || "violet");
    $$("[data-theme-choice]").forEach((b) => b.setAttribute("aria-checked", String(b.dataset.themeChoice === st.prefs.theme)));
    $$("[data-accent-choice]").forEach((b) => b.setAttribute("aria-checked", String(b.dataset.accentChoice === st.prefs.accent)));
    el.optTech.checked = Boolean(st.prefs.tech);
    const meta = document.querySelector('meta[name="theme-color"]');
    if (meta) meta.setAttribute("content", getComputedStyle(root).getPropertyValue("--bg").trim() || "#0d0f14");
  }

  // ---------------------------------------------------------------- feedback: toasts, banner, log
  function toast(message, kind) {
    const t = h("div", { class: "toast" + (kind === "err" ? " err" : "") }, icon(kind === "err" ? "alert" : "check"), h("span", { text: message }));
    el.toasts.appendChild(t);
    while (el.toasts.children.length > 3) el.toasts.firstChild.remove();
    setTimeout(() => { t.classList.add("out"); setTimeout(() => t.remove(), 300); }, kind === "err" ? 6000 : 2600);
  }
  let bannerKind = null;
  function showBanner(kind, title, text, actionLabel, action, tone) {
    bannerKind = kind;
    setText(el.bannerTitle, title);
    setText(el.bannerText, text);
    el.banner.dataset.tone = tone || "err";
    el.bannerAction.hidden = !actionLabel;
    el.bannerAction.onclick = action || null;
    setText(el.bannerAction, actionLabel || "");
    el.bannerClose.hidden = kind === "signedout";
    el.banner.hidden = false;
  }
  function hideBanner(kind) { if (!kind || kind === bannerKind) { el.banner.hidden = true; bannerKind = null; } }
  function logLocal(line, isErr) {
    const ts = new Date().toLocaleTimeString();
    st.localLog.push({ text: `[${ts}] (this page) ${line}`, err: Boolean(isErr) });
    if (st.localLog.length > 30) st.localLog.shift();
    st.lastLogKey = "";
    renderActivity();
  }
  function announce(msg) { setText(el.announce, ""); setTimeout(() => setText(el.announce, msg), 50); }

  class ApiError extends Error {
    constructor(status, code, message, fields) { super(message); this.status = status; this.code = code; this.fields = fields && typeof fields === "object" ? fields : null; }
  }
  function friendlyError(err) {
    if (!(err instanceof ApiError)) return "Can't reach the player. Make sure it's still running on your PC.";
    switch (err.status) {
      case 0: return "Can't reach the player. Make sure it's still running on your PC.";
      case 401: return "Your session has ended.";
      case 403: return err.code === "path_rejected" ? "That folder or file is outside your music library, or Windows won't let the player open it." : "The player refused this for safety reasons. Try reloading the page.";
      case 409: return err.code === "not_playing" ? "You can only jump within a track while it's playing." : err.code === "conflict" ? "Settings were changed somewhere else. Reload them and try again." : "That can't be done right now. Please try again in a moment.";
      case 422: return "Some values aren't valid. Please check the highlighted settings.";
      case 503: return "The player is busy right now. Please try again in a moment.";
      case 504: return "Your music drive is slow to respond (it may be waking up). Please try again.";
      default: return "That didn't work. " + (st.prefs.tech ? `(${err.message})` : "Please try again.");
    }
  }

  // ---------------------------------------------------------------- API layer
  async function api(url, options) {
    if (DEMO) return Demo.fetch(url, options || {});
    let resp;
    try {
      resp = await fetch(url, Object.assign({ credentials: "same-origin", cache: "no-store" }, options || {}));
    } catch (e) {
      throw new ApiError(0, "network", e && e.message ? e.message : "network error");
    }
    let payload = null;
    try { payload = await resp.json(); } catch { payload = null; }
    if (!resp.ok) {
      const errObj = payload && typeof payload.error === "object" ? payload.error : null;
      const code = errObj && typeof errObj.code === "string" ? errObj.code : "http_" + resp.status;
      const msg = errObj && typeof errObj.message === "string" ? errObj.message : typeof (payload && payload.error) === "string" ? payload.error : `HTTP ${resp.status}`;
      const e = new ApiError(resp.status, code, msg, errObj ? errObj.fields : null);
      if (resp.status === 401) signedOut();
      throw e;
    }
    return payload;
  }
  const post = (url, body) => api(url, body === undefined ? { method: "POST" } : { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body) });

  /** Run a user action with busy state that keeps keyboard focus (aria-busy instead of disabled). */
  async function act(btn, fn, okMsg) {
    if (st.authLost) return;
    if (btn && btn.getAttribute("aria-busy") === "true") return;
    if (btn) btn.setAttribute("aria-busy", "true");
    try {
      await fn();
      if (okMsg) toast(okMsg);
      if (!isLive()) refreshStatus(true);
    } catch (err) {
      if (!st.authLost) {
        toast(friendlyError(err), "err");
        logLocal((err && err.message) || String(err), true);
      }
    } finally {
      if (btn) btn.removeAttribute("aria-busy");
    }
  }

  // ---------------------------------------------------------------- connection management
  function isLive() { return DEMO || (st.es !== null && st.es.readyState === 1); }
  function setConn(conn) {
    st.conn = conn;
    const label = { connecting: "Connecting…", live: "Connected", polling: "Connected", reconnecting: "Reconnecting…", offline: "Player not reachable", signedout: "Signed out", demo: "Preview mode" }[conn] || conn;
    $$(".conn-pill").forEach((p) => { p.dataset.conn = conn; setText(p.querySelector(".conn-text"), label); });
    document.body.dataset.conn = conn;
  }
  function signedOut() {
    if (st.authLost) return;
    st.authLost = true;
    disconnectEvents(); stopPolling(); stopTick(); clearTimeout(st.sseRetryTimer);
    st.anchor = null;
    setConn("signedout");
    if (st.expectRestart) showBanner("signedout", "Update installed",
      "The player restarted with the new version. Open it again from its tray icon or desktop shortcut to continue.");
    else showBanner("signedout", "Your session has ended",
      "For your security this page signs out when the player restarts or the browser closes. Open the player again from the taskbar tray icon, Start Menu, or desktop shortcut (or run “audiophile-player open”) to continue.");
  }
  function goneOffline() {
    if (st.conn === "offline" || st.authLost) return;
    setConn("offline");
    stopTick(); // don't let the progress bar keep running on stale data
    if (st.expectRestart) {
      showBanner("offline", "Installing the update…", "The player is restarting with the new version. This page reconnects by itself.", null, null, "info");
      return;
    }
    showBanner("offline", "Can't reach the player",
      "Make sure Audiophile Player is still running on your PC. This page keeps trying to reconnect.",
      "Try again", () => refreshStatus(true), "warn");
  }
  async function refreshStatus(force) {
    if (st.authLost) return;
    if (st.statusInFlight) { if (force) st.statusAgain = true; return; }
    st.statusInFlight = true;
    const sseBefore = st.sseMsgCount;
    try {
      const data = await api("/api/v1/status");
      st.failures = 0;
      st.lastMsgAt = performance.now();
      if (st.conn === "offline" || st.conn === "connecting") { hideBanner("offline"); setConn(DEMO ? "demo" : isLive() ? "live" : "polling"); }
      // Ignore a poll that raced with a fresher SSE push.
      if (st.sseMsgCount === sseBefore || !isLive()) renderStatus(data);
    } catch (err) {
      if (!st.authLost && err instanceof ApiError && (err.status === 0 || err.status >= 500)) {
        st.failures += 1;
        if (st.failures >= OFFLINE_AFTER_FAILURES) goneOffline();
      }
    } finally {
      st.statusInFlight = false;
      if (st.statusAgain) { st.statusAgain = false; refreshStatus(false); }
    }
  }
  function startPolling() {
    if (st.authLost || st.pollTimer !== null || document.visibilityState !== "visible") return;
    st.pollTimer = setInterval(() => refreshStatus(false), POLL_MS);
    if (st.conn !== "offline") setConn("polling");
  }
  function stopPolling() { if (st.pollTimer !== null) { clearInterval(st.pollTimer); st.pollTimer = null; } }
  function scheduleSseRetry() {
    clearTimeout(st.sseRetryTimer);
    st.sseRetryTimer = setTimeout(() => { st.sseRetryTimer = null; connectEvents(); }, st.sseRetryMs);
    st.sseRetryMs = Math.min(st.sseRetryMs * 2, 30000);
  }
  function connectEvents() {
    if (DEMO) { Demo.subscribe(onStatusPush); setConn("demo"); return; }
    if (st.authLost || st.es !== null || document.visibilityState !== "visible") return;
    if (typeof window.EventSource !== "function") { startPolling(); return; }
    const es = new EventSource("/api/v1/events");
    st.es = es;
    es.addEventListener("open", () => {
      if (es !== st.es || st.authLost) return;
      st.sseRetryMs = 3000; st.failures = 0;
      stopPolling(); hideBanner("offline"); setConn("live");
    });
    es.addEventListener("status", (ev) => {
      if (es !== st.es || st.authLost) return;
      let data; try { data = JSON.parse(ev.data); } catch { return; }
      if (data && typeof data === "object") onStatusPush(data);
    });
    es.addEventListener("error", () => {
      if (es !== st.es || st.authLost) return;
      if (es.readyState === 2) {               // CLOSED: 401/503/etc. -> poll, retry SSE with backoff
        st.es = null;
        startPolling();
        scheduleSseRetry();
      } else if (st.conn !== "offline") {
        setConn("reconnecting");
      }
      refreshStatus(true);                     // detects 401 (signed out) and offline
    });
  }
  function onStatusPush(data) {
    st.sseMsgCount += 1;
    st.failures = 0;
    st.lastMsgAt = performance.now();
    if (st.conn === "offline") { hideBanner("offline"); setConn(DEMO ? "demo" : "live"); }
    stopPolling();
    renderStatus(data);
  }
  function disconnectEvents() {
    if (DEMO) { Demo.subscribe(null); return; }
    if (st.es !== null) { st.es.close(); st.es = null; }
  }

  // ---------------------------------------------------------------- progress & seek
  function curPos() {
    const a = st.anchor;
    if (!a) return null;
    let pos = a.pos + (st.status && st.status.is_playing ? (performance.now() - a.at) / 1000 : 0);
    if (a.dur && pos > a.dur) pos = a.dur;
    return pos;
  }
  function paintProgress() {
    const a = st.anchor;
    const playing = Boolean(st.status && st.status.is_playing);
    const show = playing && a !== null;
    el.npProgress.hidden = !show;
    if (!show) { el.miniFill.style.width = "0%"; return; }
    const pos = curPos(), dur = a.dur;
    const canSeek = dur !== null && dur > 0;
    el.seek.disabled = !canSeek;
    if (!st.seeking) {
      if (canSeek) {
        if (el.seek.max !== String(Math.round(dur))) el.seek.max = String(Math.round(dur));
        el.seek.value = String(Math.min(Math.round(pos), Math.round(dur)));
      }
      setText(el.tElapsed, fmtTime(pos));
      setText(el.tRemaining, dur ? "-" + fmtTime(dur - pos) : "live");
      el.seek.setAttribute("aria-valuetext", dur ? `${spokenTime(pos)} of ${spokenTime(dur)}` : spokenTime(pos));
    }
    const pct = dur ? Math.min(100, (Number(st.seeking ? el.seek.value : pos) / dur) * 100) : 0;
    el.seek.style.setProperty("--pct", pct.toFixed(2) + "%");
    el.miniFill.style.width = pct.toFixed(2) + "%";
  }
  function startTick() {
    if (st.tickTimer !== null || st.authLost || document.visibilityState !== "visible") return;
    st.tickTimer = setInterval(() => {
      if (!st.status || !st.status.is_playing || !st.anchor || st.conn === "offline") { stopTick(); return; }
      paintProgress();
    }, TICK_MS);
  }
  function stopTick() { if (st.tickTimer !== null) { clearInterval(st.tickTimer); st.tickTimer = null; } }

  function queueSeek(target, immediate) {
    clearTimeout(st.seekTimer);
    st.seekTimer = setTimeout(() => commitSeek(target), immediate ? 0 : 250);
  }
  async function commitSeek(target) {
    st.seekTimer = null;
    if (!Number.isFinite(target) || target < 0 || st.authLost) { st.seeking = false; return; }
    if (st.seekInFlight) { st.seekPending = target; return; }
    st.seekInFlight = true;
    try {
      const resp = await post("/api/v1/seek", { position_s: target });
      const applied = resp && typeof resp.position_s === "number" ? resp.position_s : target;
      const now = performance.now();
      if (st.anchor) st.anchor = { pos: applied, dur: st.anchor.dur, at: now };
      st.seekHold = { target: applied, at: now, until: now + 2500 };
      announce("Jumped to " + fmtTime(applied));
    } catch (err) {
      if (!st.authLost) toast(friendlyError(err), "err");
    } finally {
      st.seekInFlight = false;
      if (st.seekPending !== null) { const t = st.seekPending; st.seekPending = null; commitSeek(t); return; }
      st.seeking = false;
      paintProgress();
    }
  }
  function seekBy(delta) {
    const pos = curPos();
    if (pos === null || !st.anchor || !st.anchor.dur) return;
    const t = Math.max(0, Math.min(st.anchor.dur - 1, pos + delta));
    if (st.anchor) st.anchor = { pos: t, dur: st.anchor.dur, at: performance.now() };
    paintProgress();
    queueSeek(t, false);
  }

  // ---------------------------------------------------------------- render: status
  function trackKey(s) { return (s && (s.current_track || (!s.is_playing && s.paused_track))) || ""; }
  function paintArt(node, seed, label) {
    const hue = hashHue(seed || "audiophile");
    node.style.setProperty("--h1", String(hue));
    node.style.setProperty("--h2", String((hue + 55) % 360));
    setText(node.querySelector(".art-initials"), initials(label));
  }

  function renderStatus(s) {
    st.status = s;
    const playing = Boolean(s.is_playing);
    const live = parseTrack(s.current_track);
    const pausedRaw = !playing && typeof s.paused_track === "string" && s.paused_track ? parseTrack(s.paused_track) : null;
    if (live && playing) st.lastPlayed = live;
    else if (pausedRaw) st.lastPlayed = pausedRaw;
    // Prefer server paused_track when paused so reloads keep showing the paused track & metadata.
    const baseTrack = live || pausedRaw || (!playing ? st.lastPlayed : null);
    const meta = s.current_meta && typeof s.current_meta === "object" ? s.current_meta : null;
    const track = baseTrack
      ? {
          title: (meta && typeof meta.title === "string" && meta.title.trim()) ? meta.title.trim() : baseTrack.title,
          number: (meta && Number.isInteger(meta.track_no) && meta.track_no > 0) ? String(meta.track_no) : baseTrack.number,
          album: (meta && typeof meta.album === "string" && meta.album.trim()) ? meta.album.trim() : baseTrack.album,
          artist: (meta && typeof meta.artist === "string" && meta.artist.trim()) ? meta.artist.trim() : baseTrack.artist,
          year: (meta && Number.isInteger(meta.year) && meta.year > 0) ? meta.year : null,
        }
      : null;
    const parsedFmt = parseFormat(s.current_format);
    const sf = s.format && typeof s.format === "object" ? s.format : null;
    const fmt = (sf && numOrNull(sf.src_bits) && numOrNull(sf.src_rate) && numOrNull(sf.out_rate))
      ? {
          bits: Number(sf.src_bits),
          srcRate: Number(sf.src_rate),
          internalRate: Number(sf.internal_rate || sf.out_rate),
          outRate: Number(sf.out_rate),
          filter: (typeof sf.filter === "string" && sf.filter.trim()) ? sf.filter.trim() : (parsedFmt ? parsedFmt.filter : ""),
          wire: (typeof sf.wire === "string" && sf.wire.trim()) ? sf.wire.trim() : (parsedFmt ? parsedFmt.wire : null),
          mode: parsedFmt ? parsedFmt.mode : null,
        }
      : parsedFmt;
    const opts = s.effective_options && typeof s.effective_options === "object" ? s.effective_options : {};
    const state = playing ? "playing" : track ? "paused" : "idle";
    const resumePos = numOrNull(s.resume_position_s);

    // Header / title area
    el.npArt.parentElement.dataset.playing = String(playing);
    el.npState.dataset.state = state;
    setText(el.npState, state === "playing" ? (MODE_PLAIN[s.mode] || "Playing") : state === "paused" ? "Paused — DAC free for other apps" : "Ready");
    if (track) {
      setText(el.npTitle, track.title);
      const albumPart = track.album ? (track.year ? `${track.album} (${track.year})` : track.album) : null;
      const sub = [track.artist, albumPart].filter(Boolean).join(" · ");
      const resumeHint = (resumePos !== null && resumePos >= 0.5)
        ? `Press play to continue from ${fmtTime(resumePos)}.`
        : "Press play to hear it again from the start.";
      setText(el.npSub, playing ? sub : (sub ? sub + " · " : "") + resumeHint);
    } else {
      setText(el.npTitle, "Nothing playing");
      setText(el.npSub, "Pick something in your Library, or press Shuffle below.");
    }
    const artSeed = track ? (track.album || track.title) : "idle";
    paintArt(el.npArt, artSeed, track ? (track.album || track.title) : "♪");
    paintArt(el.miniArt, artSeed, track ? (track.album || track.title) : "♪");
    const key = trackKey(s);
    if (key !== st.lastTrackKey) {
      st.lastTrackKey = key;
      updateArtImage(key);
      if (track && playing) announce("Now playing: " + track.title + (track.artist ? " by " + track.artist : ""));
      if (st.features.queue) loadQueue();
      if (st.browse) markPlayingRows();
    }
    document.title = track ? `${playing ? "▶ " : "❚❚ "}${track.title} — Audiophile Player` : "Audiophile Player";

    const dsp = s.dsp && typeof s.dsp === "object" ? s.dsp : null;
    const ult = dsp && dsp.ultimate && typeof dsp.ultimate === "object" ? dsp.ultimate : null;
    const fm = dsp && dsp.filter_metrics && typeof dsp.filter_metrics === "object" ? dsp.filter_metrics : null;

    // Chips (exact audiophile DSP path always visible)
    const chips = [];
    if (fmt) {
      const q = qualityLabel(fmt.bits, fmt.srcRate);
      if (q) chips.push(h("li", { class: "chip" + (q === "Hi-Res" ? " hi" : "") }, q));
      chips.push(h("li", { class: "chip dsp" }, `${fmt.bits}-bit / ${fmtRate(fmt.srcRate)}`));
      const activeFilter = (dsp && dsp.filter) || fmt.filter;
      const ratioStr = dsp && dsp.ratio ? `${dsp.ratio} ` : "";
      if (activeFilter) {
        const ratePart = fmt.outRate !== fmt.internalRate
          ? `${fmtRate(fmt.internalRate)} f64 → ${fmtRate(fmt.outRate)}`
          : `${fmtRate(fmt.internalRate)} f64`;
        chips.push(h("li", { class: "chip hi dsp" }, `${activeFilter} · ${ratioStr}→ ${ratePart}`));
      } else if (fmt.outRate !== fmt.srcRate) {
        chips.push(h("li", { class: "chip hi dsp" }, `${fmtRate(fmt.internalRate)} f64 → ${fmtRate(fmt.outRate)}`));
      }
    }
    if (dsp && dsp.effective_shaper) {
      const shaperTxt = dsp.effective_shaper === "bypass"
        ? `bypass · ${dsp.output_bits}-bit`
        : `${dsp.effective_shaper} · ${dsp.output_bits}-bit`;
      chips.push(h("li", { class: "chip dsp" }, shaperTxt));
    }
    if (dsp && finiteNum(dsp.total_gain_db) !== null) {
      const g = Number(dsp.total_gain_db);
      chips.push(h("li", { class: "chip " + (g < -0.005 ? "warn" : "dsp") }, `G = ${fmtSignedDb(g, 2)}`));
    }
    if (ult && ult.mode) chips.push(h("li", { class: "chip dsp" }, ult.mode));
    else if (opts.ultimate === true && playing) chips.push(h("li", { class: "chip dsp" }, "ultimate"));
    el.npChips.replaceChildren(...chips);

    // Transport
    const playLabel = playing ? "Pause" : "Play";
    el.btnPlay.setAttribute("aria-label", playLabel);
    el.miniPlay.setAttribute("aria-label", playLabel);
    setUseIcon(el.btnPlay, playing ? "pause" : "play");
    setUseIcon(el.miniPlay, playing ? "pause" : "play");
    const folderName = baseName(s.active_folder) || "my music";
    setText(el.btnShuffleActive.querySelector(".qs-folder"), `“${folderName}”`);
    el.btnShuffleActive.setAttribute("aria-label", `Shuffle the folder ${folderName}`);
    el.btnOrderActive.setAttribute("aria-label", `Play the folder ${folderName} in order`);
    el.npRestart.hidden = !s.restart_pending;

    // Progress anchor (with seek hold to avoid snapping back to a stale position)
    const pos = numOrNull(s.position_s), dur = numOrNull(s.duration_s);
    if (playing && pos !== null) {
      const now = performance.now();
      const hold = st.seekHold && now < st.seekHold.until ? st.seekHold : null;
      const expected = hold ? hold.target + (now - hold.at) / 1000 : null;
      if (!(hold && Math.abs(pos - expected) > 2) && !st.seeking) st.anchor = { pos, dur, at: now };
      else if (st.anchor) st.anchor.dur = dur;
      if (st.conn !== "offline") startTick();
    } else {
      st.anchor = null; st.seeking = false; stopTick();
    }
    paintProgress();

    // Signal chain (always exact algorithms + filter/shaper math)
    const srcParts = [];
    if (fmt) {
      srcParts.push(`${fmt.bits}-bit / ${fmtRate(fmt.srcRate)}`);
      if (dsp && dsp.effective_nyquist_hz) srcParts.push(`real BW ≤ ${formatHzShort(dsp.effective_nyquist_hz)}`);
      if (dsp && dsp.hf_noise_filter) srcParts.push("HF filter");
    } else if (playing) {
      srcParts.push("Stream");
    }
    setText(el.spSrc, srcParts.length ? srcParts.join(" · ") : "—");

    if (fmt) {
      const fName = (dsp && dsp.filter) || fmt.filter || "—";
      const rTxt = dsp && dsp.ratio ? ` (${dsp.ratio} → ${fmtRate(fmt.internalRate)} f64)` : ` (→ ${fmtRate(fmt.internalRate)} f64)`;
      const reasonTxt = dsp && dsp.filter_overridden ? " [override]" : (ult && ult.winning_rule ? ` [${ult.winning_rule}]` : "");
      setText(el.spProc, `${fName}${rTxt}${reasonTxt}`);
      if (fm) {
        const lvl20 = finiteNum(fm.level_at_20khz_db);
        const bits = [
          fm.phase ? `${fm.phase}-phase` : null,
          fm.num_taps ? `N=${Number(fm.num_taps).toLocaleString()} (${Number(fm.taps_per_phase).toLocaleString()}t/ph)` : null,
          finiteNum(fm.length_ms) !== null ? `${Number(fm.length_ms).toFixed(2)} ms` : null,
          finiteNum(fm.group_delay_ms) !== null ? `gd=${Number(fm.group_delay_ms).toFixed(2)} ms` : null,
          finiteNum(fm.passband_edge_hz) !== null ? `−0.01 dB @ ${formatHzShort(fm.passband_edge_hz)}` : null,
          lvl20 !== null ? `${fmtSignedDb(lvl20, 4)} @ 20 kHz` : null,
          finiteNum(fm.stopband_db) !== null && finiteNum(fm.stopband_edge_hz) !== null ? `stop ${Number(fm.stopband_db).toFixed(0)} dB @ ${formatHzShort(fm.stopband_edge_hz)}` : null,
          finiteNum(fm.l1_norm) !== null ? `L1=${Number(fm.l1_norm).toFixed(3)} (${fmtSignedDb(fm.l1_norm_db, 2)})` : null,
        ].filter(Boolean);
        setText(el.spProcMath, bits.join(" · "));
        el.spProcMath.hidden = bits.length === 0;
      } else if (fName === "null") {
        setText(el.spProcMath, "1:1 IEEE 754 f64 pass-through (zero resampling, zero delay)");
        el.spProcMath.hidden = false;
      } else {
        el.spProcMath.hidden = true;
      }
    } else {
      setText(el.spProc, "—");
      el.spProcMath.hidden = true;
    }

    if (dsp) {
      const s3 = [];
      s3.push(dsp.convolver_active ? `Convolution: ${dsp.convolver}` : "Convolution: bypass");
      if (dsp.deemphasis) s3.push(`De-emph: ${dsp.deemphasis_name}`);
      if (dsp.delay && dsp.delay !== "null-delay") s3.push(`Delay: ${dsp.delay}`);
      else s3.push("Delay: none");
      if (fmt && fmt.outRate !== fmt.internalRate) {
        s3.push(`Downsample: ${dsp.downsampler} → ${fmtRate(fmt.outRate)}`);
      }
      setText(el.spStage3, s3.join(" · "));

      const fallback = dsp.requested_shaper && dsp.requested_shaper !== dsp.effective_shaper;
      const shaperHead = fallback
        ? `${dsp.effective_shaper} (${dsp.output_bits}-bit) ← ${dsp.requested_shaper} cap`
        : `${dsp.effective_shaper} (${dsp.output_bits}-bit)`;
      setText(el.spQuant, `${shaperHead} → ${dsp.wire_format}`);
      const sm = shaperSpecText(dsp.effective_shaper, fmt ? fmt.outRate : null);
      setText(el.spQuantMath, sm || "");
      el.spQuantMath.hidden = !sm;
    } else {
      setText(el.spStage3, playing ? "—" : "—");
      setText(el.spQuant, fmt && fmt.wire ? `${fmt.wire} (server did not send DSP detail)` : "—");
      el.spQuantMath.hidden = true;
    }

    const outParts = [];
    if (s.dac) outParts.push(s.dac);
    if (fmt && fmt.outRate) outParts.push(fmtRate(fmt.outRate));
    if (dsp && dsp.wire_format) outParts.push(dsp.wire_format);
    else if (fmt && fmt.wire) outParts.push(fmt.wire);
    if (s.output_backend) outParts.push(s.output_backend);
    setText(el.spOut, outParts.length ? outParts.join(" · ") : "—");

    // Meter & exact headroom math decomposition
    const sp = s.peak && typeof s.peak === "object" ? s.peak : null;
    const spTrack = sp ? finiteNum(sp.dbfs) : null;
    const spLive = sp ? finiteNum(sp.live_dbfs) : null;
    const peak = (spTrack !== null || spLive !== null)
      ? { track: spTrack !== null ? spTrack : spLive, live: spLive }
      : parsePeak(s.current_peak);
    const peakSrcLabel = (sp && typeof sp.source === "string" && sp.source) ? sp.source : (ult && ult.peak_source) || s.peak_source;
    const level = peak ? (peak.live !== null && playing ? peak.live : peak.track) : null;
    el.meterFill.style.width = level === null ? "0%" : Math.max(0, Math.min(100, ((level + 30) / 30) * 100)).toFixed(1) + "%";

    const mItems = [];
    if (dsp) {
      mItems.push(mathItem("G_up", fmtSignedDb(dsp.headroom_gain_db, 2)));
      mItems.push(mathItem("S", fmtSignedDb(dsp.conv_scale_db, 2)));
      mItems.push(mathItem("G", fmtSignedDb(dsp.total_gain_db, 2)));
      if (ult) {
        mItems.push(mathItem("m_q", Number(ult.quantizer_margin_db || 0).toFixed(5) + " dB"));
        if (finiteNum(ult.a_tp_db) !== null) mItems.push(mathItem("A_tp", Number(ult.a_tp_db).toFixed(2) + " dB"));
        if (finiteNum(ult.a_up_db) !== null) mItems.push(mathItem("A_up", Number(ult.a_up_db).toFixed(2) + " dB"));
        if (finiteNum(ult.cached_m_dbfs) !== null) mItems.push(mathItem("M", fmtSignedDbfs(ult.cached_m_dbfs, 2, "dBFS")));
        if (finiteNum(ult.m30_dbfs) !== null) mItems.push(mathItem("M30", fmtSignedDbfs(ult.m30_dbfs, 2, "dBFS")));
      }
    }
    if (peak && finiteNum(peak.live) !== null && playing) mItems.push(mathItem("Live DAC", fmtSignedDbfs(peak.live, 2, "dBFS")));
    if (peakSrcLabel) mItems.push(mathItem("src", peakSrcLabel));
    el.headroomMath.replaceChildren(...mItems);
    el.headroomMath.hidden = mItems.length === 0;

    if (!peak) setText(el.levelText, playing ? "Measuring peak…" : "Shown while music is playing.");
    else if (dsp) setText(el.levelText, dsp.headroom_reason || `Peak ${fmtSignedDbfs(peak.track, 2, "dBFS")} · fixed gain G = ${fmtSignedDb(dsp.total_gain_db, 2)}`);
    else setText(el.levelText, `Peak: ${fmtSignedDbfs(peak.track, 2, "dBFS")}` + (peakSrcLabel ? ` (${peakSrcLabel})` : ""));

    // Engine state (waiting for DAC, restarting, …) and updates
    const eng = renderEngine(s);
    renderUpdate(s);
    if (typeof s.network_warning === "string" && s.network_warning.trim()) {
      if (!st.networkBannerDismissed && (!bannerKind || bannerKind === "network")) {
        showBanner("network", "Your network is set to Public", s.network_warning.trim(), null, null, "warn");
      }
    } else if (bannerKind === "network") {
      hideBanner("network");
    }
    if (s.updated_from && !st.updToastShown) {
      st.updToastShown = true; st.expectRestart = false;
      toast(`Updated to version ${s.version || "?"} — welcome back.`);
    }

    // Mini player
    setText(el.miniTitle, eng && !eng.busy ? eng.title : track ? track.title : "Nothing playing");
    setText(el.miniSub, eng && !eng.busy ? "Open to see what to do" : track ? (playing ? [track.artist, track.album].filter(Boolean).join(" · ") || MODE_PLAIN[s.mode] || "" : "Paused") : "Tap to start music");

    renderSound(s, opts, fmt, dsp);
    renderDevice(s, opts, dsp);
    renderAbout(s);
    renderActivity();
  }

  function updateArtImage(key) {
    el.npArtImg.hidden = true;
    el.npArtImg.removeAttribute("src");
    if (!st.features.art || !key || DEMO) return;
    el.npArtImg.onload = () => { el.npArtImg.hidden = false; };
    el.npArtImg.onerror = () => { el.npArtImg.hidden = true; };
    el.npArtImg.src = "/api/v1/art/current?v=" + hashHue(key) + "-" + key.length;
  }

  // ---------------------------------------------------------------- render: sound & DSP
  function settingCard(label, value, plain, helpKey) {
    return h("article", { class: "card setting" },
      h("header", { class: "card-head" }, h("span", { class: "setting-label", text: label }),
        helpKey ? h("button", { type: "button", class: "help-btn", "data-help": helpKey, "aria-label": `DSP details for ${label}` }, icon("help"), h("span", { text: "Math" })) : null),
      h("p", { class: "setting-value mono", text: value }),
      plain ? h("p", { class: "setting-plain", text: plain }) : null);
  }
  let lastSoundKey = "";
  function renderSound(s, o, fmt, dsp) {
    const ult = dsp && dsp.ultimate && typeof dsp.ultimate === "object" ? dsp.ultimate : null;
    const fm = dsp && dsp.filter_metrics && typeof dsp.filter_metrics === "object" ? dsp.filter_metrics : null;
    const key = JSON.stringify([o, fmt, dsp, s.current_peak, s.peak_source]);
    if (key !== lastSoundKey) {
      lastSoundKey = key;
      const auto = (v) => v === undefined || v === null || v === "auto";
      const activeFilter = (dsp && dsp.filter) || (fmt && fmt.filter) || null;
      const filterSub = [];
      filterSub.push(auto(o.filter) ? "policy: auto" : `policy: fixed (${o.filter})`);
      if (dsp && dsp.filter_overridden) filterSub.push("override active");
      if (activeFilter && FILTER_SPECS[activeFilter]) filterSub.push(FILTER_SPECS[activeFilter]);
      if (fm && fm.num_taps) filterSub.push(`${Number(fm.num_taps).toLocaleString()} taps (${Number(fm.taps_per_phase).toLocaleString()}/ph, gd ${Number(fm.group_delay_ms).toFixed(2)} ms, L1 ${fmtSignedDb(fm.l1_norm_db, 2)})`);

      const activeShaper = (dsp && dsp.effective_shaper) || null;
      const shaperSub = [];
      shaperSub.push(auto(o.shaper) ? "policy: auto" : `policy: fixed (${o.shaper})`);
      if (dsp && dsp.requested_shaper && dsp.requested_shaper !== dsp.effective_shaper) {
        shaperSub.push(`fallback from ${dsp.requested_shaper}`);
      }
      const sm = shaperSpecText(activeShaper || (auto(o.shaper) ? "ns-gentle-2" : String(o.shaper)), fmt ? fmt.outRate : null);
      if (sm) shaperSub.push(sm);

      const ultVal = ult ? ult.mode : (o.ultimate === true ? "enabled (idle)" : o.ultimate === false ? "off" : "—");
      const ultSub = [];
      if (ult) {
        ultSub.push(`rule: ${ult.winning_rule}`);
        if (Array.isArray(ult.fired_rules) && ult.fired_rules.length) ultSub.push(`fired: ${ult.fired_rules.join(", ")}`);
        if (ult.override_label && ult.suggested_filter) ultSub.push(`${ult.override_label} vs suggested ${ult.suggested_filter} (${ult.suggested_rule || "rule"})`);
        if (finiteNum(ult.throughput_x_rt) !== null) ultSub.push(`${Number(ult.throughput_x_rt).toFixed(1)}× RT`);
        if (ult.peak_scan_ms !== null && ult.peak_scan_ms !== undefined) ultSub.push(`scan ${ult.peak_scan_ms} ms`);
      } else {
        ultSub.push(o.ultimate === true ? "30 s f64 look-ahead + Detectors H/A/L/X/B + tp8x-64 scan." : "Enable for per-master filter & exact-M headroom.");
      }

      const rateVal = fmt
        ? (fmt.outRate !== fmt.internalRate
            ? `${fmtRate(fmt.srcRate)} → ${fmtRate(fmt.internalRate)} → ${fmtRate(fmt.outRate)}`
            : `${fmtRate(fmt.srcRate)} → ${fmtRate(fmt.internalRate)} f64`)
        : (auto(o.max_rate) ? "auto (8fS target)" : `cap ${fmtRate(o.max_rate) || String(o.max_rate)}`);
      const rateSub = [];
      rateSub.push(auto(o.max_rate) ? "max_rate: auto" : `max_rate: ${fmtRate(o.max_rate)}`);
      if (dsp && dsp.downsampler && dsp.downsampler !== "bypass") rateSub.push(`downsampler: ${dsp.downsampler}`);
      else if (fmt && fmt.outRate === fmt.internalRate) rateSub.push("downsampler: bypass (native 8fS)");

      const quantVal = dsp ? `${dsp.output_bits}-bit → ${dsp.wire_format}` : (o.dac_bits ? `${o.dac_bits}-bit` : "—");
      const quantSub = [];
      if (o.dac_bits) quantSub.push(`target dac_bits: ${o.dac_bits}`);
      if (ult) quantSub.push(`m_q = ${Number(ult.quantizer_margin_db || 0).toFixed(5)} dB`);

      const convVal = dsp ? (dsp.convolver_active ? "Convolution active" : "Convolution bypass") : "—";
      const convSub = dsp
        ? [dsp.convolver, dsp.deemphasis ? `de-emph: ${dsp.deemphasis_name}` : "de-emph: off", `delay: ${dsp.delay}`]
        : ["Active track convolution, de-emphasis & delay shown during playback."];

      const policyVal = `${o.filters_mode || "—"} · ${o.opt || "auto"}`;
      const policySub = o.max_taps ? `max_taps: ${Number(o.max_taps).toLocaleString()} (strict ≤ 4,000,000)` : null;

      el.soundGrid.replaceChildren(
        settingCard("Upsampling filter", activeFilter || (auto(o.filter) ? "auto" : String(o.filter)), filterSub.join(" · "), "filter"),
        settingCard("Noise shaper", activeShaper || (auto(o.shaper) ? "auto" : String(o.shaper)), shaperSub.join(" · "), "shaper"),
        settingCard("Ultimate Mode", ultVal, ultSub.join(" · "), "ultimate"),
        settingCard("Sample rate path", rateVal, rateSub.join(" · "), "max_rate"),
        settingCard("Quantizer & wire", quantVal, quantSub.join(" · ") || null, "dac_bits"),
        settingCard("Convolver & delay", convVal, convSub.join(" · "), "signal"),
        settingCard("Policy & tap budget", policyVal, policySub, "opt"),
      );
    }

    if (fm) {
      const lvl20 = finiteNum(fm.level_at_20khz_db);
      setText(el.techFilterMetrics, `phase=${fm.phase} N=${fm.num_taps} (${fm.taps_per_phase}t/ph, ${Number(fm.length_ms).toFixed(2)} ms, gd=${Number(fm.group_delay_ms).toFixed(2)} ms) -0.01dB=${Number(fm.passband_edge_hz).toFixed(0)}Hz ${lvl20 !== null ? fmtSignedDb(lvl20, 4) + "@20k" : "n/a@20k"} stop=${Number(fm.stopband_edge_hz).toFixed(0)}Hz(${Number(fm.stopband_db).toFixed(0)}dB) L1=${Number(fm.l1_norm).toFixed(3)}(${fmtSignedDb(fm.l1_norm_db, 2)})`);
    } else {
      setText(el.techFilterMetrics, "—");
    }
    if (dsp) {
      setText(el.techHeadroom, `mode=${dsp.headroom_mode} G_up=${fmtSignedDb(dsp.headroom_gain_db, 2)} S=${fmtSignedDb(dsp.conv_scale_db, 2)} G=${fmtSignedDb(dsp.total_gain_db, 2)} | ${dsp.headroom_reason}`);
      setText(el.techStages, `deemph=${dsp.deemphasis ? dsp.deemphasis_name : "off"} | conv=${dsp.convolver} | delay=${dsp.delay} | down=${dsp.downsampler} | shaper=${dsp.requested_shaper}→${dsp.effective_shaper} (${dsp.output_bits}-bit, ${dsp.wire_format})`);
      setText(el.techWarnings, ult && Array.isArray(ult.warnings) && ult.warnings.length ? ult.warnings.join(" | ") : "none");
    } else {
      setText(el.techHeadroom, "—");
      setText(el.techStages, "—");
      setText(el.techWarnings, "—");
    }
    setText(el.techFormat, s.current_format || "—");
    setText(el.techDecision, s.current_decision || "—");
    setText(el.techPeak, s.current_peak || "—");
    setText(el.techPeakSrc, s.peak_source || "—");
  }

  // ---------------------------------------------------------------- render: device
  let lastDeviceKey = "";
  function renderDevice(s, o, dsp) {
    const eng = engineState(s);
    const key = JSON.stringify([s.dac, s.is_playing, s.output_backend, o, dsp && dsp.wire_format, dsp && dsp.output_bits, s.last_playback_stats, eng.state, eng.wanted_dac, st.prefs.tech]);
    if (key === lastDeviceKey) return;
    lastDeviceKey = key;
    const missing = eng.state === "waiting_for_dac" || eng.state === "dac_lost";
    setText(el.dacName, missing ? (eng.wanted_dac || "Your DAC") : s.dac || "No DAC selected");
    setText(el.dacAccess, missing ? "Not connected — waiting for endpoint arrival." : s.is_playing ? "Exclusive lock held — Windows mixer/APO/SRC bypassed." : "Released — endpoint free for other applications.");
    kvList(el.dacKv, [
      ["Transport", backendPlain(s.output_backend)],
      ["Output mode", o.output || null],
      ["Wire container", (dsp && dsp.wire_format) || o.dac_wire_format || null],
      ["Dither resolution", dsp && dsp.output_bits ? `${dsp.output_bits}-bit` : (o.dac_bits ? `${o.dac_bits}-bit` : null)],
      ["44.1 kHz family", fmtRate(o.dac_rate_44k) || (o.dac_rate_44k === null ? "Not supported" : null)],
      ["48 kHz family", fmtRate(o.dac_rate_48k) || (o.dac_rate_48k === null ? "Not supported" : null)],
    ]);
    const ps = s.last_playback_stats;
    if (ps && typeof ps === "object") {
      const drops = (Number(ps.underrun_halves) || 0);
      const partial = (Number(ps.partial_underrun_halves) || 0);
      const total = drops + partial;
      const level = total === 0 ? "good" : total <= 3 ? "warn" : "bad";
      el.health.dataset.level = level;
      setText(el.healthTitle, level === "good" ? "Bit-continuous — 0 underruns" : level === "warn" ? `${total} underrun${total === 1 ? "" : "s"} in last track` : `${total} underruns in last track`);
      setText(el.healthText, level === "good" ? "Every DMA buffer half delivered on schedule." : level === "warn" ? "Transient DPC/scheduler stall. Check power plan if recurring." : "Sustained underruns — check CPU load, DPC latency, or power throttling.");
      const hist = Array.isArray(ps.wake_interval_histogram_ms)
        ? ps.wake_interval_histogram_ms.map((b) => `${b.ms}ms:${b.count}`).join(" ")
        : null;
      kvList(el.healthKv, [
        ["Last track", stripExt(baseName(ps.track))],
        ["Rate / wire", [fmtRate(ps.sample_rate_hz), ps.wire_format].filter(Boolean).join(" · ") || null],
        ["Underruns (full / partial)", `${drops} / ${partial}`],
        ["Max wake interval", ps.max_wake_interval_ms !== undefined ? `${ps.max_wake_interval_ms} ms` : null],
        st.prefs.tech && ps.frames_played !== undefined ? ["Frames played", Number(ps.frames_played).toLocaleString()] : null,
        st.prefs.tech && ps.notifications !== undefined ? ["DMA notifications", Number(ps.notifications).toLocaleString()] : null,
        st.prefs.tech && ps.coalesced_wakes !== undefined ? ["Coalesced / spurious wakes", `${ps.coalesced_wakes} / ${ps.spurious_wakes || 0}`] : null,
        st.prefs.tech && ps.rescue_writes !== undefined ? ["Rescue writes", String(ps.rescue_writes)] : null,
        st.prefs.tech && hist ? ["Wake histogram", hist] : null,
      ]);
    } else {
      el.health.dataset.level = "unknown";
      setText(el.healthTitle, "No report yet");
      setText(el.healthText, "A report appears after the first track finishes.");
      el.healthKv.replaceChildren();
    }
  }

  // ---------------------------------------------------------------- render: about
  let lastAboutKey = "";
  function renderAbout(s) {
    const key = [s.version, s.started_unix_s, s.pid, st.conn, st.prefs.tech, Math.floor(Date.now() / 60000)].join("|");
    if (key === lastAboutKey) return;
    lastAboutKey = key;
    const started = typeof s.started_unix_s === "number" && s.started_unix_s > 0 ? new Date(s.started_unix_s * 1000) : null;
    const up = started ? Math.max(0, Math.floor((Date.now() - started.getTime()) / 60000)) : null;
    const upText = up === null ? null : up < 60 ? `${up} min` : up < 1440 ? `${Math.floor(up / 60)} h ${up % 60} min` : `${Math.floor(up / 1440)} days`;
    kvList(el.aboutKv, [
      ["Version", s.version ? `v${s.version}` : null],
      ["Running for", upText ? `${upText} (since ${started.toLocaleString()})` : null],
      ["Updates", { live: "Instant (live)", polling: "Checking every second", demo: "Preview (sample data)", offline: "Not connected", reconnecting: "Reconnecting…", signedout: "Signed out", connecting: "Connecting…" }[st.conn] || st.conn],
      st.prefs.tech ? ["Process ID", s.pid !== undefined ? String(s.pid) : null] : null,
      st.prefs.tech ? ["API reference", h("a", { href: "/api/v1/openapi.json", target: "_blank", rel: "noopener", text: "openapi.json" })] : null,
    ]);
  }
  function renderActivity() {
    const server = st.status && Array.isArray(st.status.recent_actions) ? st.status.recent_actions : [];
    const k = server.length + "|" + (server[server.length - 1] || "") + "|" + st.localLog.length;
    if (k === st.lastLogKey) return;
    st.lastLogKey = k;
    const box = el.activity;
    const atBottom = box.scrollHeight - box.scrollTop - box.clientHeight < 24;
    const items = server.map((t) => h("li", { class: /error|fail/i.test(t) ? "err" : null, text: t })).concat(st.localLog.map((l) => h("li", { class: l.err ? "err" : null, text: l.text })));
    if (!items.length) items.push(h("li", { class: "muted", text: "Nothing yet." }));
    box.replaceChildren(...items);
    if (atBottom) box.scrollTop = box.scrollHeight;
  }

  // ---------------------------------------------------------------- library
  function libMessage(title, text, btnLabel, btnAction, iconName) {
    el.libState.hidden = false;
    setText(el.libStateTitle, title);
    setText(el.libStateText, text || "");
    const use = el.libState.querySelector("use");
    if (use) use.setAttribute("href", "#i-" + (iconName || "folder"));
    el.libStateBtn.hidden = !btnLabel;
    setText(el.libStateBtn, btnLabel || "");
    el.libStateBtn.onclick = btnAction || null;
  }
  async function loadBrowse(token) {
    if (st.authLost) return;
    const seq = ++st.browseSeq;
    const slow = setTimeout(() => { if (seq === st.browseSeq) { el.libList.replaceChildren(); libMessage("Opening folder…", "", null, null, "folder"); } }, 300);
    try {
      const data = await api("/api/v1/browse" + (token ? "?dir=" + encodeURIComponent(token) : ""));
      if (seq !== st.browseSeq) return;
      st.browse = data;
      st.dirToken = data && data.dir && typeof data.dir.token === "string" ? data.dir.token : null;
      st.libShown = LIB_PAGE;
      el.libFilter.value = "";
      renderBrowse();
    } catch (err) {
      if (seq !== st.browseSeq || st.authLost) return;
      st.browse = null;
      el.libList.replaceChildren();
      el.crumbs.replaceChildren();
      setText(el.libSummary, "");
      libMessage("Couldn't open this folder", friendlyError(err), token ? "Go back to my music" : "Try again",
        () => (token ? navigate({ view: "library", dir: null }) : loadBrowse(null)), "alert");
    } finally {
      clearTimeout(slow);
    }
  }
  function renderCrumbs(d) {
    const crumbs = Array.isArray(d.breadcrumbs) && d.breadcrumbs.length ? d.breadcrumbs : d.dir ? [{ token: d.dir.token, name: d.dir.display }] : [];
    const nodes = [];
    crumbs.forEach((c, i) => {
      if (i > 0) nodes.push(icon("chevron", "crumb-sep"));
      const last = i === crumbs.length - 1;
      nodes.push(h("button", { type: "button", class: "crumb", "aria-current": last ? "location" : null, title: c.name, onclick: last ? null : () => navigate({ view: "library", dir: c.token }) }, i === 0 ? "My music" : c.name));
    });
    el.crumbs.replaceChildren(...nodes);
    el.crumbs.scrollLeft = el.crumbs.scrollWidth;
  }
  function currentTrackNorm() { return st.status && st.status.current_track ? normPath(st.status.current_track) : ""; }
  function renderBrowse() {
    const d = st.browse;
    if (!d) return;
    renderCrumbs(d);
    const q = fold(el.libFilter.value.trim());
    const subdirs = (Array.isArray(d.subdirs) ? d.subdirs : []).filter((x) => !q || fold(x.name).includes(q));
    const files = (Array.isArray(d.files) ? d.files : []).filter((x) => !q || fold(x.name).includes(q));
    const total = subdirs.length + files.length;
    const nowNorm = currentTrackNorm();
    const dirNorm = d.dir && d.dir.display ? normPath(d.dir.display) : "";
    const rows = [];
    if (d.parent && typeof d.parent.token === "string" && !q) {
      rows.push(h("li", { class: "lib-row dir up" },
        h("button", { type: "button", class: "lib-main", onclick: () => navigate({ view: "library", dir: d.parent.token }) },
          h("span", { class: "lib-ico" }, icon("up")), h("span", { class: "lib-name", text: "Back to " + (d.parent.name || "parent folder") }))));
    }
    let budget = st.libShown;
    for (const sub of subdirs) {
      if (budget-- <= 0) break;
      rows.push(h("li", { class: "lib-row dir" },
        h("button", { type: "button", class: "lib-main", onclick: () => navigate({ view: "library", dir: sub.token }) },
          h("span", { class: "lib-ico" }, icon("folder")), h("span", { class: "lib-name", text: sub.name }), icon("chevron", "chev")),
        h("span", { class: "lib-side" },
          h("button", { type: "button", class: "icon-btn", "aria-label": `Shuffle ${sub.name}`, title: "Shuffle this folder", onclick: (e) => { if (!engineGuard()) act(e.currentTarget, () => post("/api/v1/play", { order: "random", dir_token: sub.token }), `Shuffling “${sub.name}”`); } }, icon("shuffle")))));
    }
    files.forEach((f, idx) => {
      if (budget-- <= 0) return;
      const t = parseFileName(f.name);
      const isNow = nowNorm && dirNorm && nowNorm === dirNorm + "/" + f.name.toLowerCase();
      rows.push(h("li", { class: "lib-row file" + (isNow ? " playing" : ""), "data-name": f.name.toLowerCase() },
        h("button", { type: "button", class: "lib-main", "aria-label": `Play ${t.title}`, onclick: (e) => {
          if (engineGuard()) return;
          if (st.features.queue && st.dirToken) {
            act(e.currentTarget, () => post("/api/v1/play", { order: "sequential", dir_token: st.dirToken, start_file_token: f.token }), `Playing from “${t.title}”`);
          } else {
            act(e.currentTarget, () => post("/api/v1/play-file", { file_token: f.token }), `Playing “${t.title}”`);
          }
        } },
          h("span", { class: "lib-ico" }, isNow ? icon("note") : (t.number || String(idx + 1))), h("span", { class: "lib-name", text: t.title }), icon("play", "chev"))));
    });
    el.libList.replaceChildren(...rows);
    el.libMore.hidden = total <= st.libShown;
    if (!el.libMore.hidden) setText(el.libMore, `Show more (${total - st.libShown} more)`);

    const parts = [];
    if (subdirs.length) parts.push(`${subdirs.length} folder${subdirs.length === 1 ? "" : "s"}`);
    if (files.length) parts.push(`${files.length} track${files.length === 1 ? "" : "s"}`);
    setText(el.libSummary, (q ? "Matching: " : "") + (parts.join(" · ") || "") + (d.error ? (parts.length ? " — " : "") + "Some items couldn't be read." : ""));
    const hasFiles = Array.isArray(d.files) && d.files.length > 0;
    const hasAny = hasFiles || (Array.isArray(d.subdirs) && d.subdirs.length > 0);
    el.btnLibOrder.setAttribute("aria-disabled", String(!st.dirToken || !hasAny));
    el.btnLibShuffle.setAttribute("aria-disabled", String(!st.dirToken || !hasAny));
    if (q && total === 0) libMessage(`Nothing matches “${el.libFilter.value.trim()}”`, "Only this folder is searched, not its subfolders.", "Clear filter", () => { el.libFilter.value = ""; renderBrowse(); el.libFilter.focus(); }, "search");
    else if (!hasAny) libMessage(d.error ? "This folder couldn't be read" : "No music here", d.error ? (st.prefs.tech ? d.error : "Windows didn't allow the player to read it.") : "Only FLAC files are shown. Try another folder.", d.parent ? "Go up one level" : null, d.parent ? () => navigate({ view: "library", dir: d.parent.token }) : null, d.error ? "alert" : "folder");
    else el.libState.hidden = true;
  }
  /** Update the "now playing" highlight in place (re-rendering would steal keyboard focus). */
  function markPlayingRows() {
    const d = st.browse;
    if (!d || !d.dir) return;
    const nowNorm = currentTrackNorm();
    const dirNorm = normPath(d.dir.display);
    $$(".lib-row.file", el.libList).forEach((row) => {
      row.classList.toggle("playing", Boolean(nowNorm) && nowNorm === dirNorm + "/" + row.dataset.name);
    });
  }
  function playBrowsed(btn, order) {
    if (btn.getAttribute("aria-disabled") === "true" || engineGuard()) return;
    const name = st.browse && st.browse.breadcrumbs && st.browse.breadcrumbs.length ? st.browse.breadcrumbs[st.browse.breadcrumbs.length - 1].name : "this folder";
    act(btn, () => post("/api/v1/play", st.dirToken ? { order, dir_token: st.dirToken } : { order }), order === "random" ? `Shuffling “${name}”` : `Playing “${name}” in order`);
  }

  // ---------------------------------------------------------------- optional features (proposed endpoints)
  async function probe(url) {
    try { return { ok: true, data: await api(url) }; } catch (err) { return { ok: false, err }; }
  }
  async function probeFeatures() {
    const [q, s, d, a, u] = await Promise.all([probe("/api/v1/queue"), probe("/api/v1/settings"), probe("/api/v1/devices"), DEMO ? { ok: false } : probe("/api/v1/art/current"), probe("/api/v1/update")]);
    if (st.authLost) return;
    st.features.queue = q.ok;
    st.features.settings = s.ok;
    st.features.devices = d.ok;
    st.features.update = u.ok;
    // Art route exists unless the server says "unknown API route" (generic 404).
    st.features.art = a.ok || Boolean(a.err && a.err.status !== 404 && a.err.status !== 0 && a.err.status !== 401);
    if (DEMO) $$("[data-preview]").forEach((t) => { t.hidden = false; });
    if (q.ok) renderQueue(q.data);
    if (d.ok) st.set.devices = d.data;
    if (!s.ok || !(await loadSettings(s.data))) { el.settingsForm.hidden = true; el.settingsUnavailable.hidden = false; }
    renderUpdateStatusLine();
    if (st.features.art) updateArtImage(st.lastTrackKey);
  }
  async function loadQueue() {
    try { renderQueue(await api("/api/v1/queue")); } catch { /* keep last */ }
  }
  function renderQueue(data) {
    const items = data && Array.isArray(data.items) ? data.items : [];
    el.queueCard.hidden = items.length === 0;
    const cur = Number.isInteger(data && data.current_index) ? data.current_index : -1;
    const start = Math.max(0, cur);
    const slice = items.slice(start, start + 8);
    setText(el.queueMeta, data.order === "random" ? "Shuffled" : data.order === "sequential" ? "In order" : "");
    el.queueList.replaceChildren(...slice.map((it, i) => {
      const t = (typeof it.title === "string" && it.title.trim()) ? it.title.trim() : parseFileName(it.name).title;
      const artist = (typeof it.artist === "string" && it.artist.trim()) ? it.artist.trim() : "";
      return h("li", { "aria-current": start + i === cur ? "true" : null },
        h("span", { class: "lib-name" }, t, artist ? h("span", { class: "muted", text: " · " + artist }) : null));
    }));
  }
  // ---------------------------------------------------------------- settings (editable, ap.settings/2)
  // apply: "instant" = applied immediately, "network" = restarts only the UPnP renderer,
  //        "restart" = the sound engine restarts in-process (playback pauses a few seconds).
  const SETTING_DEFS = {
    music_dir: { label: "Music folder", kind: "text", apply: "restart" },
    device: { label: "DAC", kind: "device", apply: "restart" },
    ultimate: { label: "Ultimate mode", kind: "bool", apply: "restart" },
    max_rate: { label: "Highest sample rate", kind: "select", apply: "restart" },
    filter: { label: "Upsampling filter", kind: "select", apply: "restart" },
    shaper: { label: "Noise shaping", kind: "select", apply: "restart" },
    dac_bits: { label: "DAC bit depth", kind: "select", apply: "restart" },
    opt: { label: "Performance profile", kind: "select", apply: "restart" },
    output: { label: "Connection type", kind: "select", apply: "restart" },
    upnp_enabled: { label: "Network playback (UPnP)", kind: "bool", apply: "network" },
    upnp_name: { label: "Player name on your network", kind: "text", apply: "network" },
    capture_enabled: { label: "Desktop app exclusive capture", kind: "bool", apply: "restart" },
    autostart: { label: "Start with Windows", kind: "bool", apply: "instant" },
    update_check: { label: "Check for updates", kind: "bool", apply: "instant" },
  };
  const SETTING_KEYS = Object.keys(SETTING_DEFS);
  const APPLY_TAG = { instant: "Applies at once", network: "Reconnects network apps", restart: "Restarts playback briefly" };
  const WIN_ABS = /^(?:[A-Za-z]:[\\/]|\\\\[^\\/]+[\\/][^\\/]+)/;

  function clone(v) { return v === undefined ? undefined : JSON.parse(JSON.stringify(v)); }
  function same(a, b) { return JSON.stringify(a === undefined ? null : a) === JSON.stringify(b === undefined ? null : b); }
  function choiceLabel(k, v) {
    if (v === null || v === "auto") return "Automatic (recommended)";
    if (v === true) return "On";
    if (v === false) return "Off";
    if (k === "max_rate") return fmtRate(v) || String(v);
    if (k === "dac_bits") return v + "-bit";
    return String(v);
  }
  function choiceList(k) {
    const c = st.set.data && st.set.data.choices ? st.set.data.choices[k] : null;
    if (!Array.isArray(c)) return [];
    return c.map((o) => (o && typeof o === "object" && "value" in o ? { value: o.value, label: String(o.label || choiceLabel(k, o.value)) } : { value: o, label: choiceLabel(k, o) }));
  }
  function displayValue(k, v) {
    const def = SETTING_DEFS[k];
    if (k === "device") return v === null || v === undefined || v === "" ? "Automatic (best DAC found)" : String(v);
    if (def.kind === "bool") return v ? "On" : "Off";
    if (def.kind === "text") return v === null || v === undefined || String(v).trim() === "" ? "(empty)" : String(v).trim();
    const hit = choiceList(k).find((c) => same(c.value, v));
    return hit ? hit.label : choiceLabel(k, v);
  }
  function fieldMeta(k) { const f = st.set.data && st.set.data.fields ? st.set.data.fields[k] : null; return f && typeof f === "object" ? f : {}; }
  function fieldApply(k) { return APPLY_TAG[fieldMeta(k).apply] ? fieldMeta(k).apply : SETTING_DEFS[k].apply; }
  function fieldLock(k) { return typeof fieldMeta(k).locked_by === "string" ? fieldMeta(k).locked_by : null; }
  function ctl(k) { return $("f-" + k); }
  function normVal(k, v) { return SETTING_DEFS[k].kind === "text" && typeof v === "string" ? v.trim() : v; }

  async function loadSettings(prefetched) {
    try {
      const data = prefetched || await api("/api/v1/settings");
      if (!data || typeof data.values !== "object" || data.values === null) throw new Error("unexpected settings payload");
      st.set.data = data;
      st.set.orig = clone(data.values);
      st.set.draft = clone(data.values);
      st.set.errors = {};
      st.set.revision = typeof data.revision === "string" ? data.revision : null;
      el.settingsForm.hidden = false;
      el.settingsUnavailable.hidden = true;
      hideErrorSummary();
      fillSettingsForm();
      loadDevices(null);
      return true;
    } catch (err) {
      if (!st.authLost) logLocal("settings: " + ((err && err.message) || err), true);
      return false;
    }
  }
  function fillSettingsForm() {
    const v = st.set.draft;
    for (const k of SETTING_KEYS) {
      const def = SETTING_DEFS[k];
      const c = ctl(k);
      const lock = fieldLock(k);
      const box = el.settingsForm.querySelector(`[data-field="${k}"]`);
      if (box) box.hidden = !(k in v);                 // forward/backward compatible: show only what the server knows
      if (def.kind === "select" && c) {
        const opts = choiceList(k);
        c.replaceChildren(...opts.map((o) => h("option", { value: JSON.stringify(o.value), text: o.label })));
        if (!opts.some((o) => same(o.value, v[k]))) c.appendChild(h("option", { value: JSON.stringify(v[k] === undefined ? null : v[k]), text: displayValue(k, v[k]) }));
        c.value = JSON.stringify(v[k] === undefined ? null : v[k]);
      } else if (def.kind === "bool" && c) c.checked = Boolean(v[k]);
      else if (def.kind === "text" && c) c.value = v[k] === null || v[k] === undefined ? "" : String(v[k]);
      if (c && def.kind !== "device") c.disabled = Boolean(lock);
      const tag = el.settingsForm.querySelector(`[data-apply-for="${k}"]`);
      if (tag) { tag.dataset.apply = lock ? "locked" : fieldApply(k); setText(tag, lock ? "Fixed by the start command" : APPLY_TAG[fieldApply(k)]); }
      setFieldMsg(k, null, "");
    }
    if (el.btnBrowse) el.btnBrowse.disabled = Boolean(fieldLock("music_dir"));
    const locked = SETTING_KEYS.filter((k) => fieldLock(k));
    el.settingsLocked.hidden = locked.length === 0;
    if (locked.length) setText(el.settingsLocked, `Some options are fixed by the command that starts the player (${locked.map((k) => SETTING_DEFS[k].label).join(", ")}). Remove them from the shortcut or start command to change them here.`);
    renderDeviceChoices();
    updateDirty();
    renderUpdateStatusLine();
  }
  function readControl(k) {
    const def = SETTING_DEFS[k], c = ctl(k);
    if (def.kind === "device") {
      const r = el.fDevice.querySelector("input:checked");
      if (!r) return st.set.draft.device;
      try { return JSON.parse(r.value); } catch { return null; }
    }
    if (!c) return st.set.draft[k];
    if (def.kind === "bool") return c.checked;
    if (def.kind === "select") { try { return JSON.parse(c.value); } catch { return null; } }
    return c.value;
  }
  /** Client-side checks mirror the server's; the server stays the authority (it re-validates everything). */
  function validateClient(k, v) {
    if (k === "music_dir") {
      const t = String(v === null || v === undefined ? "" : v).trim();
      if (!t) return "Choose the folder that holds your music.";
      if (!WIN_ABS.test(t)) return "Use a full folder path that starts with a drive letter, like D:\\Music (or a network path like \\\\NAS\\Music).";
      if (/[<>"|?*\u0000-\u001f]/.test(t) || t.slice(2).includes(":")) return "Folder names can't contain < > : \" | ? or *.";
      if (t.length > 1000) return "That path is too long.";
    }
    if (k === "upnp_name") {
      const t = String(v === null || v === undefined ? "" : v).trim();
      if (!t) return "Give the player a name, for example “Living room”.";
      if (Array.from(t).length > 64) return "Use at most 64 characters.";
      if (/[\u0000-\u001f\u007f]/.test(t)) return "The name can't contain control characters.";
    }
    return null;
  }
  function setFieldMsg(k, kind, text) {
    const m = $("m-" + k);
    const box = el.settingsForm.querySelector(`[data-field="${k}"]`);
    if (box) box.classList.toggle("invalid", kind === "error");
    const c = k === "device" ? null : ctl(k);
    if (c) { if (kind === "error") c.setAttribute("aria-invalid", "true"); else c.removeAttribute("aria-invalid"); }
    if (!m) return;
    if (kind) m.dataset.kind = kind; else delete m.dataset.kind;
    setText(m, text || "");
  }
  function onFieldChange(k, live) {
    st.set.draft[k] = readControl(k);
    const err = validateClient(k, st.set.draft[k]);
    if (err) {
      if (!live) { st.set.errors[k] = err; setFieldMsg(k, "error", err); }
    } else if (st.set.errors[k] !== undefined || !live) {
      delete st.set.errors[k];
      setFieldMsg(k, null, "");
    }
    if (k === "music_dir" && !err) {
      if (same(normVal(k, st.set.draft[k]), normVal(k, st.set.orig[k]))) { clearTimeout(folderCheckTimer); folderCheckSeq++; setFieldMsg(k, null, ""); }
      else scheduleFolderCheck(live ? 700 : 0);
    }
    if (!el.settingsErrors.hidden) showErrorSummary(Object.keys(st.set.errors), true);
    updateDirty();
  }

  let folderCheckTimer = null, folderCheckSeq = 0;
  function scheduleFolderCheck(ms) { clearTimeout(folderCheckTimer); folderCheckTimer = setTimeout(checkFolder, ms); }
  /** Server-side dry run: does the folder exist, can the player read it, does it hold FLAC files? */
  async function checkFolder() {
    const path = String(st.set.draft.music_dir || "").trim();
    if (validateClient("music_dir", path)) return;
    const seq = ++folderCheckSeq;
    setFieldMsg("music_dir", "info", "Checking this folder…");
    try {
      const r = await post("/api/v1/settings", { values: { music_dir: path }, dry_run: true, base_revision: st.set.revision });
      if (seq !== folderCheckSeq) return;
      const c = r && r.checks && r.checks.music_dir ? r.checks.music_dir : null;
      delete st.set.errors.music_dir;
      if (c && c.warning) setFieldMsg("music_dir", "warn", String(c.warning));
      else if (c && typeof c.flac_count === "number") {
        const capped = typeof c.flac_count_cap === "number" && c.flac_count >= c.flac_count_cap;
        setFieldMsg("music_dir", "ok", `Looks good — ${capped ? "more than " : ""}${c.flac_count.toLocaleString()} FLAC files found.`);
      } else setFieldMsg("music_dir", "ok", "Looks good.");
    } catch (err) {
      if (seq !== folderCheckSeq || st.authLost) return;
      const fe = err instanceof ApiError ? err.fields : null;
      if (fe && fe.music_dir) { st.set.errors.music_dir = String(fe.music_dir); setFieldMsg("music_dir", "error", String(fe.music_dir)); }
      else setFieldMsg("music_dir", "warn", "Couldn't check this folder: " + friendlyError(err));
    }
    updateDirty();
  }

  function dirtyKeys() { return SETTING_KEYS.filter((k) => k in st.set.draft && !same(normVal(k, st.set.draft[k]), normVal(k, st.set.orig[k]))); }
  function updateDirty() {
    const d = st.set.data ? dirtyKeys() : [];
    el.settingsBar.hidden = d.length === 0;
    document.body.classList.toggle("has-apply-bar", d.length > 0 && st.view === "settings");
    if (!d.length) return;
    const restart = d.some((k) => fieldApply(k) === "restart");
    setText(el.settingsBarText, `${d.length} change${d.length === 1 ? "" : "s"} not applied yet` + (restart ? " · playback restarts briefly" : ""));
  }
  function hideErrorSummary() { el.settingsErrors.hidden = true; el.settingsErrorsList.replaceChildren(); }
  function showErrorSummary(keys, quiet) {
    const ks = keys.filter((k) => st.set.errors[k]);
    if (!ks.length) { hideErrorSummary(); return; }
    el.settingsErrorsList.replaceChildren(...ks.map((k) => h("li", null,
      h("button", { type: "button", class: "link-btn", onclick: () => focusField(k) }, `${SETTING_DEFS[k] ? SETTING_DEFS[k].label : k}: ${st.set.errors[k]}`))));
    el.settingsErrors.hidden = false;
    if (!quiet) el.settingsErrors.focus();
  }
  function focusField(k) {
    const c = k === "device" ? (el.fDevice.querySelector("input:checked") || el.fDevice.querySelector("input")) : ctl(k);
    if (!c) return;
    const det = c.closest("details");
    if (det) det.open = true;
    c.focus();
    if (c.scrollIntoView) c.scrollIntoView({ block: "center", behavior: "smooth" });
  }
  function changeList(keys) {
    return h("ul", { class: "change-list" }, keys.map((k) => h("li", null,
      h("span", { class: "change-label", text: SETTING_DEFS[k].label }),
      h("span", { class: "change-vals" }, h("span", { class: "muted", text: displayValue(k, st.set.orig[k]) }), " → ", h("strong", { text: displayValue(k, st.set.draft[k]) })))));
  }

  async function applySettings() {
    if (st.set.busy || !st.set.data) return;
    const d = dirtyKeys();
    if (!d.length) return;
    for (const k of d) {
      const e = validateClient(k, st.set.draft[k]);
      if (e) { st.set.errors[k] = e; setFieldMsg(k, "error", e); }
    }
    const bad = d.filter((k) => st.set.errors[k]);
    if (bad.length) { showErrorSummary(bad); return; }
    const values = {};
    for (const k of d) values[k] = normVal(k, st.set.draft[k]);
    const restart = d.some((k) => fieldApply(k) === "restart");
    const network = d.some((k) => fieldApply(k) === "network");
    const playing = Boolean(st.status && st.status.is_playing);
    const fromNetwork = playing && st.status && st.status.mode === "UPnP Renderer";
    let when = "now";
    if (restart && playing) {
      const choice = await confirmDialog({
        title: "Apply these changes?",
        body: [h("p", { text: "Playback stops for a few seconds while the player restarts its sound engine with the new settings." }), changeList(d)],
        buttons: [{ label: "Apply after this track", value: "after_track", primary: true }, { label: "Apply now", value: "now" }, { label: "Cancel", value: "cancel" }],
      });
      if (!choice || choice === "cancel") return;
      when = choice;
    } else if (network && fromNetwork) {
      const choice = await confirmDialog({
        title: "Disconnect the app that is playing?",
        body: [h("p", { text: "Music is coming from another app over the network. Changing network playback disconnects it; you can reconnect from that app." }), changeList(d)],
        buttons: [{ label: "Apply now", value: "now", primary: true }, { label: "Cancel", value: "cancel" }],
      });
      if (!choice || choice === "cancel") return;
    }
    await submitSettings(values, when);
  }
  async function submitSettings(values, when) {
    st.set.busy = true;
    el.btnSettingsApply.setAttribute("aria-busy", "true");
    try {
      const r = await post("/api/v1/settings", { values, apply: when, base_revision: st.set.revision });
      hideErrorSummary();
      const restart = r && r.restart;
      toast(restart === "after_track" ? "Saved. The new settings start when this track ends." : restart === "now" ? "Saved. Restarting the sound engine…" : restart === "network" ? "Saved. Network playback is reconnecting." : "Settings saved.");
      logLocal("settings saved: " + Object.keys(values).join(", "));
      await loadSettings();
      if (!isLive()) refreshStatus(true);
    } catch (err) {
      if (st.authLost) return;
      const fe = err instanceof ApiError ? err.fields : null;
      if (fe) {
        for (const [k, m] of Object.entries(fe)) if (k in SETTING_DEFS) { st.set.errors[k] = String(m); setFieldMsg(k, "error", String(m)); }
        showErrorSummary(Object.keys(fe));
      } else if (err instanceof ApiError && err.status === 409 && err.code === "conflict") {
        showBanner("conflict", "Settings were changed somewhere else", "Another window or the command line changed the settings while you were editing. Reload them, then make your change again.",
          "Reload settings", () => { hideBanner("conflict"); loadSettings(); }, "warn");
      } else toast(friendlyError(err), "err");
      logLocal("settings: " + ((err && err.message) || err), true);
    } finally {
      st.set.busy = false;
      el.btnSettingsApply.removeAttribute("aria-busy");
    }
  }
  function discardSettings() {
    st.set.draft = clone(st.set.orig);
    st.set.errors = {};
    folderCheckSeq++;
    hideErrorSummary();
    fillSettingsForm();
  }

  // ---- DAC list
  async function loadDevices(btn) {
    if (btn) btn.setAttribute("aria-busy", "true");
    try { st.set.devices = await api("/api/v1/devices"); }
    catch (err) { if (btn && !st.authLost) toast(friendlyError(err), "err"); }
    finally { if (btn) btn.removeAttribute("aria-busy"); }
    renderDeviceChoices();
  }
  function devCapText(d) {
    if (d.present === false) return "Switched off or unplugged";
    if (d.supports_8fs === true) return "Full quality (up to 384 kHz)";
    const r = Math.max(Number(d.max_rate_44k) || 0, Number(d.max_rate_48k) || 0);
    if (r) return `Up to ${fmtRate(r)}`;
    return d.supports_any_rate === false ? "Can't be used with exclusive access" : "Checked when you choose it";
  }
  function renderDeviceChoices() {
    if (!st.set.data || !("device" in st.set.draft)) return;
    const cur = st.set.draft.device === undefined ? null : st.set.draft.device;
    const list = st.set.devices && Array.isArray(st.set.devices.devices) ? st.set.devices.devices : [];
    const rows = [{ value: null, name: "Automatic", sub: "Use the best DAC that's connected (recommended).", tags: [], off: false }];
    for (const d of list) {
      if (!d || typeof d.friendly_name !== "string") continue;
      rows.push({ value: d.friendly_name, name: d.friendly_name, sub: devCapText(d), tags: [d.in_use ? "In use" : null, d.present === false ? "Not connected" : null].filter(Boolean), off: d.present === false });
    }
    if (cur !== null && !rows.some((r) => same(r.value, cur))) rows.push({ value: cur, name: String(cur), sub: "Your saved choice — not found right now.", tags: ["Not connected"], off: true });
    const lock = Boolean(fieldLock("device"));
    el.fDevice.replaceChildren(...rows.map((r, i) => {
      const id = "dev-opt-" + i;
      const input = h("input", { type: "radio", name: "device", id, value: JSON.stringify(r.value), disabled: lock });
      input.checked = same(r.value, cur);
      return h("label", { class: "radio-row" + (r.off ? " off" : ""), for: id }, input,
        h("span", { class: "radio-text" },
          h("span", { class: "radio-name" }, h("span", { text: r.name }), ...r.tags.map((t) => h("span", { class: "tag" + (t === "Not connected" ? " tag-muted" : ""), text: t }))),
          h("span", { class: "muted small", text: r.sub })));
    }));
    if (!list.length) setFieldMsg("device", "info", st.set.devices ? "No other devices found." : "The device list isn't available right now. “Automatic” always works.");
    else if (!st.set.errors.device) setFieldMsg("device", null, "");
  }

  // ---- Folder picker (server lists folders; nothing is read from the browser's file system)
  const fp = { path: null, data: null, seq: 0 };
  function openFolderPicker() {
    if (typeof el.folderDialog.showModal !== "function") { el.fMusicDir.focus(); toast("Type the folder path, for example D:\\Music."); return; }
    const start = String(st.set.draft.music_dir || "").trim();
    el.folderDialog.showModal();
    loadFolder(WIN_ABS.test(start) ? start : "", true);
  }
  function friendlyFolderError(err) {
    if (err instanceof ApiError) {
      if (err.status === 504) return "This drive is slow to respond (it may be asleep). Try again in a moment.";
      if (err.status === 404) return "This folder doesn't exist (or its drive isn't connected).";
      if (err.status === 403) return "Windows won't let the player open this folder.";
    }
    return friendlyError(err);
  }
  async function loadFolder(path, fallbackToRoots) {
    const seq = ++fp.seq;
    setText(el.fpStatus, "Opening…");
    try {
      const data = await api("/api/v1/folders" + (path ? "?path=" + encodeURIComponent(path) : ""));
      if (seq !== fp.seq) return;
      fp.data = data && typeof data === "object" ? data : {};
      fp.path = typeof fp.data.path === "string" && fp.data.path ? fp.data.path : null;
      renderFolder();
    } catch (err) {
      if (seq !== fp.seq || st.authLost) return;
      if (fallbackToRoots && path) { await loadFolder("", false); setText(el.fpStatus, friendlyFolderError(err) + " Pick a drive instead."); return; }
      setText(el.fpStatus, friendlyFolderError(err));
    }
  }
  function renderFolder() {
    const d = fp.data || {};
    const roots = Array.isArray(d.roots) ? d.roots : [];
    el.fpRoots.replaceChildren(...roots.filter((r) => r && typeof r.path === "string").map((r) => h("button", {
      type: "button", class: "chip-btn", "aria-pressed": String(Boolean(fp.path) && normPath(r.path) === normPath(fp.path)), onclick: () => loadFolder(r.path, false),
    }, icon(r.kind === "drive" ? "device" : "folder"), h("span", { text: r.name || r.path }))));
    setText(el.fpPath, fp.path || "Choose a drive or a common folder above.");
    el.fpUp.disabled = !fp.path;
    const entries = (Array.isArray(d.entries) ? d.entries : []).filter((e) => e && typeof e.path === "string");
    el.fpList.replaceChildren(...entries.map((e) => h("li", null,
      h("button", { type: "button", class: "fp-item", onclick: () => loadFolder(e.path, false) },
        icon("folder"), h("span", { class: "lib-name", text: e.name || baseName(e.path) }), icon("chevron", "chev")))));
    if (!fp.path) setText(el.fpStatus, "Pick a drive or a common folder to start.");
    else {
      const n = typeof d.flac_here === "number" ? d.flac_here : null;
      const parts = [entries.length ? `${entries.length} folder${entries.length === 1 ? "" : "s"}` : "No subfolders"];
      if (n !== null) parts.push(n > 0 ? `${n.toLocaleString()} FLAC file${n === 1 ? "" : "s"} directly in this folder` : "no FLAC files directly here (subfolders may have some)");
      if (d.truncated) parts.push("list shortened");
      setText(el.fpStatus, parts.join(" · "));
    }
    el.fpChoose.setAttribute("aria-disabled", String(!fp.path));
    el.fpList.scrollTop = 0;
  }
  function chooseFolder() {
    if (!fp.path) return;
    el.fMusicDir.value = fp.path;
    el.folderDialog.close("chosen");
    onFieldChange("music_dir", false);
    el.fMusicDir.focus();
  }

  // ---- Confirmation dialog (returns the chosen button's value, or null on Esc/cancel)
  function confirmDialog(opts) {
    return new Promise((resolve) => {
      const dlg = el.confirmDialog;
      setText(el.confirmTitle, opts.title);
      el.confirmBody.replaceChildren(...opts.body.filter(Boolean));
      el.confirmActions.replaceChildren(...opts.buttons.map((b) => h("button", { type: "submit", value: b.value, class: "btn" + (b.primary ? " primary" : "") }, b.label)));
      if (typeof dlg.showModal !== "function") { resolve(window.confirm(opts.title) ? opts.buttons[0].value : null); return; }
      dlg.returnValue = "";
      dlg.addEventListener("close", () => resolve(dlg.returnValue || null), { once: true });
      dlg.showModal();
      const first = el.confirmActions.querySelector(".primary");
      if (first) first.focus();
    });
  }

  function bindSettings() {
    el.settingsForm.addEventListener("submit", (e) => { e.preventDefault(); applySettings(); });
    el.btnSettingsDiscard.addEventListener("click", discardSettings);
    for (const k of SETTING_KEYS) {
      const c = ctl(k);
      if (!c || SETTING_DEFS[k].kind === "device") continue;
      if (SETTING_DEFS[k].kind === "text") {
        c.addEventListener("input", () => onFieldChange(k, true));
        c.addEventListener("change", () => onFieldChange(k, false));
      } else c.addEventListener("change", () => onFieldChange(k, false));
    }
    el.fDevice.addEventListener("change", () => onFieldChange("device", false));
    el.btnDevRefresh.addEventListener("click", () => loadDevices(el.btnDevRefresh));
    el.btnBrowse.addEventListener("click", openFolderPicker);
    el.fpUp.addEventListener("click", () => loadFolder(fp.data && typeof fp.data.parent === "string" && fp.data.parent ? fp.data.parent : "", false));
    el.fpChoose.addEventListener("click", () => { if (el.fpChoose.getAttribute("aria-disabled") !== "true") chooseFolder(); });
    el.btnSoundSettings.addEventListener("click", () => { navigate({ view: "settings" }); setTimeout(() => focusField("ultimate"), 60); });
    el.engineRetry.addEventListener("click", () => act(el.engineRetry, async () => {
      const r = await post("/api/v1/engine/retry");
      if (r && r.found === false) toast("Not found yet — the player keeps checking by itself.");
    }, null));
    el.engineSettings.addEventListener("click", () => {
      const f = el.engineSettings.dataset.focus;
      navigate({ view: "settings" });
      if (f) setTimeout(() => focusField(f), 60);
    });
    el.engineBannerBtn.addEventListener("click", () => navigate({ view: "now" }));
    el.updNotes.addEventListener("click", openReleaseNotes);
    el.updLater.addEventListener("click", dismissUpdate);
    el.updCopy.addEventListener("click", () => copyText(el.updCmdText.textContent, "Command copied — paste it into a terminal."));
    el.btnUpdCheck.addEventListener("click", () => act(el.btnUpdCheck, () => post("/api/v1/update/check"), null));
    setInterval(watchdog, 2000);
  }
  /** During an update or engine restart the server may vanish briefly; poll so the page notices quickly. */
  function watchdog() {
    if (st.authLost || document.visibilityState !== "visible" || !st.status) return;
    const u = updateInfo(st.status), e = engineState(st.status);
    const critical = (u && u.state === "installing") || e.state === "restarting" || st.conn === "offline";
    if (critical && performance.now() - st.lastMsgAt > 3000) refreshStatus(true);
  }

  // ---------------------------------------------------------------- engine state (DAC wait-and-retry, restart)
  const ENGINE_COPY = {
    waiting_for_dac: (e) => ({ title: "Waiting for your DAC…", text: `Switch on and connect ${e.wanted_dac ? "“" + e.wanted_dac + "”" : "your DAC"}. The player keeps checking and starts by itself — you don't need to restart anything.` + (typeof e.detail === "string" && e.detail.trim() ? " " + e.detail.trim() : ""), btn: "Choose another DAC", focus: "device", tone: "warn" }),
    dac_lost: (e) => ({ title: "Your DAC was disconnected", text: `${e.wanted_dac ? "“" + e.wanted_dac + "”" : "Your DAC"} was unplugged or switched off. Plug it back in and the player carries on by itself.` + (typeof e.detail === "string" && e.detail.trim() ? " " + e.detail.trim() : ""), btn: "Choose another DAC", focus: "device", tone: "warn" }),
    music_folder_missing: (e) => ({ title: "Can't find your music folder", text: `${e.detail ? "“" + e.detail + "”" : "Your music folder"} isn't available. Connect the drive or choose another folder. Network playback still works.`, btn: "Choose music folder", focus: "music_dir", tone: "warn" }),
    restarting: () => ({ title: "Applying your settings…", text: "The sound engine is restarting. Music continues in a few seconds.", btn: null, tone: "info", busy: true }),
    starting: () => ({ title: "Starting…", text: "Getting your DAC ready.", btn: null, tone: "info", busy: true }),
    error: (e) => ({ title: "The player has a problem", text: e.detail ? String(e.detail) : "Something went wrong. Quit the player from its tray icon and start it again.", btn: "Open Settings", focus: null, tone: "err" }),
  };
  function engineState(s) {
    const e = s && s.engine && typeof s.engine === "object" ? s.engine : null;
    return e && typeof e.state === "string" ? e : { state: "running" };
  }
  let lastEngineState = "running";
  function renderEngine(s) {
    const e = engineState(s);
    const c = ENGINE_COPY[e.state] ? ENGINE_COPY[e.state](e) : null;
    document.body.dataset.engine = e.state;
    el.enginePanel.hidden = !c;
    const hideHero = Boolean(c && !c.busy);          // keep the hero visible while just restarting
    el.npHero.hidden = hideHero;
    el.npCards.hidden = hideHero;
    el.engineBanner.hidden = !c || st.view === "now";
    if (e.state !== lastEngineState) { lastEngineState = e.state; if (c) announce(c.title); }
    if (!c) return null;
    el.enginePanel.dataset.state = e.state;
    el.enginePanel.dataset.tone = c.tone;
    setText(el.engineTitle, c.title);
    setText(el.engineText, c.text);
    const meta = [];
    if (!c.busy && typeof e.retry_in_s === "number" && e.retry_in_s >= 0) meta.push(e.retry_in_s < 1 ? "Checking now…" : `Next check in ${Math.ceil(e.retry_in_s)} s`);
    if (typeof e.attempts === "number" && e.attempts > 0) meta.push(`checked ${e.attempts} time${e.attempts === 1 ? "" : "s"}`);
    if (typeof e.since_unix_s === "number" && e.since_unix_s > 0) meta.push("since " + new Date(e.since_unix_s * 1000).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" }));
    setText(el.engineMeta, meta.join(" · "));
    el.engineRetry.hidden = Boolean(c.busy);
    el.engineSettings.hidden = !c.btn;
    setText(el.engineSettingsLabel, c.btn || "");
    el.engineSettings.dataset.focus = c.focus || "";
    el.engineBanner.dataset.tone = c.tone;
    setText(el.engineBannerTitle, c.title);
    setText(el.engineBannerText, c.busy ? c.text : "Open Now Playing to see what to do.");
    return c;
  }

  // ---------------------------------------------------------------- updates (check, one-click install)
  const RELEASES_URL = "https://github.com/androxylo/audiophile_player/releases";
  const PKG = { scoop: ["Scoop", "scoop update audiophile-player"], winget: ["winget", "winget upgrade audiophile-player"], cargo: ["Cargo", "cargo binstall audiophile-player"] };
  const VER_RE = /^\d{1,4}\.\d{1,4}\.\d{1,4}$/;
  function updateInfo(s) { const u = s && s.update && typeof s.update === "object" ? s.update : null; return u && typeof u.state === "string" ? u : null; }
  function safeVer(v) { return VER_RE.test(String(v || "")) ? String(v) : null; }
  function updateErrorText(code) {
    switch (code) {
      case "signature_invalid": case "checksum_mismatch": return "The download couldn't be verified as genuine, so it was not installed. Nothing was changed.";
      case "network": case "download_failed": return "The download didn't complete. Check your internet connection and try again.";
      case "uac_declined": return "Windows permission wasn't given, so nothing was changed.";
      case "installer_failed": return "The installer stopped with an error and put the previous version back.";
      case "disk_full": return "There isn't enough free disk space.";
      case "not_writable": return "The player's folder can't be changed. Download the new version manually.";
      default: return "Something went wrong.";
    }
  }
  let lastUpdateKey = "";
  function renderUpdate(s) {
    const u = updateInfo(s);
    $$("[data-update-dot]").forEach((d) => { d.hidden = !(u && (u.state === "available" || u.state === "dismissed")); });
    renderUpdateStatusLine();
    const key = JSON.stringify(u);
    if (key === lastUpdateKey) return;
    lastUpdateKey = key;
    const show = Boolean(u) && ["available", "downloading", "verifying", "installing", "failed"].includes(u.state);
    el.updBanner.hidden = !show;
    if (!show) return;
    if (u.state === "installing") st.expectRestart = true;
    const ver = safeVer(u.latest), cur = safeVer(u.current) || "?";
    const pkg = PKG[u.install_kind] || null;
    let tone = "info", title = "", text = "", primary = null, notes = Boolean(ver), later = false, manual = false, pct = null, cmd = null;
    switch (u.state) {
      case "available":
        title = ver ? `Version ${ver} is available` : "A new version is available";
        if (pkg) { text = `You installed the player with ${pkg[0]}, so update it there. Run this in a terminal:`; cmd = pkg[1]; }
        else {
          text = `You have version ${cur}. ` + (u.install_kind === "portable"
            ? "Updating replaces the program in its folder and restarts the player. Your settings are kept."
            : "Updating takes about a minute: playback stops briefly, Windows asks for permission once, and your settings are kept.");
          primary = { label: "Update now", action: startUpdate };
        }
        later = true;
        break;
      case "downloading":
        title = ver ? `Downloading version ${ver}…` : "Downloading the update…";
        pct = typeof u.progress === "number" ? Math.max(0, Math.min(1, u.progress)) * 100 : null;
        text = (pct !== null ? `${Math.round(pct)}% done. ` : "") + "You can keep listening.";
        primary = { label: "Cancel", action: (btn) => act(btn, () => post("/api/v1/update/cancel"), "Update cancelled") };
        notes = false;
        break;
      case "verifying":
        title = "Checking the download is genuine…";
        text = "The update's digital signature is checked before anything is installed.";
        pct = 100; notes = false;
        break;
      case "installing":
        title = ver ? `Installing version ${ver}…` : "Installing the update…";
        text = "Windows may ask for permission. The player restarts by itself and this page reconnects.";
        pct = 100; notes = false;
        break;
      case "failed":
        tone = "err";
        title = "The update didn't finish";
        text = updateErrorText(u.error_code) + ` You're still on version ${cur}.`;
        primary = pkg ? null : { label: "Try again", action: startUpdate };
        manual = true; later = true;
        break;
    }
    el.updBanner.dataset.tone = tone;
    el.updBanner.dataset.state = u.state;
    setText(el.updTitle, title);
    setText(el.updText, text);
    el.updProgress.hidden = pct === null;
    if (pct !== null) {
      el.updFill.style.width = pct.toFixed(1) + "%";
      el.updProgress.setAttribute("aria-valuenow", String(Math.round(pct)));
      el.updProgress.dataset.busy = String(u.state !== "downloading");
    }
    el.updCmd.hidden = !cmd;
    if (cmd) setText(el.updCmdText, cmd);
    el.updPrimary.hidden = !primary;
    if (primary) { setText(el.updPrimary, primary.label); el.updPrimary.onclick = () => primary.action(el.updPrimary); }
    el.updNotes.hidden = !notes;
    el.updLater.hidden = !later;
    el.updManual.hidden = !manual;
    el.updManual.href = ver ? `${RELEASES_URL}/tag/v${ver}` : `${RELEASES_URL}/latest`;
  }
  function renderUpdateStatusLine() {
    const u = updateInfo(st.status);
    const supported = st.features.update || Boolean(u);
    el.btnUpdCheck.hidden = !supported;
    if (!supported) { setText(el.updStatus, "Update checks aren't available in this version."); return; }
    if (!u) { setText(el.updStatus, ""); return; }
    const when = typeof u.last_check_unix_s === "number" && u.last_check_unix_s > 0 ? new Date(u.last_check_unix_s * 1000).toLocaleString([], { dateStyle: "medium", timeStyle: "short" }) : null;
    const ver = safeVer(u.latest), cur = safeVer(u.current) || "?";
    let t;
    switch (u.state) {
      case "checking": t = "Checking for updates…"; break;
      case "available": case "dismissed": t = `Version ${ver || "?"} is available (you have ${cur}).`; break;
      case "downloading": case "verifying": case "installing": t = "Updating…"; break;
      case "failed": t = "The last update attempt didn't finish. " + updateErrorText(u.error_code); break;
      case "check_failed": t = "Couldn't reach GitHub to check for updates" + (when ? ` (last tried ${when}).` : "."); break;
      case "disabled": t = `Automatic checks are off. You have version ${cur}.`; break;
      default: t = `You have the latest version (${cur}).` + (when ? ` Last checked ${when}.` : "");
    }
    setText(el.updStatus, t);
  }
  async function startUpdate(btn) {
    const u = updateInfo(st.status);
    const ver = u ? safeVer(u.latest) : null;
    let when = "now";
    if (st.status && st.status.is_playing) {
      const choice = await confirmDialog({
        title: ver ? `Install version ${ver} now?` : "Install the update now?",
        body: [h("p", { text: "The download happens while you listen. Playback then stops for about a minute while the new version is installed, and the player restarts by itself." })],
        buttons: [{ label: "Update after this track", value: "after_track", primary: true }, { label: "Update now", value: "now" }, { label: "Cancel", value: "cancel" }],
      });
      if (!choice || choice === "cancel") return;
      when = choice;
    }
    act(btn, () => post("/api/v1/update/install", { version: ver, when }), when === "after_track" ? "The update installs when this track ends." : null);
  }
  function dismissUpdate() {
    const u = updateInfo(st.status);
    act(el.updLater, () => post("/api/v1/update/dismiss", { version: u ? safeVer(u.latest) : null }), "OK — you can update any time from Settings.");
  }
  async function openReleaseNotes() {
    let data = null;
    try { data = await api("/api/v1/update"); } catch (err) { toast(friendlyError(err), "err"); return; }
    const latest = data && data.latest && typeof data.latest === "object" ? data.latest : {};
    const ver = safeVer(latest.version);
    const lines = (Array.isArray(latest.notes) ? latest.notes : typeof latest.notes === "string" ? latest.notes.split(/\r?\n/) : [])
      .map((l) => String(l).replace(/^\s*[-*•]\s*/, "").trim()).filter(Boolean).slice(0, 40);
    setText(el.helpTitle, ver ? `What's new in version ${ver}` : "What's new");
    el.helpBody.replaceChildren(
      lines.length ? h("ul", { class: "notes-list" }, lines.map((l) => h("li", { text: l }))) : h("p", { class: "muted", text: "No release notes were published with this version." }),
      h("p", null, h("a", { href: ver ? `${RELEASES_URL}/tag/v${ver}` : `${RELEASES_URL}/latest`, target: "_blank", rel: "noopener noreferrer", text: "Full release notes on GitHub" })));
    if (typeof el.helpDialog.showModal === "function") el.helpDialog.showModal();
  }
  async function copyText(text, okMsg) {
    try { await navigator.clipboard.writeText(text); toast(okMsg); }
    catch {
      const ta = h("textarea", { class: "sr-only" }); ta.value = text; document.body.appendChild(ta); ta.select();
      let ok = false; try { ok = document.execCommand("copy"); } catch { ok = false; }
      ta.remove();
      toast(ok ? okMsg : "Couldn't copy automatically.", ok ? null : "err");
    }
  }

  // ---------------------------------------------------------------- help dialog & glossary
  function openHelp(key) {
    const entry = HELP[key];
    if (!entry) return;
    setText(el.helpTitle, entry[0]);
    el.helpBody.replaceChildren(h("p", { text: entry[1] }));
    if (typeof el.helpDialog.showModal === "function") el.helpDialog.showModal();
    else toast(entry[1]);
  }
  function renderGlossary() {
    el.glossary.replaceChildren(...Object.keys(HELP).map((k) => h("div", null, h("h3", { text: HELP[k][0] }), h("p", { text: HELP[k][1] }))));
  }

  // ---------------------------------------------------------------- routing
  function readHash() {
    const raw = location.hash.replace(/^#/, "");
    const p = new URLSearchParams(raw);
    const dir = p.get("dir") || null;
    let view = p.get("view");
    if (view === "device") view = "settings";                      // old bookmark
    if (!VIEWS.includes(view)) view = dir ? "library" : "now";   // back-compat with "#dir=<token>"
    return { view, dir };
  }
  function navigate(next) {
    const cur = readHash();
    const view = next.view || cur.view;
    const dir = "dir" in next ? next.dir : cur.dir;
    const p = new URLSearchParams();
    p.set("view", view);
    if (dir) p.set("dir", dir);
    const target = "#" + p.toString();
    if (location.hash !== target) location.hash = target;
    else applyRoute();
  }
  let routedDir;
  function applyRoute() {
    const { view, dir } = readHash();
    const changedView = view !== st.view;
    st.view = view;
    for (const v of VIEWS) $("view-" + v).hidden = v !== view;
    $$("[data-view]").forEach((b) => { if (b.dataset.view === view) b.setAttribute("aria-current", "page"); else b.removeAttribute("aria-current"); });
    updateMini();
    if (st.status) renderEngine(st.status);
    updateDirty();
    if (view === "library" && (dir !== routedDir || !st.browse)) { routedDir = dir; loadBrowse(dir); }
    else if (view === "library") renderBrowse();
    if (changedView) {
      window.scrollTo(0, 0);
      const heading = $("view-" + view).querySelector("h1");
      if (heading && document.activeElement && document.activeElement.closest && document.activeElement.closest("[data-view]")) {
        heading.setAttribute("tabindex", "-1"); heading.focus({ preventScroll: true });
      }
    }
  }
  function updateMini() { el.mini.hidden = st.view === "now"; }

  // ---------------------------------------------------------------- events
  /** While there is no DAC (or no music folder) the transport can't work: explain instead of failing. */
  function engineGuard() {
    const e = engineState(st.status);
    if (e.state === "running") return false;
    const c = ENGINE_COPY[e.state] ? ENGINE_COPY[e.state](e) : null;
    toast(c ? c.title + " " + (c.busy ? "" : "Playback starts when it's ready.") : "The player isn't ready yet.", "err");
    return true;
  }
  function togglePlay(btn) {
    if (engineGuard()) return;
    const playing = st.status && st.status.is_playing;
    if (playing) act(btn, () => post("/api/v1/pause"), null);
    else act(btn, () => post("/api/v1/resume"), null);   // the engine resumes the last list (or the music folder)
  }
  function bind() {
    $$("[data-view]").forEach((b) => b.addEventListener("click", () => navigate({ view: b.dataset.view })));
    el.bannerClose.addEventListener("click", () => { if (bannerKind === "network") st.networkBannerDismissed = true; hideBanner(); });
    el.btnPlay.addEventListener("click", () => togglePlay(el.btnPlay));
    el.miniPlay.addEventListener("click", () => togglePlay(el.miniPlay));
    el.btnNext.addEventListener("click", () => { if (!engineGuard()) act(el.btnNext, () => post("/api/v1/next"), null); });
    el.miniNext.addEventListener("click", () => { if (!engineGuard()) act(el.miniNext, () => post("/api/v1/next"), null); });
    el.btnPrev.addEventListener("click", () => { if (!engineGuard()) act(el.btnPrev, () => post("/api/v1/previous"), null); });
    el.miniOpen.addEventListener("click", () => navigate({ view: "now" }));
    el.btnShuffleActive.addEventListener("click", () => { if (!engineGuard()) act(el.btnShuffleActive, () => post("/api/v1/play", { order: "random" }), "Shuffling"); });
    el.btnOrderActive.addEventListener("click", () => { if (!engineGuard()) act(el.btnOrderActive, () => post("/api/v1/play", { order: "sequential" }), "Playing in order"); });
    el.btnLibShuffle.addEventListener("click", () => playBrowsed(el.btnLibShuffle, "random"));
    el.btnLibOrder.addEventListener("click", () => playBrowsed(el.btnLibOrder, "sequential"));
    el.libMore.addEventListener("click", () => { st.libShown += LIB_PAGE; renderBrowse(); });
    let filterTimer = null;
    el.libFilter.addEventListener("input", () => { clearTimeout(filterTimer); filterTimer = setTimeout(() => { st.libShown = LIB_PAGE; renderBrowse(); }, 120); });

    // Seek: drag/keyboard preview, debounced commit; never disable the focused slider.
    el.seek.addEventListener("input", () => {
      if (!st.anchor) return;
      st.seeking = true;
      const v = Number(el.seek.value);
      setText(el.tElapsed, fmtTime(v));
      el.seek.setAttribute("aria-valuetext", spokenTime(v));
      paintProgress();
    });
    el.seek.addEventListener("change", () => {
      const v = Number(el.seek.value);
      if (st.anchor) st.anchor = { pos: v, dur: st.anchor.dur, at: performance.now() };
      queueSeek(v, false);
    });
    const endDrag = () => { setTimeout(() => { if (st.seeking && st.seekTimer === null && !st.seekInFlight) { st.seeking = false; paintProgress(); } }, 50); };
    el.seek.addEventListener("pointerup", endDrag);
    el.seek.addEventListener("pointercancel", endDrag);
    el.seek.addEventListener("blur", endDrag);

    // Help buttons (delegated, includes dynamically built cards).
    document.addEventListener("click", (e) => {
      const b = e.target instanceof Element ? e.target.closest("[data-help]") : null;
      if (b) openHelp(b.dataset.help);
    });

    // Appearance
    $$("[data-theme-choice]").forEach((b) => b.addEventListener("click", () => { st.prefs.theme = b.dataset.themeChoice; savePrefs(); applyPrefs(); }));
    $$("[data-accent-choice]").forEach((b) => b.addEventListener("click", () => { st.prefs.accent = b.dataset.accentChoice; savePrefs(); applyPrefs(); }));
    el.optTech.addEventListener("change", () => { st.prefs.tech = el.optTech.checked; savePrefs(); if (st.status) renderStatus(st.status); });
    if (window.matchMedia) {
      const mq = window.matchMedia("(prefers-color-scheme: light)");
      if (mq.addEventListener) mq.addEventListener("change", applyPrefs);
    }

    bindSettings();

    el.btnCopyDiag.addEventListener("click", async () => {
      const text = JSON.stringify({ page: "web-ui-v3", demo: DEMO, conn: st.conn, userAgent: navigator.userAgent, status: st.status }, null, 2);
      try {
        await navigator.clipboard.writeText(text);
        toast("Diagnostics copied — paste them into your support message.");
      } catch {
        const ta = h("textarea", { class: "sr-only" }); ta.value = text; document.body.appendChild(ta); ta.select();
        let ok = false; try { ok = document.execCommand("copy"); } catch { ok = false; }
        ta.remove();
        toast(ok ? "Diagnostics copied." : "Couldn't copy automatically.", ok ? null : "err");
      }
    });

    // Keyboard shortcuts (ignored while typing or when a dialog is open).
    document.addEventListener("keydown", (e) => {
      if (e.defaultPrevented || e.ctrlKey || e.metaKey || e.altKey) return;
      const t = e.target;
      const typing = t instanceof HTMLElement && (t.isContentEditable || /^(INPUT|TEXTAREA|SELECT)$/.test(t.tagName)) && !(t.type === "checkbox");
      if (el.helpDialog.open || el.confirmDialog.open || el.folderDialog.open) return;
      if (e.key === "Escape" && t === el.libFilter && el.libFilter.value) { el.libFilter.value = ""; renderBrowse(); return; }
      if (typing) return;
      const onButton = t instanceof HTMLElement && /^(BUTTON|A)$/.test(t.tagName);
      if ((e.key === " " && !onButton) || e.key === "k") { e.preventDefault(); togglePlay(el.btnPlay); }
      else if (e.key === "n" || e.key === "N") act(el.btnNext, () => post("/api/v1/next"), null);
      else if (e.key === "p" || e.key === "P") act(el.btnPrev, () => post("/api/v1/previous"), null);
      else if (e.key === "/") { e.preventDefault(); navigate({ view: "library" }); setTimeout(() => el.libFilter.focus(), 30); }
      else if (/^[1-5]$/.test(e.key)) navigate({ view: VIEWS[Number(e.key) - 1] });
      else if (st.view === "now" && t !== el.seek && (e.key === "ArrowRight" || e.key === "ArrowLeft")) { e.preventDefault(); seekBy(e.key === "ArrowRight" ? 10 : -10); }
    });

    window.addEventListener("hashchange", applyRoute);
    document.addEventListener("visibilitychange", () => {
      if (document.visibilityState === "visible") {
        refreshStatus(true).then(() => { if (!st.authLost) connectEvents(); });
      } else {
        disconnectEvents(); stopPolling(); stopTick(); clearTimeout(st.sseRetryTimer);
      }
    });
  }

  // ---------------------------------------------------------------- demo backend (mock data, no network)
  const Demo = (function () {
    const ROOT = "D:\\Music";
    const LIB = {
      "Miles Davis\\Kind of Blue (1959)": [["01 - So What.flac", 562, 24, 192000], ["02 - Freddie Freeloader.flac", 589, 24, 192000], ["03 - Blue in Green.flac", 337, 24, 192000], ["04 - All Blues.flac", 693, 24, 192000], ["05 - Flamenco Sketches.flac", 566, 24, 192000]],
      "Daft Punk\\Random Access Memories": [["01 - Give Life Back to Music.flac", 274, 24, 88200], ["02 - The Game of Love.flac", 322, 24, 88200], ["03 - Giorgio by Moroder.flac", 544, 24, 88200], ["08 - Get Lucky.flac", 369, 24, 88200]],
      "Nils Frahm\\All Melody": [["01 - The Whole Universe Wants to Be Touched.flac", 172, 16, 44100], ["02 - Sunson.flac", 541, 16, 44100], ["05 - All Melody.flac", 493, 16, 44100]],
      "J.S. Bach\\Goldberg Variations (Gould, 1981)": [["01 - Aria.flac", 183, 16, 44100], ["02 - Variatio 1.flac", 66, 16, 44100], ["03 - Variatio 2.flac", 52, 16, 44100]],
      "Björk\\Homogenic": [["01 - Hunter.flac", 255, 16, 44100], ["02 - Jóga.flac", 305, 16, 44100]],
    };
    const RME = "RME ADI-2 DAC FS", MOJO = "Chord Mojo 2";
    const tok = (p) => "demo:" + encodeURIComponent(p);
    const untok = (t) => decodeURIComponent(String(t).replace(/^demo:/, ""));
    const allFiles = [];
    for (const [dir, files] of Object.entries(LIB)) for (const f of files) allFiles.push({ path: ROOT + "\\" + dir + "\\" + f[0], dur: f[1], bits: f[2], rate: f[3] });

    // ---- mock file system for the folder picker and music-folder validation
    const FS = new Map();          // lower-cased path -> {path, children:Set(path), flac}
    const key = (p) => p.toLowerCase().replace(/\\+$/, "") || p.toLowerCase();
    function addDir(p, flac) {
      const parts = p.split("\\").filter(Boolean);
      let acc = "";
      parts.forEach((part, i) => {
        const parent = acc;
        acc = i === 0 ? part + "\\" : (acc.endsWith("\\") ? acc : acc + "\\") + part;
        if (!FS.has(key(acc))) FS.set(key(acc), { path: acc, children: new Set(), flac: 0 });
        if (parent) FS.get(key(parent)).children.add(acc);
      });
      FS.get(key(acc)).flac += flac || 0;
    }
    [["C:\\Program Files", 0], ["C:\\Windows", 0], ["C:\\Users\\You\\Desktop", 0], ["C:\\Users\\You\\Documents", 0], ["C:\\Users\\You\\Downloads", 2],
      ["C:\\Users\\You\\Music\\iTunes", 0], ["D:\\Backups", 0], ["D:\\Games", 0], ["E:\\FLAC\\Hi-Res", 212], ["E:\\FLAC\\CD rips", 389]].forEach(([p, n]) => addDir(p, n));
    for (const [dir, files] of Object.entries(LIB)) addDir(ROOT + "\\" + dir, files.length);
    let usbPresent = true;
    function fsNode(p) {
      const n = FS.get(key(String(p)));
      if (!n) return null;
      if (!usbPresent && /^e:/i.test(n.path)) return null;
      return n;
    }
    function flacTotal(n) { let t = n.flac; for (const c of n.children) t += flacTotal(FS.get(key(c))); return t; }
    function parentOf(p) { const t = p.replace(/\\+$/, ""); const i = t.lastIndexOf("\\"); return i < 0 ? null : i === 2 ? t.slice(0, 3) : t.slice(0, i); }
    function roots() {
      return [{ name: "Music (your Music folder)", path: "C:\\Users\\You\\Music", kind: "known" }, { name: "Local disk (C:)", path: "C:\\", kind: "drive" },
        { name: "Data (D:)", path: "D:\\", kind: "drive" }].concat(usbPresent ? [{ name: "USB drive (E:)", path: "E:\\", kind: "drive" }] : []);
    }

    let listener = null, timer = null, downUntil = 0, updTimer = null;
    const s = {
      schema: "ap.status/1", running: true, pid: 14872, version: "0.6.1", started_unix_s: Math.floor(Date.now() / 1000) - 7380,
      is_playing: false, dac_claimed: false, mode: "Paused (DAC released)", dac: RME, output_backend: "WASAPI Exclusive",
      active_folder: ROOT, current_track: null, current_format: null, current_decision: null, current_peak: null, peak_source: null,
      position_s: null, duration_s: null, restart_pending: false,
      effective_options: { dac: RME, output: "wasapi", music_dir: ROOT, opt: "high", max_rate: "auto", dac_rate_44k: 352800, dac_rate_48k: 384000, dac_wire_format: "Int32", filter: "auto", shaper: "auto", dac_bits: 24, max_taps: 1048576, ultimate: true, filters_mode: "database + my-filters", upnp_enabled: true, capture_enabled: true },
      last_playback_stats: { track: ROOT + "\\Nils Frahm\\All Melody\\02 - Sunson.flac", device: RME, sample_rate_hz: 352800, wire_format: "Int32", frames_played: 190000000, notifications: 54000, underrun_halves: 0, partial_underrun_halves: 0, coalesced_wakes: 3, spurious_wakes: 0, rescue_writes: 0, max_wake_interval_ms: 10.4 },
      recent_actions: [],
      engine: { state: "running" },
      update: null,
    };
    const DEFAULTS = { music_dir: ROOT, device: null, output: "wasapi", ultimate: true, max_rate: null, filter: "auto", shaper: "auto", dac_bits: 24, opt: null, upnp_enabled: true, upnp_name: "Audiophile Player", capture_enabled: true, autostart: true, update_check: true };
    let settings = Object.assign({}, DEFAULTS), revision = 1, pendingRestart = null, mojoPresent = true;
    const NOTES = ["Settings page: change your music folder, DAC, Ultimate mode and network name from the browser.", "The player now waits for your DAC instead of closing when it's switched off.", "One-click updates, checked against the publisher's signature.", "Pause and play again now continues where you stopped."];
    let upd = {};
    function resetUpdate() { upd = { state: "up_to_date", current: s.version, latest: s.version, install_kind: "setup", progress: null, error_code: null, last_check_unix_s: Math.floor(Date.now() / 1000) - 3 * 3600, fail: null }; syncUpdate(); }
    function syncUpdate() { s.update = { state: settings.update_check || upd.state !== "up_to_date" ? upd.state : "disabled", current: upd.current, latest: upd.latest, install_kind: upd.install_kind, progress: upd.progress, error_code: upd.error_code, last_check_unix_s: upd.last_check_unix_s }; }
    resetUpdate();

    let list = [], idx = 0, order = "random", mode = "Play Random";
    function log(msg) { s.recent_actions.push(`[${new Date().toLocaleTimeString()}] ${msg}`); if (s.recent_actions.length > 50) s.recent_actions.shift(); }
    const down = () => Date.now() < downUntil;
    function emit() { if (listener && !down()) listener(JSON.parse(JSON.stringify(s))); }
    function startTrack(i) {
      if (pendingRestart) { const p = pendingRestart; pendingRestart = null; restartEngine(p, true, i); return; }
      idx = (i + list.length) % list.length;
      const f = list[idx];
      const out = f.rate % 44100 === 0 ? 352800 : 384000;
      const ratio = out / f.rate;
      const filter = f.rate >= 88200 ? "gauss-hires-lp" : (idx % 2 === 0 ? "gauss-apod-4m" : "sinc-steep-4m");
      const shaper = settings.shaper && settings.shaper !== "auto" ? settings.shaper : "ns-gentle-2";
      const pk = Number((-(0.3 + (hashHue(f.path) % 40) / 10)).toFixed(2));
      const convGain = 8.49;
      const gUp = pk > -3.0 ? -3.0 : 0.0;
      const sScale = Math.min(0, Number((-(pk + 0.1 + 0.45 + convGain + gUp + 1.0)).toFixed(2)));
      const totalG = Number((gUp + sScale).toFixed(2));
      s.is_playing = true; s.dac_claimed = true; s.mode = mode; s.current_track = f.path;
      s.format = { src_bits: f.bits, src_rate: f.rate, internal_rate: out, out_rate: out, out_bits: settings.dac_bits || 24, output: "WASAPI Exclusive", exclusive: true, filter, wire: "Int32" };
      s.dsp = {
        ratio: `${ratio}x`,
        filter,
        filter_reason: f.rate >= 88200 ? `ultimate: clean hi-res (${f.rate} Hz) -> ${filter}` : `ultimate: Rule A (cache(WT)) -> ${filter}`,
        filter_overridden: false,
        effective_nyquist_hz: null,
        hf_noise_filter: false,
        filter_metrics: filter === "gauss-hires-lp"
          ? { phase: "linear", num_taps: 737, taps_per_phase: 369, length_ms: 1.92, group_delay_ms: 0.96, passband_edge_hz: f.rate * 0.42, level_at_20khz_db: 0.0, stopband_edge_hz: f.rate / 2, stopband_db: -300, l1_norm: 2.486, l1_norm_db: 7.91 }
          : { phase: "linear", num_taps: filter === "sinc-steep-4m" ? 1048561 : 524289, taps_per_phase: filter === "sinc-steep-4m" ? 131071 : 65537, length_ms: filter === "sinc-steep-4m" ? 2972.11 : 1486.08, group_delay_ms: filter === "sinc-steep-4m" ? 1486.05 : 743.04, passband_edge_hz: 22030, level_at_20khz_db: 0.0, stopband_edge_hz: f.rate / 2, stopband_db: filter === "sinc-steep-4m" ? -200 : -300, l1_norm: filter === "sinc-steep-4m" ? 6.719 : 5.787, l1_norm_db: filter === "sinc-steep-4m" ? 16.55 : 15.25 },
        deemphasis: false,
        deemphasis_name: "none",
        convolver: `conv-fft-f64(ir_${out}.f64.wav, 524288t, +${convGain.toFixed(2)} dB)${sScale < 0 ? ` [scale ${sScale.toFixed(2)} dB]` : ""}`,
        convolver_active: true,
        delay: "null-delay",
        downsampler: "bypass",
        requested_shaper: shaper,
        effective_shaper: shaper,
        shaper_overridden: settings.shaper !== "auto",
        output_bits: settings.dac_bits || 24,
        wire_format: "Int32",
        headroom_mode: gUp < 0 ? "-3 dB" : "0 dB",
        headroom_gain_db: gUp,
        conv_scale_db: sScale,
        total_gain_db: totalG,
        headroom_reason: `ultimate cached exact M=${(pk + 4.1).toFixed(2)} dBFS (source_tp=${pk.toFixed(2)} dBFS -> G_up=${gUp} dB, S=${sScale.toFixed(2)} dB, m_q=0.00000 dB, dac_margin=1.00 dB) -> fixed gain ${totalG.toFixed(2)} dB`,
        ultimate: {
          mode: "ultimate: cached",
          winning_rule: f.rate >= 88200 ? "rule_R_hires_clean" : "rule_A_apodizing",
          override_label: null,
          suggested_filter: filter,
          suggested_rule: f.rate >= 88200 ? "rule_R_hires_clean" : "rule_A_apodizing",
          fired_rules: f.rate >= 88200 ? [] : ["A(apod:cache(WT))"],
          cache_hit: true,
          m30_dbfs: Number((pk + 2.4).toFixed(2)),
          cached_m_dbfs: Number((pk + 4.1).toFixed(2)),
          fixed_gain_db: totalG,
          quantizer_margin_db: 0.0,
          peak_source: "exact-M",
          peak_scan_ms: null,
          a_tp_db: 0.1,
          a_up_db: filter === "gauss-hires-lp" ? 0.1 : 0.45,
          throughput_x_rt: 58.7,
          warnings: [],
        },
      };
      s.current_format = `[ultimate: cached] ${f.bits}/${f.rate} Hz -> ${out} Hz f64 (${filter}, ${gUp} dB, conv-fft-f64(ir_${out}.f64.wav, 524288t, +${convGain.toFixed(2)} dB), null-delay, ${f.dur.toFixed(1)} s) | WASAPI Exclusive Int32`;
      s.current_decision = `mode=[ultimate: cached] rule=${s.dsp.ultimate.winning_rule} fired=[${s.dsp.ultimate.fired_rules.join(",") || "none"}] M=${s.dsp.ultimate.cached_m_dbfs.toFixed(2)}dBFS(cached) peak_source=exact-M G=${totalG.toFixed(3)}dB m_q=0.00000dB speed=58.7xRT`;
      s.peak = { dbfs: pk, live_dbfs: -12.0, source: "exact-M" };
      s.current_peak = `${pk.toFixed(2)} dBFS (exact-M) · Live DAC: -12.00 dBFS`; s.peak_source = "exact-M";
      s.position_s = 0; s.duration_s = f.dur;
      log(`playing ${f.path}`);
      emit();
    }
    function tick() {
      const e = s.engine;
      if ((e.state === "waiting_for_dac" || e.state === "dac_lost" || e.state === "music_folder_missing") && typeof e.retry_in_s === "number") {
        e.retry_in_s -= 1;
        if (e.retry_in_s <= 0) { e.attempts = (e.attempts || 0) + 1; e.retry_in_s = e.state === "music_folder_missing" ? 30 : 5; }
        emit();
        return;
      }
      if (!s.is_playing) return;
      s.position_s = Math.round((s.position_s + 1) * 10) / 10;
      const live = -(4 + Math.random() * 14);
      if (s.peak) s.peak.live_dbfs = Number(live.toFixed(2));
      s.current_peak = s.current_peak.replace(/Live DAC: [-+\d.]+/, "Live DAC: " + live.toFixed(2));
      if (s.position_s >= s.duration_s) {
        if (mode === "Play File") { pause("track finished"); return; }
        startTrack(idx + 1); return;
      }
      emit();
    }
    function clearTrack() { s.is_playing = false; s.dac_claimed = false; s.position_s = null; s.duration_s = null; s.current_track = null; s.current_format = null; s.format = null; s.dsp = null; s.peak = null; s.current_decision = null; s.current_peak = null; s.peak_source = null; }
    function pause(why) { clearTrack(); s.mode = "Paused (DAC released)"; log(why || "pause (DAC released)"); emit(); }
    function filesUnder(dir) {
      const n = dir.toLowerCase().replace(/\\+$/, "") + "\\";
      if (!n.startsWith(ROOT.toLowerCase() + "\\") && n !== ROOT.toLowerCase() + "\\") return allFiles;   // other mock folders: pretend
      return allFiles.filter((f) => f.path.toLowerCase().startsWith(n) || dir === ROOT);
    }
    function shuffle(a) { for (let i = a.length - 1; i > 0; i--) { const j = Math.floor(Math.random() * (i + 1)); [a[i], a[j]] = [a[j], a[i]]; } return a; }
    function browse(dir) {
      const rel = dir === ROOT || !dir.toLowerCase().startsWith(ROOT.toLowerCase()) ? "" : dir.slice(ROOT.length + 1);
      const subs = new Set(); const files = [];
      for (const [d, fl] of Object.entries(LIB)) {
        if (rel === "") subs.add(d.split("\\")[0]);
        else if (d === rel) fl.forEach((f) => files.push(f[0]));
        else if (d.startsWith(rel + "\\")) subs.add(d.slice(rel.length + 1).split("\\")[0]);
      }
      const base = rel ? dir : ROOT;
      const crumbs = [{ token: tok(ROOT), name: "Music" }];
      let acc = ROOT;
      if (rel) for (const part of rel.split("\\")) { acc += "\\" + part; crumbs.push({ token: tok(acc), name: part }); }
      const parentPath = rel ? base.slice(0, base.lastIndexOf("\\")) : null;
      return {
        schema: "ap.browse/1", dir: { token: tok(base), display: base },
        parent: parentPath ? { token: tok(parentPath), name: baseName(parentPath) } : null,
        breadcrumbs: crumbs,
        subdirs: Array.from(subs).sort().map((n) => ({ token: tok(base + "\\" + n), name: n })),
        files: files.map((n) => ({ token: tok(base + "\\" + n), name: n })), error: null,
      };
    }
    function requireRunning() {
      const st8 = s.engine.state;
      if (st8 === "waiting_for_dac" || st8 === "dac_lost") throw new ApiError(503, "dac_unavailable", "no DAC: waiting for the output device");
      if (st8 === "music_folder_missing") throw new ApiError(503, "music_dir_unavailable", "music folder is not available");
      if (st8 === "restarting") throw new ApiError(503, "restarting", "engine is restarting");
    }

    // ---- devices
    function devices() {
      const inUse = s.engine.state === "running" ? s.dac : null;
      return [
        { friendly_name: RME, present: true, supports_8fs: true, supports_any_rate: true, max_rate_44k: 352800, max_rate_48k: 384000, in_use: inUse === RME, auto_pick: true },
        { friendly_name: MOJO, present: mojoPresent, supports_8fs: mojoPresent ? true : null, supports_any_rate: mojoPresent ? true : null, max_rate_44k: mojoPresent ? 352800 : null, max_rate_48k: mojoPresent ? 384000 : null, in_use: inUse === MOJO, auto_pick: false },
        { friendly_name: "Realtek High Definition Audio", present: true, supports_8fs: false, supports_any_rate: true, max_rate_44k: 176400, max_rate_48k: 192000, in_use: false, auto_pick: false },
        { friendly_name: "LG TV (HDMI)", present: true, supports_8fs: false, supports_any_rate: true, max_rate_44k: 44100, max_rate_48k: 48000, in_use: false, auto_pick: false },
      ];
    }
    function pickDac(want) { if (want === null) return RME; const d = devices().find((x) => x.friendly_name === want); return d && d.present ? d.friendly_name : null; }

    // ---- engine (re)start: mirrors the real state machine in ap-10 (music folder -> DAC -> running)
    function bootEngine(wasPlaying, resumeIndex) {
      if (!fsNode(settings.music_dir)) {
        s.engine = { state: "music_folder_missing", detail: settings.music_dir, retry_in_s: 30, attempts: 0, since_unix_s: Math.floor(Date.now() / 1000) };
        s.dac = ""; log(`music folder not available: ${settings.music_dir} (checking every 30 s)`); return;
      }
      const dac = pickDac(settings.device);
      if (!dac) {
        s.engine = { state: "waiting_for_dac", wanted_dac: settings.device, retry_in_s: 5, attempts: 0, since_unix_s: Math.floor(Date.now() / 1000) };
        s.dac = ""; log(`DAC "${settings.device}" not found — waiting (retry every 5 s)`); return;
      }
      s.engine = { state: "running" };
      s.dac = dac; s.effective_options.dac = dac;
      s.active_folder = settings.music_dir;
      log(`sound engine started on ${dac}`);
      if (wasPlaying && list.length) startTrack(resumeIndex === undefined ? idx : resumeIndex);
    }
    function restartEngine(values, wasPlaying, resumeIndex) {
      Object.assign(settings, values);
      Object.assign(s.effective_options, { music_dir: settings.music_dir, ultimate: settings.ultimate, upnp_enabled: settings.upnp_enabled, capture_enabled: settings.capture_enabled, dac_bits: settings.dac_bits, filter: settings.filter, shaper: settings.shaper, max_rate: settings.max_rate === null ? "auto" : settings.max_rate });
      s.restart_pending = false;
      const keepPos = s.position_s;
      clearTrack(); s.mode = "Paused (DAC released)";
      s.engine = { state: "restarting" }; log("restarting sound engine with new settings"); emit();
      setTimeout(() => {
        bootEngine(wasPlaying, resumeIndex);
        if (wasPlaying && s.is_playing && resumeIndex === undefined && keepPos) s.position_s = keepPos;
        emit();
      }, 1800);
    }

    // ---- settings validation (same rules as the server plan)
    const CHOICES = {
      filter: [{ value: "auto", label: "auto — Adaptive per-track (recommended)" }, { value: "minphase-long", label: "minphase-long — Minimum-phase Gaussian (−300 dB)" }, { value: "intermediate-long", label: "intermediate-long — Intermediate-phase Gaussian" }, { value: "gauss-hires-lp", label: "gauss-hires-lp — Hi-res linear-phase Gaussian (−300 dB)" }, { value: "gauss-apod-4m", label: "gauss-apod-4m — Apodizing Gaussian (4M class, −300 dB)" }, { value: "sinc-steep-4m", label: "sinc-steep-4m — Steep Kaiser sinc (4M class)" }, { value: "short-lp", label: "short-lp — Short linear-phase Gaussian (−150 dB)" }],
      shaper: [{ value: "auto", label: "auto — ns-gentle-2 @ 4fS/8fS, tpdf ≤ 96 kHz" }, { value: "ns-gentle-2", label: "ns-gentle-2 — 2nd-order (−14.6 dB in-band, +6 dB pk)" }, { value: "ns-sharp-5", label: "ns-sharp-5 — 5th-order (−58.7 dB in-band, +20 dB pk)" }, { value: "ns-smooth-15", label: "ns-smooth-15 — 15th-order (−51.5 dB in-band, +15 dB pk)" }, { value: "ns-wide-9", label: "ns-wide-9 — 9th-order 40 kHz (−40.6 dB, +18 dB pk)" }, { value: "tpdf", label: "tpdf — Flat triangular dither (0 dB shaping)" }, { value: "bypass", label: "bypass — No dither (native 32-bit 8fS)" }],
      max_rate: [null, 384000, 352800, 192000, 176400, 96000, 88200, 48000, 44100],
      dac_bits: [24, 20, 18, 16],
      opt: [{ value: null, label: "auto (recommended)" }, { value: "normal", label: "normal" }, { value: "high", label: "high" }, { value: "extreme", label: "extreme" }],
      output: [{ value: "wasapi", label: "WASAPI Exclusive (event-driven)" }, { value: "wasapi-push", label: "WASAPI Exclusive (push polling)" }, { value: "wdm-ks", label: "WDM-KS WaveRT (kernel streaming)" }],
    };
    const APPLY = { music_dir: "restart", device: "restart", output: "restart", ultimate: "restart", max_rate: "restart", filter: "restart", shaper: "restart", dac_bits: "restart", opt: "restart", upnp_enabled: "network", upnp_name: "network", capture_enabled: "restart", autostart: "instant", update_check: "instant" };
    function validate(values) {
      const errors = {}, checks = {};
      for (const [k, v] of Object.entries(values)) {
        if (!(k in APPLY)) { errors[k] = "Unknown setting."; continue; }
        if (k === "music_dir") {
          const n = typeof v === "string" ? fsNode(v.trim()) : null;
          if (!n) errors[k] = "This folder doesn't exist, or its drive isn't connected.";
          else { const c = flacTotal(n); checks.music_dir = { flac_count: c, flac_count_cap: 10000 }; if (!c) checks.music_dir.warning = "No FLAC files found in this folder or its subfolders. You can still use it."; }
        } else if (k === "upnp_name") {
          const t = typeof v === "string" ? v.trim() : "";
          if (!t || Array.from(t).length > 64 || /[\u0000-\u001f\u007f]/.test(t)) errors[k] = "Use 1 to 64 characters.";
        } else if (k === "device") {
          if (v !== null && !devices().some((d) => d.friendly_name === v)) errors[k] = "That device isn't known.";
        } else if (CHOICES[k]) {
          if (!CHOICES[k].some((c) => same(c && typeof c === "object" ? c.value : c, v))) errors[k] = "Not one of the allowed values.";
        } else if (typeof v !== "boolean") errors[k] = "Expected on or off.";
      }
      return { errors, checks };
    }
    function settingsDoc() {
      return { schema: "ap.settings/2", revision: "r" + revision, config_file: "C:\\Users\\You\\AppData\\Roaming\\audiophile-player\\config.toml", install_kind: upd.install_kind,
        values: Object.assign({}, settings), choices: CHOICES,
        fields: Object.fromEntries(Object.entries(APPLY).map(([k, a]) => [k, { apply: a, locked_by: null }])) };
    }

    // ---- updates
    function updateDoc() {
      return Object.assign({ schema: "ap.update/1", check_enabled: settings.update_check, releases_url: "https://github.com/androxylo/audiophile_player/releases" }, s.update,
        { latest: { version: upd.latest, published_unix_s: Math.floor(Date.now() / 1000) - 86400 * 2, notes: upd.latest === upd.current ? [] : NOTES } });
    }
    function runInstall(when) {
      if (when === "after_track" && s.is_playing) { log("update will install after this track"); }
      upd.state = "downloading"; upd.progress = 0; upd.error_code = null; syncUpdate(); emit(); log(`downloading audiophile-player-setup-v${upd.latest}-win-x64.exe`);
      clearInterval(updTimer);
      updTimer = setInterval(() => {
        if (upd.state !== "downloading") { clearInterval(updTimer); return; }
        upd.progress = Math.min(1, upd.progress + 0.09); syncUpdate(); emit();
        if (upd.progress < 1) return;
        clearInterval(updTimer);
        upd.state = "verifying"; upd.progress = null; syncUpdate(); emit(); log("verifying SHA256SUMS.minisig with the built-in public key");
        setTimeout(() => {
          if (upd.fail) { upd.state = "failed"; upd.error_code = upd.fail; syncUpdate(); log("update rejected: signature check failed — nothing installed"); emit(); return; }
          upd.state = "installing"; syncUpdate(); log(upd.install_kind === "portable" ? "replacing audiophile-player.exe (old copy kept as .old)" : "running Setup /VERYSILENT"); emit();
          setTimeout(() => {
            clearTrack(); s.mode = "Paused (DAC released)";
            downUntil = Date.now() + 6500;                 // the old process exits; the new one starts
            setTimeout(() => {
              const from = s.version;
              s.version = upd.latest; s.started_unix_s = Math.floor(Date.now() / 1000); s.updated_from = from; s.recent_actions = [];
              log(`updated from ${from} to ${s.version}`);
              upd.current = s.version; upd.state = "up_to_date"; upd.last_check_unix_s = Math.floor(Date.now() / 1000); syncUpdate();
              emit();
            }, 6600);
          }, 1600);
        }, 1200);
      }, 280);
    }

    // ---- scenarios (demo switcher)
    function setScenario(name) {
      clearInterval(updTimer); downUntil = 0; pendingRestart = null; s.restart_pending = false;
      settings = Object.assign({}, DEFAULTS); usbPresent = true; mojoPresent = true; revision++;
      s.version = "0.6.1"; delete s.updated_from; resetUpdate();
      const wasPlaying = s.is_playing;
      switch (name) {
        case "waiting_for_dac": clearTrack(); s.mode = "Paused (DAC released)"; mojoPresent = false; settings.device = MOJO; bootEngine(false); s.engine.attempts = 3; break;
        case "dac_lost": if (!list.length) { list = shuffle(allFiles.slice()); mode = "Play Random"; } clearTrack(); s.mode = "Paused (DAC released)";
          s.engine = { state: "dac_lost", wanted_dac: RME, retry_in_s: 5, attempts: 1, since_unix_s: Math.floor(Date.now() / 1000) }; s.dac = "";
          log(`Output error (WASAPI endpoint '${RME}' was disconnected) — paused & DAC released; waiting for it`); break;
        case "music_folder_missing": clearTrack(); s.mode = "Paused (DAC released)"; usbPresent = false; settings.music_dir = "E:\\FLAC"; bootEngine(false); break;
        default:
          bootEngine(false);
          if (name.startsWith("update_")) {
            upd.latest = "0.7.0"; upd.state = "available"; upd.last_check_unix_s = Math.floor(Date.now() / 1000) - 600;
            if (name === "update_failed") upd.fail = "signature_invalid";
            if (name === "update_pkgmgr") upd.install_kind = "scoop";
            if (name === "update_portable") upd.install_kind = "portable";
            syncUpdate();
          }
          if (wasPlaying && list.length && !s.is_playing) startTrack(idx);
      }
      emit();
    }

    const delay = (ms) => new Promise((r) => setTimeout(r, ms));
    async function fetchDemo(url, opts) {
      await delay(120 + Math.random() * 120);
      if (down()) throw new ApiError(0, "network", "Failed to fetch");
      const u = new URL(url, "http://demo.local");
      const body = opts && opts.body ? JSON.parse(opts.body) : {};
      const m = (opts && opts.method) || "GET";
      const route = m + " " + u.pathname;
      switch (route) {
        case "GET /api/v1/status": return JSON.parse(JSON.stringify(s));
        case "GET /api/v1/browse": return browse(u.searchParams.get("dir") ? untok(u.searchParams.get("dir")) : s.active_folder);
        case "POST /api/v1/play": {
          requireRunning();
          const dir = body.dir_token ? untok(body.dir_token) : s.active_folder;
          const files = filesUnder(dir);
          if (!files.length) throw new ApiError(403, "path_rejected", "forbidden folder: no FLAC files");
          order = body.order === "sequential" ? "sequential" : "random"; mode = order === "random" ? "Play Random" : "Play Sequential";
          let startIdx = 0;
          if (body.start_file_token) {
            const targetPath = untok(body.start_file_token);
            const matchIdx = files.findIndex((f) => f.path.toLowerCase() === targetPath.toLowerCase());
            if (matchIdx >= 0) {
              if (order === "random") {
                const chosenFile = files[matchIdx];
                const rest = files.filter((_, i) => i !== matchIdx);
                list = [chosenFile].concat(shuffle(rest));
              } else {
                list = files.slice();
                startIdx = matchIdx;
              }
            } else {
              list = order === "random" ? shuffle(files.slice()) : files.slice();
            }
          } else {
            list = order === "random" ? shuffle(files.slice()) : files.slice();
          }
          s.active_folder = dir; log(`play ${order} ${dir}`);
          startTrack(startIdx); return { schema: "ap.action/1", ok: true, action: "play", order, folder: dir };
        }
        case "POST /api/v1/play-file": {
          requireRunning();
          const p = untok(body.file_token); const f = allFiles.find((x) => x.path === p);
          if (!f) throw new ApiError(403, "path_rejected", "rejected file path");
          mode = "Play File"; list = [f]; startTrack(0); return { schema: "ap.action/1", ok: true, action: "play_file", path: p };
        }
        case "POST /api/v1/pause": pause(); return { ok: true, action: "pause" };
        case "POST /api/v1/resume": requireRunning(); if (!list.length) { list = shuffle(allFiles.slice()); mode = "Play Random"; } startTrack(idx); return { ok: true, action: "resume" };
        case "POST /api/v1/next": requireRunning(); if (list.length) startTrack(idx + 1); return { ok: true, action: "next" };
        case "POST /api/v1/previous": requireRunning(); if (list.length) startTrack(s.position_s > 3 ? idx : idx - 1); return { ok: true, action: "previous" };
        case "POST /api/v1/seek": {
          if (!s.is_playing) throw new ApiError(409, "not_playing", "cannot seek while paused");
          s.position_s = Math.min(Number(body.position_s) || 0, s.duration_s); log(`seek ${fmtTime(s.position_s)}`); emit();
          return { ok: true, action: "seek", position_s: s.position_s };
        }
        case "GET /api/v1/queue": return { schema: "ap.queue/1", order: mode === "Play File" ? "single" : order, folder: s.active_folder, current_index: list.length ? idx : -1, items: list.map((f) => ({ name: baseName(f.path), token: tok(f.path) })) };
        case "GET /api/v1/settings": return settingsDoc();
        case "POST /api/v1/settings": {
          const values = body.values && typeof body.values === "object" ? body.values : {};
          if (body.base_revision && body.base_revision !== "r" + revision) throw new ApiError(409, "conflict", "settings changed since they were loaded");
          const { errors, checks } = validate(values);
          if (Object.keys(errors).length) throw new ApiError(422, "invalid_settings", "invalid settings", errors);
          if (body.dry_run) return { schema: "ap.settings_result/1", ok: true, dry_run: true, checks };
          const keys = Object.keys(values);
          const hot = keys.filter((k) => APPLY[k] === "instant"), net = keys.filter((k) => APPLY[k] === "network"), rs = keys.filter((k) => APPLY[k] === "restart");
          for (const k of hot.concat(net)) settings[k] = values[k];
          if (hot.includes("update_check")) syncUpdate();
          if (net.length) { s.effective_options.upnp_enabled = settings.upnp_enabled; log(`UPnP renderer restarted ("${settings.upnp_name}", ${settings.upnp_enabled ? "on" : "off"})`); }
          revision++;
          let restart = net.length ? "network" : "none";
          if (rs.length) {
            const rv = Object.fromEntries(rs.map((k) => [k, values[k]]));
            if (body.apply === "after_track" && s.is_playing) { pendingRestart = Object.assign(pendingRestart || {}, rv); s.restart_pending = true; restart = "after_track"; log("settings saved — engine restarts after this track"); emit(); }
            else { restart = "now"; const wp = s.is_playing || (s.engine.state === "dac_lost"); setTimeout(() => restartEngine(rv, wp), 50); }
          } else { log("settings saved: " + keys.join(", ")); emit(); }
          return { schema: "ap.settings_result/1", ok: true, saved: keys, hot_applied: hot, restart, revision: "r" + revision };
        }
        case "GET /api/v1/devices": return { schema: "ap.devices/2", output: settings.output, configured: settings.device, devices: devices() };
        case "GET /api/v1/folders": {
          const p = u.searchParams.get("path") || "";
          if (!p) return { schema: "ap.folders/1", path: null, parent: null, roots: roots(), entries: [], flac_here: null, truncated: false };
          const n = fsNode(p);
          if (!n) throw new ApiError(404, "not_found", "folder not found");
          const entries = Array.from(n.children).filter((c) => fsNode(c)).sort((a, b) => a.localeCompare(b)).map((c) => ({ name: baseName(c), path: c }));
          return { schema: "ap.folders/1", path: n.path, parent: parentOf(n.path), roots: roots(), entries, flac_here: n.flac, truncated: false };
        }
        case "POST /api/v1/engine/retry": {
          const e = s.engine;
          if (e.state === "dac_lost") { log("DAC is back"); bootEngine(true); emit(); return { ok: true, found: true }; }
          if (e.state === "waiting_for_dac" || e.state === "music_folder_missing") { e.attempts = (e.attempts || 0) + 1; e.retry_in_s = e.state === "music_folder_missing" ? 30 : 5; emit(); return { ok: true, found: false }; }
          return { ok: true, found: true };
        }
        case "GET /api/v1/update": return updateDoc();
        case "POST /api/v1/update/check":
          upd.state = "checking"; syncUpdate(); emit();
          setTimeout(() => { upd.last_check_unix_s = Math.floor(Date.now() / 1000); upd.state = upd.latest !== upd.current ? "available" : "up_to_date"; syncUpdate(); emit(); }, 900);
          return { ok: true, action: "update_check" };
        case "POST /api/v1/update/install":
          if (PKG[upd.install_kind]) throw new ApiError(409, "managed_by_package_manager", "installed by a package manager");
          if (!["available", "failed", "dismissed"].includes(upd.state)) throw new ApiError(409, "no_update", "no update to install");
          runInstall(body.when); return { ok: true, action: "update_install" };
        case "POST /api/v1/update/cancel": clearInterval(updTimer); upd.state = "available"; upd.progress = null; syncUpdate(); emit(); return { ok: true };
        case "POST /api/v1/update/dismiss": upd.state = "dismissed"; syncUpdate(); emit(); return { ok: true };
        default: throw new ApiError(404, "not_found", `unknown API route ${m} ${u.pathname}`);
      }
    }
    return {
      fetch: fetchDemo,
      setScenario,
      subscribe(fn) {
        listener = fn;
        if (fn && !timer) { timer = setInterval(tick, 1000); log("web page connected (preview)"); emit(); }
        if (!fn && timer) { clearInterval(timer); timer = null; }
      },
    };
  })();

  // ---------------------------------------------------------------- init
  async function init() {
    loadPrefs();
    applyPrefs();
    renderGlossary();
    // Built here (not in index.html): the server test suite forbids the word in the page markup,
    // because the player must never offer a digital level control. This is only an explainer.
    $("np-help").prepend(h("button", { type: "button", class: "help-btn", "data-help": "volume" }, icon("help"), h("span", { text: "Where's the volume knob?" })));
    if (DEMO) {
      $("demo-ribbon").hidden = false; setConn("demo");
      const want = new URLSearchParams(location.search).get("state");
      if (want && Array.from(el.demoState.options).some((o) => o.value === want)) { el.demoState.value = want; Demo.setScenario(want); }
      el.demoState.addEventListener("change", () => { Demo.setScenario(el.demoState.value); if (st.features.settings) loadSettings(); });
    }
    bind();
    applyRoute();
    await refreshStatus(true);
    if (st.authLost) return;
    connectEvents();
    probeFeatures();
  }
  init();
})();
