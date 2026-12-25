# Productization: state, gaps and open paths

Status: **exploration notes, not a roadmap.** Verified against v0.6.0
code (file references are relative to `crates/`) or marked *open*. Decisions belong to the maintainer.

## 1. Where the product stands (v0.6.0, December 2026)

| Surface | State |
|---|---|
| Distribution | All 11 crates on crates.io (`cargo install audiophile-player --locked` works from crates.io alone). GitHub Releases ship the Windows Inno Setup installer (`audiophile-player-setup-v0.6.0-win-x64.exe`), portable zip, and `bootstrap.ps1` (all no-Setup paths remain supported permanently). |
| Runtime | Windows 10/11 x64 only (includes native `--tray` mode). The binary *compiles* on macOS/Linux and `help --json` works there, but `doctor` reports the OS as unsupported. |
| Control | Programmatic interfaces: stdio MCP (`audiophile-player mcp`, 25 tools) and the authenticated localhost HTTP API (`/api/v1`, OpenAPI 3.1 at `docs/openapi.json` and `GET /api/v1/openapi.json`). Built-in single-page Web UI (Step 2) served on loopback via `audiophile-player open`. UPnP AV renderer on the LAN (SSRF-filtered; advertises `Next` and PNG device icons). |
| Sibling tools | `roomfir` (room-correction and crossover filters, feeds `[convolution]`), `mqa-detector` (read-only FLAC library audit, independent). Both on crates.io. |

## 2. HTTP interface review

### 2.1 What exists

**Control server** (`audiophile-player-control/src/server.rs`). Always started and bound to `127.0.0.1`
only. The port is `--port` or `player.port`; without one it takes the first free port in 8085–8199. The URL
and a random bearer token are written to `run.json` (`%LOCALAPPDATA%\audiophile-player\run.json`, owner-only
ACL).

| Route | Auth | Notes |
|---|---|---|
| `GET /`, `GET /?dir=<token>` | none | HTML control page and folder browser |
| `GET /api/status` | none | Unversioned JSON (`playing`, `track`, `folder`, …) |
| `POST /action/{play-random,play-sequential,play-file,next,pause,resume}` | none | HTML form posts with a redirect response |
| `GET /api/v1/status` | Bearer | `ap.status/1` |
| `POST /api/v1/{play,play-file,pause,resume,next,shutdown}` | Bearer | JSON in and out. Errors are `{ok:false, error:"…"}` |

The MCP server is a client of `/api/v1` (`engine/src/mcp.rs`). MCP adds config, scan, options and
lifecycle tools that have no HTTP equivalent.

**UPnP renderer** (`audiophile-player-upnp`). On by default and bound to one auto-detected LAN IPv4
address, ports 49152–49250. SSDP runs on UDP 1900. It implements AVTransport (including
`SetNextAVTransportURI`, so gapless works), ConnectionManager, RenderingControl (fixed volume 100 by
design) and GENA eventing.

### 2.2 What is already good

- DNS-rebinding defence: an exact `Host` match, duplicate Host headers rejected, and anti-framing headers.
- Path validation rejects UNC, device and verbatim paths and anything outside the allowed root, before
  any filesystem call.
- Strict request limits and per-connection deadlines on both servers. Worker pools are bounded.
- GENA callbacks are restricted to private addresses that match the subscriber, so they cannot be used
  for SSRF.
- `ControlCommand` (`audiophile-player-control/src/state.rs`) is already one shared command model.

### 2.3 Gaps, prioritized

**P0: fix before advertising an HTTP API**

| # | Gap | Effort | Status |
|---|---|---|---|
| 1 | `/action/*` and `/api/status` are unauthenticated. Any local process, including other users' processes, can control playback. Put them behind the token, using a session cookie for the HTML page, or retire them in favour of `/api/v1`. | M | Done in v0.6.0 |
| 2 | `SetAVTransportURI` and stream redirects have no destination filter. Any LAN host can make the player GET any `http://` URL, including loopback, which is a blind SSRF (`audiophile-player-source/src/http_stream.rs`). Block loopback and link-local by default. | S | Done in v0.6.0 |
| 3 | There are two status shapes (`/api/status` and `ap.status/1`) and neither has position or duration. Keep one schema. | S | Done on `main` (post-v0.6.0) — single `ap.status/1` schema with `position_s` and `duration_s` |
| 4 | Errors are bare strings. Use `{ok, error:{code, message}}`, and give every response an `ap.*/1` schema tag. | S | Done in v0.6.0 |
| 5 | Names drift: `play_file` in MCP, `play-file` in HTTP. Publish OpenAPI for `/api/v1` and give MCP, HTTP and CLI one vocabulary. | S | Done on `main` (post-v0.6.0) — OpenAPI 3.1 spec (`docs/openapi.json`, `GET /api/v1/openapi.json`), cross-surface naming table (`x-ap-mcp-tool` / `x-ap-cli`), and `previous`/`seek` added to MCP |

**P1**

| # | Gap | Effort | Status |
|---|---|---|---|
| 6 | Advertise `Next` in `CurrentTransportActions`. It works, but the actions list is `Play,Stop,Pause,Seek` (`upnp/src/services.rs:273`, `state.rs:888`), so control points grey the button out. Add a device icon. | S | Done on `main` (post-v0.6.0) — `Next` advertised (v0.6.0) and embedded PNG `<iconList>` (32/48/256 px) served at `/icons/icon-*.png` |
| 7 | Server-sent events at `/api/v1/events`, fed from the same state as GENA, so clients stop polling. | M | Done on `main` (post-v0.6.0) — authenticated SSE with capped stream slots, live peak refresh, and Web UI fallback |
| 8 | Seek and previous over HTTP. | M | Done on `main` (post-v0.6.0) — `POST /api/v1/previous`, `POST /api/v1/seek`, local FLAC frame seek, UPnP seek/restart reuse, Web UI controls |
| 9 | HTTPS streams. Today they are rejected (`http_stream.rs`), which blocks streaming-service URLs pushed by BubbleUPnP or mconnect. | L | Done on `main` (post-v0.6.0) — Windows SChannel TLS 1.2/1.3 (`schannel 0.1.31`), redirect-scheme preservation, HTTPS→HTTP downgrade refusal, SSRF re-validation on every hop, and TLS `Range` resume |
| 10 | Opt-in LAN listener (`--http-bind`) with pairing or token auth, then mDNS. This is the prerequisite for a phone remote or Home Assistant. | L | Deferred — Private-only firewall policy; no Public/remote access |

**P2**: JSON library browse and queue, OpenHome services (Playlist, Product, Info, Time), a Home
Assistant integration, an opt-in CORS allowlist, and SSDP on IPv6 and multiple interfaces.

## 3. A combined release with an existing player or control point

The player is a UPnP renderer with a scriptable API, so "a full experience" means adding three
things: a **library** (media server), a **controller** (phone or web UI) and an **installer**. Talking over UPnP, HTTP
or a process boundary does not create a derivative work. Shipping separate programs in one installer is
*aggregation*, which GPL-3.0 allows as long as each component's license terms are honoured: license
texts and a source offer.

### 3.1 Candidates and license fit (with GPL-3.0-or-later)

Rows marked † were checked against the project's repository metadata on 2026-12-24. The others are
unverified; check the license file before acting.

| Role | Candidate | License | Bundle in our installer? |
|---|---|---|---|
| Library and web UI | Navidrome † | GPL-3.0 | Yes. It is a Subsonic API, not UPnP, so it needs a small adapter that drives our control API. |
| UPnP media server | Gerbera † | GPL-2.0 (check exact text) | Yes, as a separate program only (aggregation). Never link to it or copy code from it. |
| UPnP media server | MinimServer, Asset UPnP | proprietary | No. Document only. |
| Control point (Android) | BubbleUPnP, Hi-Fi Cast | proprietary | No. Document as recommended controllers. |
| Control point (desktop) | foobar2000 + foo_upnp | freeware + plugin | No. Document only. |
| Whole ecosystem | Music Assistant † | Apache-2.0 | It runs on its own host (HA add-on or Docker). It drives DLNA renderers today, so pairing needs no code. |
| Avoid linking | Jellyfin †, Kodi †, Universal Media Server † | GPL-2.0(-only) | Separate install at most. GPL-2.0-only code cannot be combined with GPL-3.0 code. |
| Build-it-ourselves | `rupnp` † (MIT/Apache-2.0), `axum` † (MIT), `symphonia` † (MPL-2.0) | permissive / MPL | Yes. They can be linked into the GPL-3.0 binary. |

### 3.2 Options, ranked by effort

1. **Document pairings and ship nothing extra.** Lowest effort and zero license risk. Publish a tested
   matrix (BubbleUPnP, Music Assistant, foobar2000, MinimServer or Gerbera) after fixing P0 #2 and P1 #6.
   *Recommended first step.*
2. **Bundle Navidrome plus an adapter.** Medium effort. Both sides are GPL-3.0 and talk over HTTP. Users
   get a mature web UI and Subsonic phone apps. Needs P0 #1–#5 and P1 #10.
3. **Built-in web remote**, grown in steps from today's control page. It is a single binary with no
   third-party update burden, and it has the lowest license risk. **Chosen as the immediate next step:
   see the roadmap in [section 6](#6-web-ui-incremental-roadmap).**
4. **OpenHome services in `audiophile-player-upnp`.** High effort. It unlocks Linn Kazoo and BubbleUPnP's
   OpenHome mode, and it is the "proper" audiophile-controller route.

## 4. Future exploration paths (too large to decide now)

- **Packaging:** an Inno Setup installer with tray mode is implemented for target v0.6.0 (see
  [WINDOWS_INSTALLER_PLAN.md](WINDOWS_INSTALLER_PLAN.md)). No-Setup options (portable zip, `bootstrap.ps1`, and `cargo install`) stay supported permanently; winget, signing and the Store come later.
- **Binary distribution from crates.io:** `cargo binstall` metadata pointing at GitHub release
  assets, so you get crates.io discovery without a compiler.
- **Windows service mode** instead of the per-user process, which matters for a headless appliance PC.
- **Cross-platform output** (CoreAudio hog mode, ALSA `hw:`). The DSP crates already build on macOS.
  The work is an output backend plus capture.
- **One "studio" front door:** a single binary or installer covering player, roomfir and mqa-detector,
  with one MCP server exposing all three tool sets.
- **Stable public API contract:** semver policy for `ap.*/1` schemas, `/api/v1` and MCP tool names.
- **MCP protocol version:** the server negotiates `2024-11-05`. Newer clients work today, but newer
  revisions (structured tool output, elicitation for confirmations) would suit the safety allowlist.

## 5. Open questions

1. Should the HTTP control API ever leave loopback, or is UPnP (plus OpenHome) the only LAN surface?
2. Keep the unauthenticated HTML page for convenience, or require the token everywhere?
3. Should the UPnP renderer stay **on by default** while being unauthenticated on the LAN, or become opt-in?
4. When a local or MCP play command and a UPnP controller conflict, who wins, and should UPnP state
   reflect locally started playback?
5. Which formats and transports are in scope next: MP3, AAC/ALAC, DSD, HTTPS?
6. Is `/api/v1` plus `ap.*/1` a public contract with semver guarantees?
7. Combined release: one installer (aggregation, with source offer and notices) or separate downloads?
   Who patches bundled third-party servers?
8. Naming and trademarks: "DLNA", Navidrome, Gerbera and similar names cannot be used in a product name
   without checking. Is a product name needed beyond the crate name?
9. Telemetry and update checks of any bundled component: off by default?
10. Is Windows-only a permanent scope decision or a current limitation?

## 6. Web UI: incremental roadmap

Today the web UI is a server-rendered HTML page (`audiophile-player-control/src/html.rs`, about 270
lines). It uses form posts to the unauthenticated `/action/*` routes and polls the unauthenticated
`/api/status` every second. Each step below can be released on its own and leaves the player usable.
**Only step 1 is specified in detail.** Later steps are re-planned after each release.

| Step | Goal | Reach | Depends on | Status |
|---|---|---|---|---|
| **1** | **Single-page UI on the authenticated `/api/v1`. Retire the unauthenticated routes.** | Same PC (loopback) | none | Done (v0.6.0) |
| 2 | Live updates: server-sent events at `/api/v1/events` (replaces polling), position and duration, seek and previous | Same PC | 1 | Done on `main` (post-v0.6.0) — SSE `/api/v1/events`, `position_s`/`duration_s`, Previous button, and interactive seek slider |
| 3 | LAN remote: opt-in `--http-bind`, pairing code to cookie, a mobile layout, mDNS `_audiophile._tcp` | Phone on the LAN | 2, P0 #2 | Open |
| 4 | Library: tag-based browse (artist, album) from the existing track DB, search, a queue | Phone on the LAN | 3 | Open |
| 5 | Settings and room correction: Ultimate Mode options, filter choice and convolution sets, using the same calls as the MCP `options_*` and `config_*` tools | Phone on the LAN | 4 | Open |

### Step 1 in detail: single-page UI on `/api/v1`

**Outcome.** Opening the control URL shows a modern single page: now playing, transport buttons, a folder
browser and a status line. Every action goes through the token-authenticated `/api/v1`. The
unauthenticated `/action/*` routes and `/api/status` are gone, which closes P0 #1. The UI stays
loopback-only, and there are no new crate dependencies.

**Constraints**
- No JS build step, no framework, and no CDN or remote fonts. The page must work offline, and the CSP
  forbids remote assets. Use plain ES modules and CSS, embedded with `include_str!`.
- No new dependencies in `audiophile-player-control`. Keep the hand-rolled server, its limits and its
  Host/Origin checks.
- Keep existing behaviour: one shared `ControlCommand` model, and path validation through `security.rs`.
- Keep the playback hot path untouched. The UI only reads snapshots and enqueues commands.

**1. Static assets** (new `crates/audiophile-player-control/assets/`)
- Add `index.html`, `app.js` and `app.css`. Serve them from `GET /`, `GET /app.js` and `GET /app.css`
  using `include_str!`.
- Set `Content-Type`, `Cache-Control: no-cache` and a strict CSP: `default-src 'self'; script-src 'self';
  style-src 'self'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'`. Inline scripts are
  no longer needed.
- Add `/assets/**` to the crate's `include` list in `Cargo.toml`, so the crates.io package still builds.

**2. Authentication: a token in a cookie, with no token in the URL**
- When the server starts, `run.json` records `url` (no live login nonce is persisted at startup). Add a
  **new** `audiophile-player open` subcommand that calls Bearer-authenticated `POST /api/v1/login-nonce`
  to mint a fresh single-use launch URL (`http://127.0.0.1:<port>/login?nonce=…`, 60 s TTL) and opens
  the browser; `open --json` omits `ui_url` so transcripts never capture an unused nonce. The desktop
  shortcut calls that subcommand. Register it in `cli_spec.rs`, so `docs/CLI.md` stays in sync.
- `GET /login?nonce=` checks the nonce in constant time (reuse `constant_time_eq` in `state.rs`), then
  sets `Set-Cookie: ap_session=<random>; HttpOnly; SameSite=Strict; Path=/`, and redirects to `/`. The
  nonce is then invalid.
- `/api/v1/*` accepts **either** `Authorization: Bearer <api token>` (CLI and MCP, unchanged) **or** the
  session cookie. A cookie-authenticated POST must also pass the existing Origin and Sec-Fetch-Site
  checks, which is the CSRF defence. Missing headers then mean reject, not accept.
- With no valid session, `GET /` serves a small "open via `audiophile-player open`" page and nothing
  else.

**3. API additions** (all under `/api/v1`, all returning JSON with a `schema` tag)
- `GET /api/v1/browse?dir=<token>` returns `ap.browse/1`:
  `{schema, dir:{token, display}, parent, breadcrumbs:[{token, name}], subdirs:[{token, name}], files:[{token, name}], error}`. It wraps
  the existing `list_folder_entries_in_root` and `encode_path_token`.
- `POST /api/v1/play` and `/api/v1/play-file` additionally accept path **tokens** (`{"dir_token": …}`,
  `{"file_token": …}`), so the browser never sends raw paths. Raw `folder` and `path` stay accepted for
  the CLI and MCP.
- Errors use `{ok:false, error:{code, message}}`, with codes such as `unauthorized`, `bad_request`,
  `path_rejected`, `not_found` and `busy`. Keep the old `error` string as `error.message`. Bump nothing
  else.

**4. UI (`app.js`, about 300 lines)**
- **Now playing card:** track, format, mode, DAC and backend, the filter decision and the peak (all fields
  from `ap.status/1`). The output-unavailable and paused states read "DAC released".
- **Transport:** Play random, Play in order, Pause/Resume (toggle), Next. Disable each button while its
  request is in flight. Show the error message from `error.message`.
- **Browser:** breadcrumb, subfolders, FLAC files. Click a file to play it; "Play this folder" plays the
  folder. Folder state lives in the URL hash, so reload and back work.
- Poll `GET /api/v1/status` every 1 s while the tab is visible (`visibilitychange`), and stop polling
  when it is hidden. Step 2 replaces this with SSE.
- Accessibility and layout: real `<button>` elements, visible focus, `aria-live="polite"` on now
  playing, dark/light via `prefers-color-scheme`. The layout is a single column under 600 px so it is
  ready for step 3.

**5. Removals**
- Delete `/action/*`, `/api/status` and the server-side HTML in `html.rs` once the new page passes its
  tests. Keep `render_status_json` only if `ap.status/1` uses it.
- Update docs together with the code: the control-page parts of `docs/QUICK_START.md` and
  `GETTING_STARTED.md`, plus the engine's embedded copies.

**6. Tests and acceptance**
- **Unit tests in `audiophile-player-control/tests/`:**
  - The nonce is single-use.
  - Cookie flags are present.
  - A cookie POST with a missing or foreign Origin gets a 403.
  - A Bearer request works without a cookie.
  - `/api/v1/browse` rejects tokens outside the root (reuse the traversal cases from `security.rs`).
  - `/action/*` returns 404.
  - All error bodies match `{ok, error:{code, message}}`.
- **Asset test:** every file referenced by `index.html` is served, and the CSP header is present.
- **Manual check on Windows:**
  - Start the player and run `audiophile-player open`.
  - Browse, play a file, pause (the DAC is released, and another app can open it), resume, next.
  - Restart the player; the old cookie is rejected and a fresh launch URL works.
- `cargo test --workspace` passes, and `cargo package -p audiophile-player-control` lists the assets.

**Out of scope for step 1:** LAN access, events, seek, library tags, settings, theming options.

**Step 1 open questions**
1. Is an `audiophile-player open` subcommand acceptable, or should the desktop shortcut read
   `run.json` itself?
2. Should session cookies survive a player restart (persisted secret) or not (current proposal)?
3. Remove `/api/status` immediately, or keep it for one release behind a deprecation header?
