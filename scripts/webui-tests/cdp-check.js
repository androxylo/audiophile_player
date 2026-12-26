// Headless Chrome checks via CDP (node >= 22 global WebSocket).
// Usage: node cdp-check.js <demoUrl> <mockUrl|-> <shotDir> [mockV2Url]
//   demoUrl   file://…/index.html?demo=1   (scenarios are opened with &state=<name>)
//   mockUrl   http://127.0.0.1:8765/       mock of the CURRENT server (optional endpoints 404)
//   mockV2Url http://127.0.0.1:8766/       mock with the endpoints proposed in ap-10 and hostile strings
"use strict";
const { spawn } = require("child_process");
const fs = require("fs");
const os = require("os");
const path = require("path");
const [demoUrl, mockUrl, shotDir, mockV2Url] = process.argv.slice(2);
function findChrome() {
  const candidates = [
    process.env.CHROME,
    "C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe",
    "C:\\Program Files (x86)\\Google\\Chrome\\Application\\chrome.exe",
    process.env.LOCALAPPDATA ? path.join(process.env.LOCALAPPDATA, "Google", "Chrome", "Application", "chrome.exe") : null,
    "C:\\Program Files (x86)\\Microsoft\\Edge\\Application\\msedge.exe",
    "C:\\Program Files\\Microsoft\\Edge\\Application\\msedge.exe",
    "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
    "/usr/bin/google-chrome",
    "/usr/bin/chromium",
    "/usr/bin/chromium-browser",
  ].filter(Boolean);
  const found = candidates.find((p) => fs.existsSync(p));
  if (!found) throw new Error("No Chrome/Edge executable found. Set CHROME env var to a Chromium-based browser path.");
  return found;
}
const CHROME = findChrome();
const port = 9333;
const profile = path.join(os.tmpdir(), "ap-cdp-prof-" + process.pid);
const chrome = spawn(CHROME, ["--headless=new", "--disable-gpu", "--no-first-run", "--no-default-browser-check", `--remote-debugging-port=${port}`, `--user-data-dir=${profile}`, "about:blank"], { stdio: "ignore" });
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
let ws, id = 0; const pending = new Map(); const problems = [];
function cmd(method, params) { return new Promise((res, rej) => { const i = ++id; pending.set(i, { res, rej }); ws.send(JSON.stringify({ id: i, method, params: params || {} })); }); }
async function js(expr) { const r = await cmd("Runtime.evaluate", { expression: expr, awaitPromise: true, returnByValue: true }); if (r.exceptionDetails) throw new Error("eval failed: " + expr + " :: " + JSON.stringify(r.exceptionDetails).slice(0, 300)); return r.result.value; }
async function waitFor(expr, ms) { const end = Date.now() + (ms || 5000); while (Date.now() < end) { try { if (await js(expr)) return true; } catch { /* page loading */ } await sleep(150); } return false; }
async function shot(name, full) {
  if (!shotDir || shotDir === "-") return;
  fs.mkdirSync(shotDir, { recursive: true });
  const out = path.join(shotDir, `${name}.png`);
  if (!full) { const r = await cmd("Page.captureScreenshot", { format: "png" }); fs.writeFileSync(out, Buffer.from(r.data, "base64")); return; }
  // Full page: grow the viewport to the content height so fixed/sticky bars sit at the real bottom.
  const vw = await js(`window.innerWidth`), vh = await js(`window.innerHeight`);
  const ch = Math.min(4000, await js(`document.documentElement.scrollHeight`));
  await viewport(vw, ch); await sleep(400);
  const r = await cmd("Page.captureScreenshot", { format: "png" });
  fs.writeFileSync(out, Buffer.from(r.data, "base64"));
  await viewport(vw, vh); await sleep(200);
}
async function viewport(w, hgt) { await cmd("Emulation.setDeviceMetricsOverride", { width: w, height: hgt, deviceScaleFactor: 1, mobile: false }); }
async function go(url) { await cmd("Page.navigate", { url }); await sleep(1400); }
async function prefs(theme) { await js(`localStorage.setItem("ap.prefs", JSON.stringify({ theme: "${theme}", accent: "violet", tech: false }))`); }
const demo = (state) => demoUrl + (state ? "&state=" + state : "");
const results = [];
function check(name, cond) { results.push((cond ? "PASS " : "FAIL ") + name); }
const click = (sel) => js(`(() => { const n = document.querySelector(${JSON.stringify(sel)}); if (!n) throw new Error("missing ${sel.replace(/"/g, "'")}"); n.click(); return true; })()`);
const setVal = (sel, v) => js(`(() => { const i = document.querySelector(${JSON.stringify(sel)}); i.value = ${JSON.stringify(v)}; i.dispatchEvent(new Event("input", { bubbles: true })); i.dispatchEvent(new Event("change", { bubbles: true })); return true; })()`);
const text = (sel) => js(`(document.querySelector(${JSON.stringify(sel)}) || {}).textContent || ""`);
const visible = (sel) => js(`(() => { const n = document.querySelector(${JSON.stringify(sel)}); if (!n || n.closest("[hidden]")) return false; const r = n.getBoundingClientRect(); return r.width > 0 && r.height > 0; })()`);
const noOverflow = () => js(`document.documentElement.scrollWidth <= window.innerWidth && !Array.from(document.querySelectorAll("main *, header *, nav *")).some(n => { if (n.closest("[hidden]") || n.closest(".crumbs")) return false; const r = n.getBoundingClientRect(); return r.width > 0 && r.right > window.innerWidth + 1; })`);
const smallButtons = () => js(`Array.from(document.querySelectorAll("button")).filter(b => { if (b.closest("[hidden]") || b.closest("dialog:not([open])")) return false; const r = b.getBoundingClientRect(); return r.width > 0 && r.height > 0 && (r.height < 36 || r.width < 36); }).map(b => b.id || b.className + ":" + b.textContent.trim().slice(0, 20))`);
const nav = (v) => click(`.nav-btn[data-view="${v}"]`);

(async () => {
  let info; for (let i = 0; i < 40; i++) { try { info = await (await fetch(`http://127.0.0.1:${port}/json/list`)).json(); if (info.length) break; } catch { /* wait */ } await sleep(250); }
  const page = info.find((t) => t.type === "page");
  ws = new WebSocket(page.webSocketDebuggerUrl);
  await new Promise((r) => ws.addEventListener("open", r));
  ws.addEventListener("message", (m) => {
    const msg = JSON.parse(m.data);
    if (msg.id && pending.has(msg.id)) { const p = pending.get(msg.id); pending.delete(msg.id); msg.error ? p.rej(new Error(JSON.stringify(msg.error))) : p.res(msg.result); }
    if (msg.method === "Runtime.exceptionThrown") problems.push("EXC " + JSON.stringify(msg.params.exceptionDetails).slice(0, 400));
    if (msg.method === "Runtime.consoleAPICalled" && (msg.params.type === "error" || msg.params.type === "warning")) problems.push("CONSOLE " + JSON.stringify(msg.params.args).slice(0, 300));
    if (msg.method === "Log.entryAdded" && msg.params.entry.level === "error" && !/status of (400|401|403|404|409|415|422|503)|ERR_EMPTY_RESPONSE|ERR_INCOMPLETE_CHUNKED_ENCODING|ERR_CONNECTION_REFUSED/.test(msg.params.entry.text)) problems.push("LOG " + msg.params.entry.text.slice(0, 300) + " " + (msg.params.entry.url || ""));
    if (msg.method === "Page.javascriptDialogOpening") { problems.push("DIALOG (possible XSS) " + msg.params.message); cmd("Page.handleJavaScriptDialog", { accept: false }).catch(() => {}); }
  });
  await cmd("Runtime.enable"); await cmd("Log.enable"); await cmd("Page.enable");

  // ================= Demo, desktop, dark: playback + library (regression)
  await viewport(1280, 860);
  await go(demo()); await prefs("dark"); await go(demo());
  await click("#btn-shuffle-active"); await sleep(1200);
  const title = await text("#np-title");
  check("demo: shuffle starts a track (title=" + title + ")", title && title !== "Nothing playing");
  check("demo: chips rendered", (await js(`document.querySelectorAll("#np-chips li").length`)) >= 2);
  check("demo: exact upsampler & noise shaper shown on Now Playing", (await text("#sp-proc")).includes("gauss-apod-4m") || (await text("#sp-proc")).includes("sinc-steep-4m") || (await text("#sp-proc")).includes("gauss-hires-lp"));
  check("demo: noise shaper math shown on Now Playing", (await text("#sp-quant")).includes("ns-gentle-2") && (await visible("#headroom-math")));
  check("demo: progress visible", await visible("#np-progress"));
  check("demo: queue card (preview endpoint) visible", await visible("#queue-card"));
  check("demo: no LAN/phone pairing text anywhere", !(await js(`/pair(ing)? (a |your )?phone|QR code|\\bLAN\\b/i.test(document.body.textContent)`)));
  await shot("desktop-now-dark", true);
  await nav("library"); await sleep(900);
  check("demo: library lists folders", (await js(`document.querySelectorAll("#lib-list .lib-row.dir").length`)) >= 3);
  await click("#lib-list .lib-row.dir .lib-main"); await sleep(900);
  await click("#lib-list .lib-row.dir:not(.up) .lib-main"); await sleep(900);
  check("demo: navigated into album (files shown)", (await js(`document.querySelectorAll("#lib-list .lib-row.file").length`)) >= 2);
  check("demo: hash routing", (await js(`location.hash`)).includes("view=library"));
  await click("#lib-list .lib-row.file .lib-main"); await sleep(1000);
  check("demo: playing row highlighted", (await js(`document.querySelectorAll("#lib-list .lib-row.playing").length`)) === 1);
  check("demo: mini player shown off Now Playing", await visible("#mini"));
  await setVal("#lib-filter", "zzzz"); await sleep(300);
  check("demo: filter empty state", await visible("#lib-state"));
  await setVal("#lib-filter", ""); await sleep(300);
  await shot("desktop-library-dark");
  await nav("sound"); await sleep(500);
  check("demo: sound cards", (await js(`document.querySelectorAll("#sound-grid .setting").length`)) >= 5);
  check("demo: sound page links to Settings", await visible("#btn-sound-settings"));
  await shot("desktop-sound-dark", true);

  // ================= Settings: load, validate, browse, apply with confirmation, engine restart
  await nav("settings");
  check("settings: form shown (preview endpoint)", await waitFor(`!document.getElementById("settings-form").hidden`, 3000));
  check("settings: music folder filled", (await js(`document.getElementById("f-music_dir").value`)) === "D:\\Music");
  check("settings: DAC list (Automatic + 4 devices)", (await js(`document.querySelectorAll("#f-device input[type=radio]").length`)) === 5);
  check("settings: apply bar hidden when nothing changed", !(await visible("#settings-bar")));
  check("settings: old #view=device bookmark maps to Settings", await js(`(() => { location.hash = "#view=device"; return true; })()`) && await waitFor(`!document.getElementById("view-settings").hidden && location.hash === "#view=device"`, 1500));
  await setVal("#f-music_dir", "Music"); await sleep(200);
  check("settings: relative folder path rejected inline", (await js(`document.getElementById("m-music_dir").dataset.kind`)) === "error" && (await js(`document.getElementById("f-music_dir").getAttribute("aria-invalid")`)) === "true");
  check("settings: apply bar shows pending change", await visible("#settings-bar"));
  await click("#btn-settings-apply"); await sleep(300);
  check("settings: apply with an invalid field shows the error summary", await visible("#settings-errors") && !(await js(`document.getElementById("confirm-dialog").open`)));
  await click("#btn-browse");
  check("browse: folder dialog opens", await waitFor(`document.getElementById("folder-dialog").open`, 1500));
  check("browse: drives listed", await waitFor(`document.querySelectorAll("#fp-roots .chip-btn").length >= 3`, 2000));
  await js(`Array.from(document.querySelectorAll("#fp-roots .chip-btn")).find(b => b.textContent.includes("(E:)")).click()`);
  await waitFor(`Array.from(document.querySelectorAll("#fp-list .fp-item")).some(b => b.textContent.includes("FLAC"))`, 2000);
  await js(`Array.from(document.querySelectorAll("#fp-list .fp-item")).find(b => b.textContent.includes("FLAC")).click()`);
  await waitFor(`Array.from(document.querySelectorAll("#fp-list .fp-item")).some(b => b.textContent.includes("Hi-Res"))`, 2000);
  await js(`Array.from(document.querySelectorAll("#fp-list .fp-item")).find(b => b.textContent.includes("Hi-Res")).click()`);
  check("browse: FLAC count shown for the open folder", await waitFor(`document.getElementById("fp-status").textContent.includes("212 FLAC")`, 2000));
  await shot("desktop-folder-picker-dark");
  await click("#fp-choose"); await sleep(200);
  check("browse: choosing fills the field and closes the dialog", (await js(`document.getElementById("f-music_dir").value`)) === "E:\\FLAC\\Hi-Res" && !(await js(`document.getElementById("folder-dialog").open`)));
  check("settings: server dry-run validates the folder (ok + count)", await waitFor(`document.getElementById("m-music_dir").dataset.kind === "ok" && document.getElementById("m-music_dir").textContent.includes("212")`, 3000));
  check("settings: error summary clears once fixed", !(await visible("#settings-errors")));
  await setVal("#f-music_dir", "Z:\\Nowhere"); await sleep(1100);
  check("settings: non-existent folder rejected by the server check", await waitFor(`document.getElementById("m-music_dir").dataset.kind === "error"`, 2000));
  await setVal("#f-music_dir", "E:\\FLAC\\Hi-Res"); await sleep(900);
  await setVal("#f-upnp_name", ""); await sleep(100);
  check("settings: empty network name rejected", (await js(`document.getElementById("m-upnp_name").dataset.kind`)) === "error");
  await setVal("#f-upnp_name", "Living room");
  await js(`(() => { const c = document.getElementById("f-ultimate"); c.checked = false; c.dispatchEvent(new Event("change", { bubbles: true })); })()`);
  await sleep(300);
  check("settings: bar counts 3 changes + restart note", (await text("#settings-bar-text")).startsWith("3 changes") && (await text("#settings-bar-text")).includes("restarts"));
  await js(`window.scrollTo(0, 0)`); await sleep(200);
  await shot("desktop-settings-dark", true);
  await click("#btn-settings-apply");
  check("settings: confirmation dialog while playing (after track / now / cancel)", await waitFor(`document.getElementById("confirm-dialog").open && document.querySelectorAll("#confirm-actions button").length === 3`, 1500));
  check("settings: confirmation lists the changes", (await text("#confirm-body")).includes("E:\\FLAC\\Hi-Res") && (await text("#confirm-body")).includes("Living room"));
  await shot("desktop-settings-confirm-dark");
  await js(`document.querySelector('#confirm-actions button[value="now"]').click()`);
  check("settings: engine restarts (restarting state shown)", await waitFor(`document.body.dataset.engine === "restarting" && !document.getElementById("engine-panel").hidden || document.body.dataset.engine === "restarting"`, 2500));
  check("settings: engine back to running, playback resumed", await waitFor(`document.body.dataset.engine === "running" && document.getElementById("np-state").dataset.state === "playing"`, 5000));
  check("settings: saved values reloaded, bar hidden", (await js(`document.getElementById("f-music_dir").value`)) === "E:\\FLAC\\Hi-Res" && !(await visible("#settings-bar")));
  await setVal("#f-upnp_name", "Something else"); await sleep(100);
  await click("#btn-settings-discard"); await sleep(100);
  check("settings: discard restores the saved value", (await js(`document.getElementById("f-upnp_name").value`)) === "Living room" && !(await visible("#settings-bar")));
  // apply "after this track"
  await js(`(() => { const c = document.getElementById("f-ultimate"); c.checked = true; c.dispatchEvent(new Event("change", { bubbles: true })); })()`);
  await click("#btn-settings-apply");
  await waitFor(`document.getElementById("confirm-dialog").open`, 1500);
  await js(`document.querySelector('#confirm-actions button[value="after_track"]').click()`);
  check("settings: 'after this track' sets restart_pending notice", await waitFor(`!document.getElementById("np-restart").hidden`, 2000));

  // light theme screenshots of Settings + help dialog + now playing
  await click('[data-theme-choice="light"]'); await sleep(300);
  check("theme: light applied", (await js(`document.documentElement.getAttribute("data-theme")`)) === "light");
  await js(`window.scrollTo(0, 0)`);
  await setVal("#f-upnp_name", "Living room hi-fi"); await sleep(200);
  await shot("desktop-settings-light", true);
  await click("#btn-settings-discard");
  await click('[data-help="dac"]'); await sleep(300);
  check("help dialog opens", await js(`document.getElementById("help-dialog").open`));
  await shot("desktop-help-light");
  await js(`document.getElementById("help-dialog").close()`);
  await nav("now"); await sleep(400);
  const before = await js(`Number(document.getElementById("seek").value)`);
  await js(`document.dispatchEvent(new KeyboardEvent("keydown", { key: "ArrowRight", bubbles: true }))`); await sleep(1200);
  const after = await js(`Number(document.getElementById("seek").value)`);
  check(`keyboard seek +10s (${before} -> ${after})`, after >= before + 9);
  await shot("desktop-now-light");

  // ================= Waiting for DAC (dark + light), DAC lost, music folder missing
  for (const theme of ["dark", "light"]) {
    await prefs(theme); await go(demo("waiting_for_dac"));
    check(`waiting (${theme}): engine panel shown, hero hidden`, await visible("#engine-panel") && !(await visible("#np-hero")));
    if (theme === "dark") {
      check("waiting: plain-language title + wanted DAC named", (await text("#engine-title")) === "Waiting for your DAC…" && (await text("#engine-text")).includes("Chord Mojo 2"));
      check("waiting: retry countdown shown", /Next check in \d+ s/.test(await text("#engine-meta")));
    }
    await sleep(theme === "dark" ? 600 : 200);
    await shot(`desktop-waiting-dac-${theme}`);
  }
  await nav("library"); await sleep(700);
  check("waiting: banner on other sections", await visible("#engine-banner"));
  await click("#mini-play"); await sleep(300);
  check("waiting: play explains instead of failing", (await text("#toasts")).includes("Waiting for your DAC"));
  await nav("now"); await sleep(200);
  await click("#engine-settings");
  check("waiting: 'Choose another DAC' opens Settings", await waitFor(`!document.getElementById("view-settings").hidden && document.querySelectorAll("#f-device input").length >= 4`, 2500));
  check("waiting: saved DAC shown as Not connected", (await text("#f-device")).includes("Not connected"));
  await js(`Array.from(document.querySelectorAll("#f-device input")).find(i => i.value === JSON.stringify("RME ADI-2 DAC FS")).click()`);
  await sleep(150);
  await click("#btn-settings-apply");
  check("waiting: switching DAC (not playing) applies without a dialog and recovers", await waitFor(`document.body.dataset.engine === "running"`, 5000) && !(await js(`document.getElementById("confirm-dialog").open`)));
  await prefs("dark"); await go(demo("dac_lost"));
  check("dac lost: title", (await text("#engine-title")) === "Your DAC was disconnected");
  await click("#engine-retry");
  check("dac lost: 'Check now' reconnects (demo) and resumes", await waitFor(`document.body.dataset.engine === "running" && document.getElementById("np-state").dataset.state === "playing"`, 3000));
  await go(demo("music_folder_missing"));
  check("music folder missing: title + folder named", (await text("#engine-title")) === "Can't find your music folder" && (await text("#engine-text")).includes("E:\\FLAC"));

  // ================= Updates: banner (dark + light), notes, one-click flow with restart, failure, package manager, portable
  for (const theme of ["dark", "light"]) {
    await prefs(theme); await go(demo("update_available"));
    check(`update (${theme}): banner with Update now / What's new / Later`, await visible("#update-banner") && (await text("#upd-primary")) === "Update now" && await visible("#upd-notes") && await visible("#upd-later"));
    await shot(`desktop-update-banner-${theme}`);
  }
  await prefs("dark"); await go(demo("update_available"));
  await click("#upd-notes");
  check("update: release notes dialog (text list)", await waitFor(`document.getElementById("help-dialog").open && document.querySelectorAll("#help-body .notes-list li").length >= 3`, 2000));
  await js(`document.getElementById("help-dialog").close()`);
  check("update: Settings nav shows a dot", await visible(".nav-btn[data-view='settings'] [data-update-dot]"));
  await click("#upd-primary");
  check("update: downloading with progress", await waitFor(`document.getElementById("update-banner").dataset.state === "downloading" && !document.getElementById("upd-progress").hidden`, 2000));
  await sleep(900);
  await shot("desktop-update-progress-dark");
  check("update: verifying step shown", await waitFor(`document.getElementById("update-banner").dataset.state === "verifying"`, 5000));
  check("update: restart shown as 'Installing the update…' (not an error)", await waitFor(`document.querySelector(".conn-pill").dataset.conn === "offline" && document.getElementById("banner-title").textContent.includes("Installing the update")`, 12000));
  check("update: reconnects on the new version", await waitFor(`document.getElementById("about-kv").textContent.includes("v0.7.0") && document.getElementById("banner").hidden && document.getElementById("update-banner").hidden`, 15000));
  check("update: 'Updated to' toast", (await text("#toasts")).includes("Updated to version 0.7.0") || (await js(`document.getElementById("activity").textContent.includes("updated from 0.6.1 to 0.7.0")`)));
  await prefs("light"); await go(demo("update_failed"));
  await click("#upd-primary");
  check("update failure: error banner, nothing installed, Try again + manual link", await waitFor(`document.getElementById("update-banner").dataset.state === "failed"`, 8000) && (await js(`document.getElementById("update-banner").dataset.tone`)) === "err" && (await text("#upd-primary")) === "Try again" && await visible("#upd-manual") && (await text("#upd-text")).includes("couldn't be verified"));
  await shot("desktop-update-failed-light");
  await prefs("dark"); await go(demo("update_pkgmgr"));
  check("update (Scoop install): shows the scoop command, no one-click button", await visible("#upd-cmd") && (await text("#upd-cmd-text")) === "scoop update audiophile-player" && !(await visible("#upd-primary")));
  await go(demo("update_portable"));
  check("update (portable): in-place wording", (await text("#upd-text")).includes("replaces the program in its folder"));
  await click("#upd-later"); await sleep(600);
  check("update: Later hides the banner, Settings still says it's available", !(await visible("#update-banner")) && (await text("#upd-status")).includes("0.7.0 is available"));

  // ================= Narrow window (400 px)
  await prefs("dark");
  await viewport(400, 860);
  await go(demo());
  await click("#btn-play"); await sleep(1200);
  check("narrow: tab bar visible", await js(`getComputedStyle(document.querySelector(".tabbar")).display !== "none"`));
  check("narrow: sidebar hidden", await js(`getComputedStyle(document.querySelector(".sidebar")).display === "none"`));
  const small = await smallButtons();
  check("narrow: no visible buttons smaller than 36px (now): " + JSON.stringify(small), small.length === 0);
  check("narrow: no horizontal overflow (now)", await noOverflow());
  await shot("narrow-now-dark");
  await click('.tab-btn[data-view="library"]'); await sleep(900);
  await shot("narrow-library-dark");
  await click('.tab-btn[data-view="settings"]'); await waitFor(`!document.getElementById("settings-form").hidden`, 2500);
  await setVal("#f-upnp_name", "Study"); await sleep(200);
  const small2 = await smallButtons();
  check("narrow: no visible buttons smaller than 36px (settings): " + JSON.stringify(small2), small2.length === 0);
  check("narrow: no horizontal overflow (settings)", await noOverflow());
  await js(`window.scrollTo(0, 0)`);
  await shot("narrow-settings-dark", true);
  await go(demo("waiting_for_dac"));
  check("narrow: no horizontal overflow (waiting for DAC)", await noOverflow());
  await shot("narrow-waiting-dac-dark");
  await go(demo("update_available"));
  check("narrow: no horizontal overflow (update banner)", await noOverflow());
  await shot("narrow-update-banner-dark");

  // ================= Real-API mode against the mock of the CURRENT server (CSP enforced, XSS payloads, offline, 401)
  if (mockUrl && mockUrl !== "-") {
    await viewport(1280, 860);
    await go(mockUrl);
    await sleep(800);
    check("mock: SSE live", (await js(`document.querySelector(".conn-pill").dataset.conn`)) === "live");
    check("mock: DAC name shown as text (no element injection)", await js(`document.getElementById("dac-name").children.length === 0 && document.getElementById("dac-name").textContent.includes("<img")`));
    check("mock: optional endpoints hidden on 404 (queue, settings form, update banner, engine panel)", await js(`document.getElementById("queue-card").hidden && document.getElementById("settings-form").hidden && !document.getElementById("settings-unavailable").hidden && document.getElementById("update-banner").hidden && document.getElementById("engine-panel").hidden`));
    await js(`location.hash = "#view=library"`); await sleep(900);
    check("mock: evil file name rendered as text", await js(`document.querySelectorAll("#lib-list b, #lib-list img, #lib-list i").length === 0 && document.getElementById("lib-list").textContent.includes("<img src=x")`));
    await click("#lib-list .lib-row.file .lib-main"); await sleep(1200);
    check("mock: POST accepted (Origin/Sec-Fetch-Site ok) -> playing", (await js(`document.getElementById("np-state").dataset.state`)) === "playing");
    check("mock: title parsed from path", (await text("#np-title")).includes("<b>Bold<b>"));
    await js(`location.hash = "#view=library&dir=bad"`); await sleep(900);
    check("mock: bad dir token -> friendly error with recovery", await visible("#lib-state") && await visible("#lib-state-btn"));
    await click("#lib-state-btn"); await sleep(900);
    check("mock: recovery returns to library", (await js(`document.querySelectorAll("#lib-list .lib-row").length`)) >= 1);
    await js(`fetch("/__down")`); await sleep(4500);
    check("mock: server unreachable -> offline banner, progress frozen", (await js(`document.querySelector(".conn-pill").dataset.conn`)) === "offline" && await js(`!document.getElementById("banner").hidden`));
    await shot("mock-offline");
    await sleep(6000);
    check("mock: recovers to live after outage", ["live", "polling"].includes(await js(`document.querySelector(".conn-pill").dataset.conn`)) && await js(`document.getElementById("banner").hidden`));
    await js(`fetch("/__revoke")`); await sleep(3500);
    check("mock: session revoked -> signed-out banner", (await js(`document.querySelector(".conn-pill").dataset.conn`)) === "signedout" && await js(`!document.getElementById("banner").hidden`));
    await shot("mock-signedout");
  }

  // ================= Real-API mode against the v2 mock (proposed endpoints, hostile strings, 409/415/422 paths)
  if (mockV2Url) {
    await viewport(1280, 860);
    await go(mockV2Url); await sleep(900);
    const noEls = (sel) => js(`document.querySelectorAll(${JSON.stringify(sel + " b, " + sel + " img, " + sel + " script")}).length === 0`);
    check("v2: waiting-for-DAC from status, DAC name as text", await visible("#engine-panel") && (await text("#engine-text")).includes("<b>Evil</b>") && await noEls("#engine-panel"));
    check("v2: update banner from status", await visible("#update-banner") && (await text("#upd-title")).includes("0.7.0"));
    await click("#upd-notes");
    await waitFor(`document.getElementById("help-dialog").open`, 2000);
    check("v2: release notes rendered as text (no script element)", await noEls("#help-body") && (await text("#help-body")).includes("<script>"));
    await js(`document.getElementById("help-dialog").close()`);
    await shot("mock-v2-waiting-update");
    await js(`location.hash = "#view=settings"`);
    check("v2: settings form loaded via cookie-auth GET", await waitFor(`!document.getElementById("settings-form").hidden`, 3000));
    check("v2: device names rendered as text", await noEls("#f-device") && (await text("#f-device")).includes("<b>Evil</b>"));
    check("v2: choice labels rendered as text", await js(`Array.from(document.querySelectorAll("#f-filter option")).some(o => o.textContent.includes("<b>Evil</b>"))`));
    check("v2: field locked by command line is disabled and explained", await js(`document.getElementById("f-ultimate").disabled`) && await visible("#settings-locked-note"));
    await click("#btn-browse");
    await waitFor(`document.querySelectorAll("#fp-roots .chip-btn").length >= 1`, 2000);
    await click("#fp-roots .chip-btn");
    await waitFor(`document.querySelectorAll("#fp-list .fp-item").length >= 1`, 2000);
    check("v2: folder names rendered as text", await noEls("#folder-dialog") && (await text("#fp-list")).includes("<b>Evil</b>"));
    await js(`document.getElementById("folder-dialog").close()`);
    await setVal("#f-music_dir", "Z:\\nope");
    check("v2: server 422 field error shown on the field (as text)", await waitFor(`document.getElementById("m-music_dir").dataset.kind === "error" && document.getElementById("m-music_dir").textContent.includes("<b>Evil</b>")`, 3000) && await noEls("#m-music_dir"));
    await setVal("#f-music_dir", "C:\\Music2"); await sleep(900);
    await js(`Array.from(document.querySelectorAll("#f-device input")).find(i => i.value === JSON.stringify("Real DAC")).click()`);
    await sleep(100);
    await click("#btn-settings-apply");
    check("v2: POST /settings accepted (JSON, Origin, Sec-Fetch-Site) and engine recovers", await waitFor(`document.body.dataset.engine === "running"`, 4000));
    check("v2: 415 for a non-JSON POST (server side)", (await js(`fetch("/api/v1/settings", { method: "POST", body: "a=b", headers: { "Content-Type": "application/x-www-form-urlencoded" } }).then(r => r.status)`)) === 415);
    await click("#upd-later");
    check("v2: Later -> dismissed via POST", await waitFor(`document.getElementById("update-banner").hidden`, 3000));
  }

  console.log(results.join("\n"));
  console.log(problems.length ? "PROBLEMS:\n" + problems.join("\n") : "No JS exceptions / console errors / dialogs.");
  ws.close(); chrome.kill();
  await sleep(500);
  try { fs.rmSync(profile, { recursive: true, force: true }); } catch { /* ignore */ }
  process.exit(results.some((r) => r.startsWith("FAIL")) || problems.length ? 2 : 0);
})().catch(async (e) => { console.error("DRIVER ERROR", e); console.log(results.join("\n")); console.log(problems.join("\n")); chrome.kill(); await sleep(500); try { fs.rmSync(profile, { recursive: true, force: true }); } catch { /* ignore */ } process.exit(1); });
