# Windows installer: implementation plan

Status: implemented on `main` (target release: 0.6.0; Setup exe not yet tagged/published).
Audience: someone who has never opened a terminal. No AI agent needed.

## Decisions (made 2026-12-24)

| Topic | Decision |
|---|---|
| Installer technology | **Inno Setup** (6.3 or newer; 6.7.1 is preinstalled on `windows-latest`). Free for any use, and it does everything below in one script. |
| Signing | **Unsigned for now.** Signing becomes a separate CI step later (see [Later](#later-not-in-this-plan)). |
| Scope | **Per-machine.** One UAC prompt, files in `C:\Program Files\Audiophile Player\`, and a firewall rule for **Private** networks only. |
| Executables | **One exe: `audiophile-player.exe`.** The tray is a mode of that exe, not a second binary. The name stays the same. |
| Run mode | **Tray icon**, with no console window. The terminal CLI behaves exactly as it does today. |
| First-run setup | **Installer wizard pages** for the music folder and the DAC. Later, the tray's "Settings…" item will open web UI settings (roadmap step 5). |
| Kernel driver | **Never in the installer.** It stays a separate, opt-in zip. |

Rejected: WiX/MSI (needs a .NET tool install, and its Open Source Maintenance Fee terms are unclear), NSIS (not preinstalled, older UI), MSIX (sandboxed, awkward for a LAN server, and needs a trusted certificate to install outside the Store), Velopack (per-user only, so no firewall rule) and cargo-dist (it only offers a PowerShell installer).

## What the user experiences

1. They download `audiophile-player-setup-v0.6.0-win-x64.exe` from the GitHub Release.
2. SmartScreen warns because the installer is unsigned. The README and release notes show the two clicks: **More info → Run anyway**.
3. They accept the UAC prompt.
4. **Music folder** page: a folder picker, defaulting to `%USERPROFILE%\Music`.
5. **DAC** page: a list of output devices with the auto-selected one preselected, plus an **Automatic** option.
6. Optional tasks: "Desktop shortcut" (off by default) and "Start with Windows" (off).
7. On the Finish page, **Launch Audiophile Player** is ticked. A tray icon appears and the web UI opens in the browser.
8. After that, clicking the Start Menu entry opens the web UI if the player is already running, or starts it if not. It never shows an error just because the player is already running.
9. To uninstall, the user goes to Settings → Apps, or picks Uninstall from the Start Menu. The music library and `%APPDATA%\audiophile-player` are left in place (the uninstaller says so).

## Work items

Each item can be merged on its own. Do them in this order.

### 1. Spike: a console app that can start without a console (1 day, needs a Windows 11 VM)

The tray has to start with no console window, while terminal use, exit codes and **MCP over stdio pipes** keep working. Try A first and fall back to B.

- **A. Manifest `consoleAllocationPolicy=detached`** (newer Windows 11 builds; check which builds support it).
  - Started from Explorer or a shortcut, the exe gets no console.
  - In CLI mode, call `AllocConsoleWithOptions(ALLOC_CONSOLE_MODE_DEFAULT)` first, which attaches to the parent terminal.
  - Check that stdin/stdout pipes inherited from an MCP client still work without that call.
- **B. Fallback that works on all Windows versions.**
  - In tray mode, if `GetConsoleProcessList` returns 1 (the console is ours alone, so we were started from Explorer), call `FreeConsole()`.
  - The cost is a console window flashing for about 100 ms. Shortcuts set `WindowStyle=Minimized`, so it's only a taskbar blink.

Exit criteria:
- `audiophile-player --version`, `status --json` and `mcp` all work from cmd, PowerShell and Windows Terminal, with correct exit codes.
- `claude mcp add … -- audiophile-player mcp` still works.
- A double-click shows no console, or only the blink in B.

Write the result into this file.

**Spike result (2026-12-24, Windows 11 26H2 Build `26300.0`, Windows SDK `10.0.26100.0` `mt.exe`):**
**Option A (`consoleAllocationPolicy=detached`) wins on Windows 11 24H2+ (Build 26100+), paired with Option B (`FreeConsole()` fallback when `GetConsoleProcessList == 1` and `hwnd != 0` / non-redirected stdio) for Windows 10 and Windows 11 < 24H2.**
- Embedded manifest with `<consoleAllocationPolicy xmlns="http://schemas.microsoft.com/SMI/2024/WindowsSettings">detached</consoleAllocationPolicy>` on a `/SUBSYSTEM:CONSOLE` binary (`mt.exe -inputresource` confirmed).
- Control binary (no manifest) via `ShellExecute` (Explorer-like): `hwnd=0x4807dc`, `console_procs=1`, `h_in/h_out/h_err` type `2` (`FILE_TYPE_CHAR`) — Windows spawned a new console window.
- Detached-manifest binary via `ShellExecute` (no hidden flag) and via `DETACHED_PROCESS`: `hwnd=0x0`, `console_procs=0`, `h_in/h_out/h_err` = `0x0` — zero console window and zero flash.
- Detached-manifest binary from PowerShell (`console_procs=4`) and `cmd.exe /c` (`console_procs=5`): `--version`, `--exit7` (exit code `7`), and piped stdin/stdout (`t=3`) all work normally with no `AllocConsoleWithOptions` call needed.
- Detached-manifest binary via `CREATE_NO_WINDOW` with redirected stdin/stdout/stderr pipes (MCP client pattern): `stdout` echoed JSON-RPC payload verbatim, `exit=0`, handles type `3` (`FILE_TYPE_PIPE`).
- Auto-tray rule: when `args.is_empty()`, enter tray mode if `console_procs == 0` (Win 11 24H2+ Explorer/shortcut launch) or if `console_procs == 1` with non-redirected console handles (Win 10 / Win 11 < 24H2 Explorer launch, calling `FreeConsole()`). CLI invocations with `console_procs >= 2` or redirected pipes/files stay in normal CLI mode.

### 2. Windows resources and static CRT (small)

- **No `vcruntime140.dll` dependency.**
  - Add `.cargo/config.toml` with:
    ```toml
    [target.x86_64-pc-windows-msvc]
    rustflags = ["-C", "target-feature=+crt-static"]
    ```
  - Check with `dumpbin /dependents` in CI. Fail the build if `VCRUNTIME140.dll` shows up.
  - This doesn't change crates.io installs; anyone building there already has MSVC, which installs the runtime.
- **Icon, version info and manifest** via `crates/audiophile-player/build.rs` and the `winresource` crate (MIT), as a Windows-target build-dependency only.
  - Embed `assets/audiophile-player.ico` (copy it into the crate and add it to `include`).
  - Set `FileVersion`/`ProductVersion` from `CARGO_PKG_VERSION`, ProductName "Audiophile Player", and the GPL-3.0-or-later copyright.
  - The manifest declares per-monitor DPI awareness, supported OS GUIDs, and the spike's `consoleAllocationPolicy` if A wins.
  - Effect: Explorer, the taskbar, Task Manager and the firewall prompt show a real name and icon instead of a blank exe.
- **Test:** a Windows CI job reads the version resource with `(Get-Item exe).VersionInfo` and compares it to Cargo.toml.

### 3. Tray mode inside `audiophile-player.exe` (main work, about 3–5 days)

**How tray mode starts.**
- A new flag `--tray` on the default play mode, registered in `cli_spec.rs` with `CLI.md` regenerated.
- It also turns on automatically when the exe has no arguments and was started from Explorer (no parent console, as detected in the spike).
- Run from a terminal with no arguments, it behaves as today.

**Where the code goes.** `crates/audiophile-player-engine/src/tray.rs`, `#[cfg(windows)]`, using raw `windows-sys` like the rest of the workspace. That means no new crate to publish and no `tray-icon`/`winit` dependencies.
- A message-only window plus `Shell_NotifyIconW` with NIM_ADD / NIM_MODIFY / NIM_DELETE, a popup menu from `TrackPopupMenu`, and a message loop on the main thread.
- Re-add the icon when Explorer restarts (the `TaskbarCreated` registered message).

**Engine wiring.** The engine already runs on worker threads. The tray holds the same `Arc<SharedControl>` that the HTTP server gets:
- commands go through `submit_command(ControlCommand::…)`;
- state is read with `snapshot()`, polled every 1 s only while the menu is open, and every 5 s otherwise for the tooltip.

Nothing goes over HTTP, so no token handling is needed.

**Menu:**

| Item | Action |
|---|---|
| **Open player** (default; also double-click and left-click) | Same code path as `open`: mint a nonce in-process and launch the browser |
| Pause / Resume | `ControlCommand` pause or resume, label follows `snapshot()` |
| Next track | `ControlCommand` next |
| — | |
| Start with Windows ✓ | Toggles `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\AudiophilePlayer` = `"<exe>" --tray` |
| Settings… | Disabled with the tooltip "coming soon". Will open the web UI settings page (roadmap step 5) |
| — | |
| Quit | `request_shutdown()`, wait for a clean exit (DAC released), remove the icon |

- **Tooltip:** "Audiophile Player: <track title>", trimmed to 127 characters (the Shell limit), or "Audiophile Player: idle".
- **Second launch.** A second `--tray` launch (from the Start Menu or by double-click) currently fails because of the `Local\AudiophilePlayer.Engine` mutex. In tray mode it must instead run `open` against the running instance and exit 0. CLI launches keep exit code 5.
- **Errors with no console.** Startup failures are console-only today: no device, music folder missing, no FLAC files, ports taken. In tray mode:
  - show a `MessageBoxW` with the error text and one line of advice, e.g. "Run the installer again to choose a music folder" or "Plug in and switch on your DAC, then start again";
  - include the log file path;
  - exit with the same exit code as today.
- **Logging.** In tray mode, send stderr to `%LOCALAPPDATA%\audiophile-player\logs\player.log`, rotating at 1 MiB with 3 files kept. Add a "Show log folder" item to the menu.
- **Windows shutdown and upgrades.**
  - Handle `WM_QUERYENDSESSION`/`WM_ENDSESSION` by shutting down cleanly, so logoff, shutdown and Inno's Restart Manager don't leave the DAC locked.
  - Handle the existing named shutdown event too.

**Tests:**
- Unit tests, platform-independent: tooltip text, menu-state calculation from a `ControlSnapshot`, and argument rules for tray, CLI and auto-tray.
- `doctor` gets a `tray` line: whether autostart is on and its target path, flagged if the target is stale.
- Manual checklist on a VM: icon appears, menu works, Quit releases the DAC, Explorer restart, a second launch opens the UI, logoff is clean.

### 4. Two small CLI additions the installer needs (small)

- `devices --names`: one friendly name per line, the auto-selected one prefixed with `* `.
  - Inno's Pascal has no JSON parser, and this keeps the installer from depending on JSON shape.
  - `--json` stays unchanged. Add it to `cli_spec.rs`.
- `config set music_dir` and `config set device` already exist, and so does `config unset device`. Check that both create `%APPDATA%\audiophile-player\config.toml` when it's missing, and that they quote paths with spaces correctly.

### 5. Inno Setup script: `installer/audiophile-player.iss` (about 2 days)

The CI passes in the version and the staging folder (the extracted app-only zip contents). Key parts:

```iss
#define AppVer GetEnv("AP_VERSION")
#define Stage  GetEnv("AP_STAGE_DIR")

[Setup]
AppId={{<fixed GUID, generate once, never change>}
AppName=Audiophile Player
AppVersion={#AppVer}
AppPublisher=androxylo
AppPublisherURL=https://github.com/androxylo/audiophile_player
DefaultDirName={autopf}\Audiophile Player
DefaultGroupName=Audiophile Player
PrivilegesRequired=admin
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0.19041
OutputBaseFilename=audiophile-player-setup-v{#AppVer}-win-x64
SetupIconFile={#Stage}\assets\audiophile-player.ico
UninstallDisplayIcon={app}\audiophile-player.exe
WizardStyle=modern
CloseApplications=yes
RestartApplications=no
DisableProgramGroupPage=yes
; GPL needs no acceptance, so no LicenseFile page. LICENSE is installed instead.

[Files]
Source: "{#Stage}\audiophile-player.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#Stage}\LICENSE";  DestDir: "{app}"
Source: "{#Stage}\THIRD-PARTY-LICENSES.txt"; DestDir: "{app}"
Source: "{#Stage}\docs\*"; DestDir: "{app}\docs"; Flags: recursesubdirs
; scripts\*.ps1 and install-receipt.yaml are NOT installed: the tray replaces the launcher shim.

[Tasks]
Name: desktopicon; Description: "Create a desktop shortcut"; Flags: unchecked
Name: autostart;   Description: "Start with Windows"; Flags: unchecked

[Icons]
Name: "{autoprograms}\Audiophile Player"; Filename: "{app}\audiophile-player.exe"; Parameters: "--tray"
Name: "{autodesktop}\Audiophile Player";  Filename: "{app}\audiophile-player.exe"; Parameters: "--tray"; Tasks: desktopicon

[Run]
; Firewall: program rule, Private profile only (UPnP on Public networks is deliberately not allowed).
Filename: "{sys}\netsh.exe"; Parameters: "advfirewall firewall delete rule name=""Audiophile Player"""; Flags: runhidden
Filename: "{sys}\netsh.exe"; Parameters: "advfirewall firewall add rule name=""Audiophile Player"" dir=in action=allow program=""{app}\audiophile-player.exe"" profile=private enable=yes"; Flags: runhidden
; Per-user config is written as the ORIGINAL (non-elevated) user, not the admin account.
; Each entry runs only when the user made a choice (Check:), so "Automatic" writes nothing.
Filename: "{app}\audiophile-player.exe"; Parameters: "config set music_dir {code:MusicDirArg}"; Flags: runasoriginaluser runhidden; Check: HasMusicDir
Filename: "{app}\audiophile-player.exe"; Parameters: "config set device {code:DeviceArg}";    Flags: runasoriginaluser runhidden; Check: HasDevice
Filename: "{app}\audiophile-player.exe"; Parameters: "--tray"; Description: "Launch Audiophile Player"; Flags: postinstall nowait skipifsilent runasoriginaluser

[UninstallRun]
Filename: "{app}\audiophile-player.exe"; Parameters: "stop --when now"; Flags: runhidden; RunOnceId: "StopPlayer"
Filename: "{sys}\netsh.exe"; Parameters: "advfirewall firewall delete rule name=""Audiophile Player"""; Flags: runhidden; RunOnceId: "DelFw"
```

The `[Code]` section adds the following:
- **Music folder page.** `CreateInputDirPage`, defaulting to the existing `music_dir` from `config show --json` when present, else `%USERPROFILE%\Music`. If the folder doesn't exist, offer "Use anyway?".
- **DAC page.** `CreateInputOptionPage`.
  - Fill it by extracting the exe to `{tmp}` (`ExtractTemporaryFile`) and running `devices --names` through `ExecAndCaptureOutput` (needs Inno 6.3 or newer).
  - The first option is **Automatic (recommended)**, which runs `config unset device`.
  - If no devices come back, show the page with only Automatic and a note: "No DAC found. Plug it in and switch it on, then press Back and Next to refresh."
- **Stop before upgrading.** In `PrepareToInstall`, if `{app}\audiophile-player.exe` exists, run `stop --when now` through `ExecAsOriginalUser` (`run.json` and the mutex are per-user and per-session). Restart Manager acts as the fallback.
- **Autostart task.** When ticked, write the `HKCU\…\Run` value as the original user by calling the exe, e.g. `audiophile-player.exe --tray-autostart on`. The value lives in that user's hive, not the admin's. That flag is a tiny hidden helper that shares code with the tray toggle.
- **Uninstall.** Remove the `HKCU` Run value the same way, best effort.
  - Known gap: if a different admin account approved the UAC prompt ("over-the-shoulder"), a stale Run entry may stay behind. `doctor` reports it.
- **Silent install** for future winget and CI: honour `/MUSICDIR=`, `/DEVICE=` and `/AUTOSTART=1` through `{param:…}`. With none given, write no config and rely on the automatic defaults.

### 6. Release workflow integration (`.github/workflows/release.yml`, small)

In `build-and-test`, after `package-release.ps1 -WithoutDriver`:

1. Stage: unzip the app zip into `dist\stage\`. The installer then ships exactly what the zip's allowlist approved.
2. Check the compiler: `iscc` must exist and be version 6.3 or newer. Fail with a clear error otherwise, and don't download Inno at run time.
3. Build: `iscc /Q installer\audiophile-player.iss` with `AP_VERSION` and `AP_STAGE_DIR` in `env:`. Follow the existing rule of no inline `${{ }}` in scripts.
4. Smoke test on the runner, which is admin, so per-machine works:
   - `setup.exe /VERYSILENT /SUPPRESSMSGBOXES /NORESTART /LOG=dist\install.log /MUSICDIR=%RUNNER_TEMP%\music`;
   - check that `{autopf}\Audiophile Player\audiophile-player.exe --version --json` matches the version;
   - check that `Get-NetFirewallRule -DisplayName "Audiophile Player"` exists with Profile=Private;
   - check that the uninstall key exists under `HKLM\…\Uninstall\{AppId}_is1`;
   - check that `config show --json` shows the music_dir;
   - run the silent uninstaller (`unins000.exe /VERYSILENT`) and check that the exe, the rule and the key are gone, and that `%APPDATA%\audiophile-player` is still there;
   - also do an upgrade-in-place run: install the same version twice.
5. Add `audiophile-player-setup-v$ver-win-x64.exe` to `SHA256SUMS`, add a `.sha256` file, and add it to the `attest-build-provenance` subject-path and the release asset list. Expose it as `setup_exe_name`, like the zip names.
6. Release notes: put the installer first.
   ```
   ## Install (Windows 10/11 x64)
   **Download and run [audiophile-player-setup-v$ver-win-x64.exe](…)**. Windows may say
   "Windows protected your PC" because the installer is not code-signed yet: click **More info → Run anyway**.
   ```
   Move the `bootstrap.ps1` build-from-source and `-Binary` commands under "Advanced / verifiable install". Keep the zip for portable use.

### 7. Documentation (small)

- README: a "Install (Windows)" row: download Setup, with the SmartScreen note and a screenshot of the tray menu. Keep the crates.io and `bootstrap.ps1` rows below it.
- `docs/QUICK_START.md`: a new first section, "Installed with Setup", covering the tray, the web UI and changing the folder/DAC (re-run Setup for now). The existing steps become "Advanced".
- `docs/GETTING_STARTED.md`: firewall behaviour, including "my Wi-Fi is set to Public, so phones can't see the renderer", plus logs and uninstall.
- `docs/WHATS_NEW.md` 0.6.0 entry, `docs/CLI.md` regenerated (`--tray`, `devices --names`), and `doctor` additions.
- `docs/PRODUCTIZATION.md` §4: mark "installer" as planned and link here.
- `llms.txt`/`AGENTS.md`: one line saying agents should still use the CLI/MCP, and that tray mode exists for humans.

### 8. `doctor` additions (small)

- Windows network profile for the LAN adapter UPnP binds to: warn when it's **Public**, since the firewall rule is Private-only.
- Whether the firewall rule exists and points at this exe path.
- Autostart: on or off, and whether the target is stale.
- Install kind: Setup (an `{app}` path under Program Files), zip, or cargo. Use it in hints so they never tell a Setup user to run `cargo`.

## Acceptance

- A clean Windows 11 VM with no VC++ redistributable and no developer tools: install from the GitHub Release, pick a folder and the DAC, and get music playing with no console window ever shown (or only the spike-B blink).
- BubbleUPnP or foobar2000 on the same Private network finds the renderer without any firewall prompt.
- Quit from the tray releases the DAC. Upgrading 0.6.0 → 0.6.1 with the player running keeps the config and needs no reboot.
- Uninstalling removes the program files, shortcuts, firewall rule and uninstall entry, and keeps the music and `%APPDATA%` config.
- CLI and MCP behaviour is byte-identical for agents. `cargo test --workspace` and the CLI schema snapshot tests pass.
- The release workflow publishes the Setup exe with SHA256 and a provenance attestation on every `v*` tag, with no manual steps.

## Later (not in this plan)

- **Signing.**
  - Apply to the SignPath Foundation (free; needs an OSS reputation, a published code-signing policy and an approval step per release), or use Azure Artifact Signing (about $10/month; individuals in the US/Canada only).
  - Either is one CI step between `iscc` and the hashing step. Sign the exe *and* the Setup.
  - SmartScreen reputation still builds up over time; EV certificates no longer skip that.
- **winget.** Use `vedantmgoyal9/winget-releaser` on release publish. It needs a one-time manual first submission, a fork of `winget-pkgs` and a classic PAT. The silent switches above already fit.
- **Microsoft Store** (free individual account, ID verification). It lists EXE installers but needs them signed, so do signing first.
- **Settings in the tray and web UI.** Roadmap step 5 replaces "re-run Setup to change folder/DAC" and turns on the tray's "Settings…" item.
- **ARM64** build and installer.

## Open questions (resolved 2026-12-24)

1. **`consoleAllocationPolicy` with MCP stdio pipes:** resolved by spike above — works cleanly on Windows 11 Build `26300.0`, paired with `FreeConsole()` fallback for Windows 10 / < 24H2.
2. **Public network firewall option:** resolved — **Private only**; Public/remote access is intentionally never enabled (too much risk). `doctor` warns when Windows marks the active network Public.
3. **Over-the-shoulder admin case:** `runasoriginaluser` writes config and autostart into the non-elevated user's hive; `doctor` flags stale autostart targets. Moving first-run config into the web UI remains part of roadmap step 5.
4. **Zip and `bootstrap.ps1`:** resolved — keep all no-Setup options (portable zip, `bootstrap.ps1`, and `cargo install`) forever alongside the Setup exe.
