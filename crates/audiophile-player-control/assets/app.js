const POLL_INTERVAL_MS = 1000;
const PROGRESS_TICK_MS = 500;

const el = {
  backendLabel: document.getElementById("backend-label"),
  errorBanner: document.getElementById("error-banner"),
  errorMessage: document.getElementById("error-message"),
  errorDismiss: document.getElementById("error-dismiss"),
  statusBadge: document.getElementById("status-badge"),
  trackTitle: document.getElementById("track-title"),
  trackFormat: document.getElementById("track-format"),
  progressRow: document.getElementById("progress-row"),
  seekSlider: document.getElementById("seek-slider"),
  timeElapsed: document.getElementById("time-elapsed"),
  timeDuration: document.getElementById("time-duration"),
  dacName: document.getElementById("dac-name"),
  modeName: document.getElementById("mode-name"),
  trackPeak: document.getElementById("track-peak"),
  peakSource: document.getElementById("peak-source"),
  decisionReport: document.getElementById("decision-report"),
  btnPlayRandom: document.getElementById("btn-play-random"),
  btnPlaySequential: document.getElementById("btn-play-sequential"),
  btnPrevious: document.getElementById("btn-previous"),
  btnPauseResume: document.getElementById("btn-pause-resume"),
  btnNext: document.getElementById("btn-next"),
  btnPlayFolder: document.getElementById("btn-play-folder"),
  statusLine: document.getElementById("status-line"),
  breadcrumbs: document.getElementById("breadcrumbs"),
  currentDirDisplay: document.getElementById("current-dir-display"),
  browserError: document.getElementById("browser-error"),
  browserList: document.getElementById("browser-list"),
  actionLog: document.getElementById("action-log"),
};

let currentDirToken = null;
let isPlaying = false;
let restartPending = false;
let eventSource = null;
let pollTimer = null;
let progressTimer = null;
let progressAnchor = null;
let isSeeking = false;
let seekInFlight = false;
let authLost = false;
let statusInFlight = false;
let browseSeq = 0;

function readHashDirToken() {
  const hash = window.location.hash;
  if (!hash || hash === "#") return null;
  const raw = hash.startsWith("#") ? hash.slice(1) : hash;
  const params = new URLSearchParams(raw);
  const token = params.get("dir");
  return token && token.length > 0 ? token : null;
}

function writeHashDirToken(token) {
  if (!token) return;
  const nextHash = `#dir=${encodeURIComponent(token)}`;
  if (window.location.hash !== nextHash) {
    window.location.hash = nextHash;
  }
}

function displayTrackName(fileName) {
  if (fileName.length > 5 && fileName.slice(-5).toLowerCase() === ".flac") {
    return fileName.slice(0, -5);
  }
  return fileName;
}

function formatTime(secs) {
  if (typeof secs !== "number" || !Number.isFinite(secs) || secs < 0) {
    return "0:00";
  }
  const total = Math.floor(secs);
  const h = Math.floor(total / 3600);
  const m = Math.floor((total % 3600) / 60);
  const s = total % 60;
  const ss = String(s).padStart(2, "0");
  if (h > 0) {
    return `${h}:${String(m).padStart(2, "0")}:${ss}`;
  }
  return `${m}:${ss}`;
}

function showError(message) {
  el.errorMessage.textContent = message;
  el.errorBanner.hidden = false;
}

function clearError() {
  el.errorMessage.textContent = "";
  el.errorBanner.hidden = true;
}

function setStatusLine(message) {
  el.statusLine.textContent = message;
}

function extractApiError(payload, fallback) {
  if (payload && typeof payload === "object") {
    if (payload.error && typeof payload.error === "object" && typeof payload.error.message === "string") {
      return payload.error.message;
    }
    if (typeof payload.error === "string") {
      return payload.error;
    }
  }
  return fallback;
}

function handleUnauthorized() {
  if (authLost) return;
  authLost = true;
  disconnectEvents();
  stopPolling();
  stopProgressTimer();
  progressAnchor = null;
  showError("Session expired or invalid. Run `audiophile-player open` to start a new browser session.");
  setStatusLine("Signed out — run `audiophile-player open` to reconnect.");
}

async function apiFetch(url, options = {}) {
  const resp = await fetch(url, {
    credentials: "same-origin",
    cache: "no-store",
    ...options,
  });
  let payload = null;
  try {
    payload = await resp.json();
  } catch {
    payload = null;
  }
  if (resp.status === 401) {
    handleUnauthorized();
    throw new Error(extractApiError(payload, "Unauthorized"));
  }
  if (!resp.ok) {
    throw new Error(extractApiError(payload, `Request failed (HTTP ${resp.status})`));
  }
  return payload;
}

async function runButtonAction(button, label, fn) {
  if (authLost || button.disabled) return;
  button.disabled = true;
  clearError();
  setStatusLine(`${label}…`);
  try {
    await fn();
    setStatusLine(`${label} sent.`);
    if (!isSseOpen()) {
      await fetchStatus();
    }
  } catch (err) {
    if (!authLost) {
      showError(err instanceof Error ? err.message : String(err));
      setStatusLine(`${label} failed.`);
    }
  } finally {
    button.disabled = false;
  }
}

function applyProgress(pos, dur) {
  if (isPlaying && pos !== null) {
    el.progressRow.hidden = false;
    const canSeek = dur !== null && dur > 0 && !authLost;
    el.seekSlider.disabled = !canSeek || seekInFlight;
    if (!isSeeking) {
      el.timeElapsed.textContent = formatTime(pos);
      if (canSeek) {
        el.seekSlider.max = String(dur);
        el.seekSlider.value = String(Math.min(pos, dur));
      } else {
        el.seekSlider.max = "100";
        el.seekSlider.value = "0";
      }
    }
    el.timeDuration.textContent = dur !== null && dur > 0 ? formatTime(dur) : "—";
  } else {
    isSeeking = false;
    el.progressRow.hidden = true;
    el.seekSlider.disabled = true;
    el.seekSlider.value = "0";
    el.timeElapsed.textContent = "0:00";
    el.timeDuration.textContent = "—";
  }
}

function tickProgressBar() {
  if (!isPlaying || !progressAnchor || authLost || document.visibilityState !== "visible") {
    stopProgressTimer();
    return;
  }
  if (isSeeking) return;
  const elapsed = Math.max(0, (performance.now() - progressAnchor.atMs) / 1000);
  let pos = progressAnchor.pos + elapsed;
  if (progressAnchor.dur !== null && progressAnchor.dur > 0 && pos > progressAnchor.dur) {
    pos = progressAnchor.dur;
  }
  applyProgress(pos, progressAnchor.dur);
}

function startProgressTimer() {
  if (authLost || progressTimer !== null || !isPlaying || !progressAnchor || document.visibilityState !== "visible") {
    return;
  }
  progressTimer = window.setInterval(tickProgressBar, PROGRESS_TICK_MS);
}

function stopProgressTimer() {
  if (progressTimer !== null) {
    window.clearInterval(progressTimer);
    progressTimer = null;
  }
}

function isSseOpen() {
  return eventSource !== null && typeof window.EventSource === "function" && eventSource.readyState === window.EventSource.OPEN;
}

function updateConnectionStatus() {
  if (authLost) return;
  if (restartPending) {
    setStatusLine("Restart pending after current track.");
  } else if (isSseOpen()) {
    setStatusLine("Connected (live).");
  } else {
    setStatusLine("Connected.");
  }
}

function renderStatus(data) {
  isPlaying = Boolean(data.is_playing);
  restartPending = Boolean(data.restart_pending);
  const dacClaimed = Boolean(data.dac_claimed);
  const mode = typeof data.mode === "string" ? data.mode : "Paused (DAC released)";
  const backend = typeof data.output_backend === "string" ? data.output_backend : "WASAPI Exclusive";

  el.backendLabel.textContent = `${backend} · Zero Mixer`;
  el.dacName.textContent = typeof data.dac === "string" ? data.dac : "—";
  el.modeName.textContent = isPlaying ? mode : "Paused (DAC released)";

  if (isPlaying && dacClaimed) {
    el.statusBadge.className = "badge playing";
    el.statusBadge.textContent = mode;
    el.btnPauseResume.className = "btn pause";
    el.btnPauseResume.textContent = "Pause (Release DAC)";
  } else {
    el.statusBadge.className = "badge paused";
    el.statusBadge.textContent = "Paused (DAC released)";
    el.btnPauseResume.className = "btn resume";
    el.btnPauseResume.textContent = "Resume";
  }

  if (data.current_track) {
    el.trackTitle.textContent = data.current_track;
    el.trackFormat.textContent = data.current_format || (isPlaying ? "Playing" : "DAC released");
  } else {
    el.trackTitle.textContent = "Idle — DAC released";
    el.trackFormat.textContent = "DAC available to other exclusive players.";
  }

  const pos = typeof data.position_s === "number" && Number.isFinite(data.position_s) && data.position_s >= 0
    ? data.position_s
    : null;
  const dur = typeof data.duration_s === "number" && Number.isFinite(data.duration_s) && data.duration_s >= 0
    ? data.duration_s
    : null;
  if (isPlaying && pos !== null) {
    progressAnchor = { pos, dur, atMs: performance.now() };
    applyProgress(pos, dur);
    startProgressTimer();
  } else {
    progressAnchor = null;
    stopProgressTimer();
    applyProgress(null, null);
  }

  el.trackPeak.textContent = data.current_peak || "—";
  el.peakSource.textContent = data.peak_source || "—";

  if (data.current_decision) {
    el.decisionReport.textContent = data.current_decision;
    el.decisionReport.hidden = false;
  } else {
    el.decisionReport.textContent = "";
    el.decisionReport.hidden = true;
  }

  if (Array.isArray(data.recent_actions)) {
    const log = el.actionLog;
    const atBottom = log.scrollHeight - log.scrollTop - log.clientHeight < 24;
    log.textContent = data.recent_actions.join("\n");
    if (atBottom) log.scrollTop = log.scrollHeight;
  }

  updateConnectionStatus();
}

async function fetchStatus() {
  if (authLost || statusInFlight) return;
  statusInFlight = true;
  try {
    const data = await apiFetch("/api/v1/status");
    renderStatus(data);
  } catch (err) {
    if (!authLost) {
      setStatusLine(err instanceof Error ? err.message : "Status unavailable.");
    }
  } finally {
    statusInFlight = false;
  }
}

function makeBrowserRow(tag, label, onClick, isDir) {
  const li = document.createElement("li");
  li.className = "browser-row";
  const btn = document.createElement("button");
  btn.type = "button";
  btn.className = isDir ? "entry-btn dir" : "entry-btn file";

  const tagSpan = document.createElement("span");
  tagSpan.className = "entry-tag mono";
  tagSpan.textContent = tag;

  const nameSpan = document.createElement("span");
  nameSpan.className = "entry-name";
  nameSpan.textContent = label;

  btn.append(tagSpan, nameSpan);
  btn.addEventListener("click", () => onClick(btn));
  li.appendChild(btn);
  return li;
}

function renderBreadcrumbs(data) {
  el.breadcrumbs.replaceChildren();
  const crumbs = Array.isArray(data.breadcrumbs) ? data.breadcrumbs : [];
  if (crumbs.length === 0 && data.dir) {
    crumbs.push({ token: data.dir.token, name: data.dir.display });
  }
  crumbs.forEach((crumb, idx) => {
    if (idx > 0) {
      const sep = document.createElement("span");
      sep.className = "crumb-sep";
      sep.setAttribute("aria-hidden", "true");
      sep.textContent = "/";
      el.breadcrumbs.appendChild(sep);
    }
    const btn = document.createElement("button");
    btn.type = "button";
    btn.className = "crumb-btn";
    btn.textContent = crumb.name;
    if (idx === crumbs.length - 1) {
      btn.setAttribute("aria-current", "location");
    } else {
      btn.addEventListener("click", () => navigateToToken(crumb.token));
    }
    el.breadcrumbs.appendChild(btn);
  });
}

function renderBrowse(data) {
  currentDirToken = data.dir && typeof data.dir.token === "string" ? data.dir.token : null;
  el.currentDirDisplay.textContent = data.dir && data.dir.display ? data.dir.display : "";
  el.btnPlayFolder.disabled = !currentDirToken;
  renderBreadcrumbs(data);

  if (data.error) {
    el.browserError.textContent = data.error;
    el.browserError.hidden = false;
  } else {
    el.browserError.textContent = "";
    el.browserError.hidden = true;
  }

  const fragment = document.createDocumentFragment();
  if (data.parent && typeof data.parent.token === "string") {
    fragment.appendChild(
      makeBrowserRow("UP", ".. (Parent Folder)", () => navigateToToken(data.parent.token), true),
    );
  }

  const subdirs = Array.isArray(data.subdirs) ? data.subdirs : [];
  for (const sub of subdirs) {
    fragment.appendChild(
      makeBrowserRow("DIR", sub.name, () => navigateToToken(sub.token), true),
    );
  }

  const files = Array.isArray(data.files) ? data.files : [];
  for (const file of files) {
    fragment.appendChild(
      makeBrowserRow("FLAC", displayTrackName(file.name), (btn) => {
        runButtonAction(btn, `Playing ${displayTrackName(file.name)}`, () =>
          apiFetch("/api/v1/play-file", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ file_token: file.token }),
          }),
        );
      }, false),
    );
  }

  if (!data.parent && subdirs.length === 0 && files.length === 0 && !data.error) {
    const empty = document.createElement("li");
    empty.className = "browser-empty";
    empty.textContent = "No subfolders or .flac files in this folder.";
    fragment.appendChild(empty);
  }

  el.browserList.replaceChildren(fragment);
}

async function loadBrowse(dirToken) {
  if (authLost) return;
  const seq = ++browseSeq;
  const query = dirToken ? `?dir=${encodeURIComponent(dirToken)}` : "";
  try {
    const data = await apiFetch(`/api/v1/browse${query}`);
    if (seq !== browseSeq) return;
    renderBrowse(data);
  } catch (err) {
    if (seq !== browseSeq || authLost) return;
    showError(err instanceof Error ? err.message : String(err));
  }
}

function navigateToToken(token) {
  if (!token) return;
  const nextHash = `#dir=${encodeURIComponent(token)}`;
  if (window.location.hash !== nextHash) {
    // Let the `hashchange` listener drive the single browse fetch.
    window.location.hash = nextHash;
  } else {
    loadBrowse(token);
  }
}

function playCurrentFolder(button, order, label) {
  const body = currentDirToken ? { order, dir_token: currentDirToken } : { order };
  return runButtonAction(button, label, () =>
    apiFetch("/api/v1/play", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(body),
    }),
  );
}

function startPolling() {
  if (authLost || pollTimer !== null || document.visibilityState !== "visible") return;
  pollTimer = window.setInterval(fetchStatus, POLL_INTERVAL_MS);
}

function stopPolling() {
  if (pollTimer !== null) {
    window.clearInterval(pollTimer);
    pollTimer = null;
  }
}

function connectEvents() {
  if (authLost || eventSource !== null || document.visibilityState !== "visible") return;
  if (typeof window.EventSource !== "function") {
    startPolling();
    return;
  }
  const es = new window.EventSource("/api/v1/events");
  eventSource = es;

  es.addEventListener("open", () => {
    if (es !== eventSource || authLost) return;
    stopPolling();
    updateConnectionStatus();
  });

  es.addEventListener("status", (ev) => {
    if (es !== eventSource || authLost) return;
    let data = null;
    try {
      data = JSON.parse(ev.data);
    } catch {
      return;
    }
    if (data && typeof data === "object") {
      stopPolling();
      renderStatus(data);
    }
  });

  es.addEventListener("error", () => {
    if (es !== eventSource || authLost) return;
    if (es.readyState === window.EventSource.CLOSED) {
      eventSource = null;
      startPolling();
    } else {
      setStatusLine("Reconnecting…");
    }
    fetchStatus();
  });
}

function disconnectEvents() {
  if (eventSource !== null) {
    eventSource.close();
    eventSource = null;
  }
}

el.errorDismiss.addEventListener("click", clearError);

el.btnPlayRandom.addEventListener("click", () => {
  playCurrentFolder(el.btnPlayRandom, "random", "Play Folder (Random)");
});

el.btnPlaySequential.addEventListener("click", () => {
  playCurrentFolder(el.btnPlaySequential, "sequential", "Play Folder (In Order)");
});

el.btnPlayFolder.addEventListener("click", () => {
  playCurrentFolder(el.btnPlayFolder, "sequential", "Play this folder");
});

el.btnPrevious.addEventListener("click", () => {
  runButtonAction(el.btnPrevious, "Previous", () =>
    apiFetch("/api/v1/previous", { method: "POST" }),
  );
});

el.seekSlider.addEventListener("input", () => {
  if (!isPlaying || el.seekSlider.disabled) return;
  isSeeking = true;
  const target = Number(el.seekSlider.value);
  if (Number.isFinite(target) && target >= 0) {
    el.timeElapsed.textContent = formatTime(target);
  }
});

el.seekSlider.addEventListener("change", async () => {
  const target = Number(el.seekSlider.value);
  isSeeking = false;
  if (!isPlaying || authLost || seekInFlight || !Number.isFinite(target) || target < 0) {
    return;
  }
  seekInFlight = true;
  el.seekSlider.disabled = true;
  clearError();
  setStatusLine(`Seeking to ${formatTime(target)}…`);
  try {
    const resp = await apiFetch("/api/v1/seek", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ position_s: target }),
    });
    const applied = typeof resp.position_s === "number" && Number.isFinite(resp.position_s)
      ? resp.position_s
      : target;
    if (progressAnchor) {
      progressAnchor = { pos: applied, dur: progressAnchor.dur, atMs: performance.now() };
      applyProgress(applied, progressAnchor.dur);
    }
    setStatusLine(`Seek to ${formatTime(applied)} sent.`);
    if (!isSseOpen()) {
      await fetchStatus();
    }
  } catch (err) {
    if (!authLost) {
      showError(err instanceof Error ? err.message : String(err));
      setStatusLine("Seek failed.");
    }
  } finally {
    seekInFlight = false;
    el.seekSlider.disabled = !(isPlaying && progressAnchor && progressAnchor.dur !== null && progressAnchor.dur > 0 && !authLost);
  }
});

el.btnPauseResume.addEventListener("click", () => {
  if (isPlaying) {
    runButtonAction(el.btnPauseResume, "Pause", () =>
      apiFetch("/api/v1/pause", { method: "POST" }),
    );
  } else {
    runButtonAction(el.btnPauseResume, "Resume", () =>
      apiFetch("/api/v1/resume", { method: "POST" }),
    );
  }
});

el.btnNext.addEventListener("click", () => {
  runButtonAction(el.btnNext, "Next", () =>
    apiFetch("/api/v1/next", { method: "POST" }),
  );
});

window.addEventListener("hashchange", () => {
  loadBrowse(readHashDirToken());
});

document.addEventListener("visibilitychange", () => {
  if (document.visibilityState === "visible") {
    fetchStatus().then(() => {
      if (!authLost && document.visibilityState === "visible") {
        connectEvents();
      }
    });
  } else {
    disconnectEvents();
    stopPolling();
    stopProgressTimer();
  }
});

(async function init() {
  await fetchStatus();
  if (!authLost) {
    await loadBrowse(readHashDirToken());
    connectEvents();
  }
})();
