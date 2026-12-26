// Minimal stand-in for audiophile-player-control: serves the prototype with the SAME CSP and
// implements the real /api/v1 routes (status, events SSE, browse, play, play-file, pause, resume,
// next, previous, seek). Optional routes return the real server's generic 404.
// Usage: node mock-server.js <assetDir> <port> [v2]
// "v2" also serves the endpoints proposed in ap-10 (settings, devices, folders, update, engine state)
// with hostile strings, so the real-API code paths (CSRF headers, 415/422 handling, text-only rendering) are exercised.
"use strict";
const http = require("http");
const fs = require("fs");
const path = require("path");
const dir = process.argv[2];
const port = Number(process.argv[3] || 8765);
const V2 = process.argv[4] === "v2";
const EVIL = "<b>Evil</b> <img src=x onerror=alert(1)>";
const v2 = {
  settings: { music_dir: "C:\\Music", device: "Mojo " + EVIL, output: "wasapi", ultimate: true, max_rate: null, filter: "auto", shaper: "auto", dac_bits: 24, opt: null, upnp_enabled: true, upnp_name: "Audiophile Player", capture_enabled: true, autostart: false, update_check: true },
  revision: 1,
};
const CSP = "default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'";
const st = {
  schema: "ap.status/1", running: true, pid: 1, version: "0.6.1", started_unix_s: Math.floor(Date.now() / 1000) - 60,
  is_playing: false, dac_claimed: false, mode: "Paused (DAC released)", dac: "Mock DAC <img src=x onerror=alert(1)>", output_backend: "WASAPI Exclusive",
  active_folder: "C:\\Music", current_track: null, current_format: null, current_decision: null, current_peak: null, peak_source: null,
  position_s: null, duration_s: null, restart_pending: false, effective_options: { filter: "auto", ultimate: true, dac_bits: 32 }, last_playback_stats: null, recent_actions: [],
};
if (V2) {
  st.engine = { state: "waiting_for_dac", wanted_dac: "Mojo " + EVIL, retry_in_s: 5, attempts: 2, since_unix_s: Math.floor(Date.now() / 1000) - 30 };
  st.update = { state: "available", current: "0.6.1", latest: "0.7.0", install_kind: "setup", progress: null, error_code: null, last_check_unix_s: Math.floor(Date.now() / 1000) - 60 };
}
let seq = 0; const clients = new Set(); let revoked = false; let down = false;
function push() { seq++; const f = `id: ${seq}\nevent: status\ndata: ${JSON.stringify(st)}\n\n`; for (const c of clients) c.write(f); }
setInterval(() => { if (st.is_playing) { st.position_s = Math.min(st.duration_s, st.position_s + 1); push(); } }, 1000);
function send(res, code, type, body, extra) { res.writeHead(code, Object.assign({ "Content-Type": type, "Content-Security-Policy": CSP, "Cache-Control": "no-store", "X-Content-Type-Options": "nosniff" }, extra || {})); res.end(body); }
function json(res, code, obj) { send(res, code, "application/json; charset=utf-8", JSON.stringify(obj)); }
function err(res, code, c, m) { json(res, code, { ok: false, error: { code: c, message: m } }); }
const tok = (p) => Buffer.from(p).toString("base64url");
http.createServer((req, res) => {
  const u = new URL(req.url, "http://x");
  const p = u.pathname;
  if (req.method === "GET" && (p === "/" || p === "/app.js" || p === "/app.css")) {
    const f = p === "/" ? "index.html" : p.slice(1);
    const type = f.endsWith(".js") ? "application/javascript; charset=utf-8" : f.endsWith(".css") ? "text/css; charset=utf-8" : "text/html; charset=utf-8";
    return send(res, 200, type, fs.readFileSync(path.join(dir, f)));
  }
  if (p === "/__down") { down = true; for (const c of clients) c.destroy(); clients.clear(); setTimeout(() => { down = false; }, 6000); return json(res, 200, { ok: true }); }
  if (down && p.startsWith("/api/v1/")) { req.socket.destroy(); return; }
  if (p === "/__revoke") { revoked = true; for (const c of clients) c.end(); clients.clear(); return json(res, 200, { ok: true }); }
  if (!p.startsWith("/api/v1/")) return send(res, 404, "text/plain", "Not Found");
  if (revoked) return err(res, 401, "unauthorized", "unauthorized");
  if (req.method === "POST") {
    const origin = req.headers.origin, site = req.headers["sec-fetch-site"];
    if (origin !== `http://127.0.0.1:${port}` || !(site === "same-origin" || site === "none")) return err(res, 403, "forbidden", "missing or invalid Origin header for cookie-authenticated POST");
  }
  let body = ""; req.on("data", (d) => (body += d)); req.on("end", () => {
    let b = {};
    if (V2 && req.method === "POST" && body && !/^application\/json\b/i.test(req.headers["content-type"] || "")) return err(res, 415, "unsupported_media_type", "expected application/json");
    try { b = body ? JSON.parse(body) : {}; } catch { return err(res, 400, "bad_request", "invalid JSON"); }
    const r = req.method + " " + p;
    const evil = "01 - <b>Bold<b> \"quote\" & 'apos' <img src=x onerror=alert(1)>.flac";
    if (r === "GET /api/v1/status") return json(res, 200, st);
    if (r === "GET /api/v1/events") {
      res.writeHead(200, { "Content-Type": "text/event-stream; charset=utf-8", "Cache-Control": "no-cache" });
      res.write(`retry: 2000\nid: ${seq}\nevent: status\ndata: ${JSON.stringify(st)}\n\n`); clients.add(res); res.on("close", () => clients.delete(res)); return;
    }
    if (r === "GET /api/v1/browse") {
      if (u.searchParams.get("dir") === "bad") return err(res, 400, "bad_request", "invalid dir token: bad base64");
      return json(res, 200, { schema: "ap.browse/1", dir: { token: tok("C:\\Music"), display: "C:\\Music" }, parent: null, breadcrumbs: [{ token: tok("C:\\Music"), name: "Music" }], subdirs: [{ token: tok("C:\\Music\\<i>Evil</i>"), name: "<i>Evil</i> folder" }], files: [{ token: tok("C:\\Music\\" + evil), name: evil }], error: null });
    }
    if (r === "POST /api/v1/play-file" || r === "POST /api/v1/play" || r === "POST /api/v1/resume") {
      Object.assign(st, { is_playing: true, dac_claimed: true, mode: "Play File", current_track: "C:\\Music\\Artist <x>\\Album & Co\\" + evil, current_format: "[ultimate: cached] 24/96000 Hz -> 384000 Hz f64 (sinc-mp, exact, none, none, 200.0 s, shaped) | WASAPI Exclusive Int32", current_peak: "-0.85 dBFS (exact-M) · Live DAC: -6.02 dBFS", peak_source: "exact-M", position_s: 0, duration_s: 200 });
      push(); return json(res, 200, { schema: "ap.action/1", ok: true, action: "play" });
    }
    if (r === "POST /api/v1/pause") { Object.assign(st, { is_playing: false, dac_claimed: false, mode: "Paused (DAC released)", position_s: null, duration_s: null }); push(); return json(res, 200, { ok: true }); }
    if (r === "POST /api/v1/next" || r === "POST /api/v1/previous") { st.position_s = 0; push(); return json(res, 200, { ok: true }); }
    if (r === "POST /api/v1/seek") { if (!st.is_playing) return err(res, 409, "not_playing", "cannot seek while paused"); st.position_s = b.position_s; push(); return json(res, 200, { ok: true, position_s: b.position_s }); }
    if (V2) {
      if (req.method === "POST" && !/^application\/json\b/i.test(req.headers["content-type"] || "") && body) return err(res, 415, "unsupported_media_type", "expected application/json");
      if (r === "GET /api/v1/settings") return json(res, 200, { schema: "ap.settings/2", revision: "r" + v2.revision, values: v2.settings, choices: { max_rate: [null, 384000, 192000], filter: [{ value: "auto", label: "Automatic (recommended)" }, { value: "x", label: EVIL }], shaper: ["auto", "tpdf"], dac_bits: [24, 16], opt: [null, "high"], output: ["wasapi", "wdm-ks"] }, fields: { autostart: { apply: "instant", locked_by: null }, ultimate: { apply: "restart", locked_by: "command_line" } } });
      if (r === "POST /api/v1/settings") {
        const vals = (b && b.values) || {};
        if (b.base_revision && b.base_revision !== "r" + v2.revision) return json(res, 409, { ok: false, error: { code: "conflict", message: "settings changed" } });
        if (vals.music_dir === "Z:\\nope") return json(res, 422, { ok: false, error: { code: "invalid_settings", message: "invalid settings", fields: { music_dir: "This folder doesn't exist " + EVIL } } });
        if (b.dry_run) return json(res, 200, { schema: "ap.settings_result/1", ok: true, dry_run: true, checks: { music_dir: { flac_count: 42, flac_count_cap: 10000 } } });
        Object.assign(v2.settings, vals); v2.revision++;
        if ("device" in vals) { st.engine = { state: "running" }; st.dac = vals.device || "Auto DAC"; push(); }
        return json(res, 200, { schema: "ap.settings_result/1", ok: true, saved: Object.keys(vals), hot_applied: [], restart: "now", revision: "r" + v2.revision });
      }
      if (r === "GET /api/v1/devices") return json(res, 200, { schema: "ap.devices/2", devices: [{ friendly_name: "Mojo " + EVIL, present: false }, { friendly_name: "Real DAC", present: true, supports_8fs: true, in_use: false }] });
      if (r === "GET /api/v1/folders") {
        const fpath = u.searchParams.get("path") || "";
        if (!fpath) return json(res, 200, { schema: "ap.folders/1", path: null, parent: null, roots: [{ name: "C: " + EVIL, path: "C:\\", kind: "drive" }], entries: [], flac_here: null });
        return json(res, 200, { schema: "ap.folders/1", path: fpath, parent: null, roots: [{ name: "C: " + EVIL, path: "C:\\", kind: "drive" }], entries: [{ name: EVIL, path: "C:\\" + EVIL }], flac_here: 3 });
      }
      if (r === "GET /api/v1/queue") return json(res, 200, { schema: "ap.queue/1", order: "sequential", folder: "C:\\Music", current_index: 0, items: [{ token: tok("C:\\Music\\" + evil), name: evil, title: "Title " + EVIL, artist: "Artist " + EVIL }] });
      if (r === "GET /api/v1/art/current" || r === "GET /api/v1/art") { res.writeHead(204, { "Content-Security-Policy": CSP, "Cache-Control": "no-store", "X-Content-Type-Options": "nosniff" }); res.end(); return; }
      if (r === "GET /api/v1/update") return json(res, 200, Object.assign({ schema: "ap.update/1" }, st.update, { latest: { version: "0.7.0", notes: ["<script>alert(1)</script> fixed", "- second " + EVIL] } }));
      if (r === "POST /api/v1/engine/retry") return json(res, 200, { ok: true, found: false });
      if (r === "POST /api/v1/update/dismiss") { st.update = Object.assign({}, st.update, { state: "dismissed" }); push(); return json(res, 200, { ok: true }); }
    }
    return err(res, 404, "not_found", `unknown API route ${req.method} ${p}`);
  });
}).listen(port, "127.0.0.1", () => console.log("mock on " + port));
