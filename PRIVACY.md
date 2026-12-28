# Privacy Policy — Audiophile Player

**Effective date:** 2026-12-28
**Publisher:** Androxylo

Audiophile Player is designed to run locally on your PC. **It does not collect, store, transmit, or sell any personal data, analytics, crash reports, listening history, or telemetry.**

## Local data

- **Music files:** Read-only. Audiophile Player only reads audio files from the folder(s) you choose in Settings or on the command line. It never modifies, tags, renames, moves, or deletes files in your music library.
- **Settings, filters, and logs:** Stored locally on your device in `%APPDATA%\audiophile-player\` and `%LOCALAPPDATA%\audiophile-player\`. On **Microsoft Store (MSIX)** installs, Windows redirects these folders into the app's private package storage (`%LOCALAPPDATA%\Packages\Androxylo.AudiophilePlayer_s88knvrjk8maw\LocalCache\...`), which Windows removes if you uninstall the Store app.

## Network access

- **Local Web UI:** Binds strictly to loopback (`127.0.0.1`) so only the local computer can access it. No data leaves your device.
- **UPnP AV renderer (optional):** When enabled, listens strictly on your local **Private** network (SSDP UDP `1900`, HTTP TCP `49152–49250`) so local control apps (such as BubbleUPnP) can discover and play to the renderer. Remote stream URLs requested by a local UPnP controller are fetched directly by your PC with SSRF protection blocking local host addresses.
- **Update checks:**
  - **Microsoft Store (MSIX) build:** Makes **zero** outbound internet requests for updates. All updates are delivered exclusively through Microsoft Store.
  - **Standalone GitHub builds (Setup / portable zip / Scoop / WinGet / bootstrap):** Perform an optional daily HTTPS check against `api.github.com` for newer releases (with `If-None-Match` and no identifiers or telemetry). You can disable this check with `--no-update-check`, `updates.check = false` in `config.toml`, or `AP_NO_UPDATE_CHECK=1`.

## Contact

Questions or privacy inquiries can be opened on the public issue tracker:
<https://github.com/androxylo/audiophile_player/issues>
