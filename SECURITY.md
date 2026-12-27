# Security Policy

## Supported Versions

Only the latest release on `main` receives security fixes and signed release updates.

## Reporting a Vulnerability

Please report security issues privately through GitHub Security Advisories at
<https://github.com/androxylo/audiophile_player/security/advisories/new> instead of opening a public issue.

## Security Architecture

- **Strictly local Web UI (`127.0.0.1` only):** The control server binds exclusively to IPv4 loopback (`127.0.0.1`, ports `8085..=8199`), uses single-use 60 s login nonces and ephemeral `HttpOnly; SameSite=Strict` cookies, enforces strict `Host` / `Origin` / `Sec-Fetch-Site` checks, and applies a strict Content Security Policy. Remote access over the LAN or internet is intentionally unsupported.
- **Private-only firewall rule:** Windows Setup creates an inbound Windows Firewall rule restricted strictly to **Private** network profiles (`profile=private`). Public networks are never permitted, and the player warns if Windows reports a Public network profile.
- **Remote-only UPnP SSRF protection:** Remote UPnP control points cannot point the renderer at any local host interface IP or loopback address.
- **Read-only music library:** Playback, scanning, metadata extraction, and MCP tools never write, rename, tag, or delete files in your music folder.
- **Opt-in kernel driver excluded from Setup:** The optional ACX virtual render driver for exclusive desktop-app capture (e.g. TIDAL desktop app) is never bundled inside the Windows Setup installer or installed automatically.

## Release Signing (Minisign 2.x / SLH-DSA)

Release `SHA256SUMS` manifests are signed in CI with **Minisign 2.x** (post-quantum **SLH-DSA-SHA2-128s**) and verified automatically against the public keys compiled into `audiophile-player` (`crates/audiophile-player-engine/src/update/keys.rs`) before any update binary is downloaded or executed.

| Slot | Key file | Key ID | Public key |
|---|---|---|---|
| Current (primary) | `audiophile-player.pub` | `963271384a3cce62` | `U0yWMnE4SjzOYoNnb5Iii84ZYMlUwtAdSyiNmZ4sIO+hpJjqgYIJ6b3X` |
| Next (rotation) | `audiophile-player-next.pub` | `bfc581add8c8e1d5` | `U0y/xYGt2Mjh1R1Kod8VvcJacSLtm5fCpQUdqAx8V7wEBbqStU3Y/1g+` |

### Verifying downloads

Each release has `SHA256SUMS` (hashes of every file) and `SHA256SUMS.minisig` (its signature). Verification requires **Minisign 2.x** (older 0.x builds cannot verify post-quantum SLH-DSA signatures).

```powershell
minisign -V -P U0yWMnE4SjzOYoNnb5Iii84ZYMlUwtAdSyiNmZ4sIO+hpJjqgYIJ6b3X -m SHA256SUMS -x SHA256SUMS.minisig
$h = (Get-FileHash .\audiophile-player-setup-vX.Y.Z-win-x64.exe -Algorithm SHA256).Hash.ToLower()
Select-String -Path .\SHA256SUMS -Pattern $h -SimpleMatch
gh attestation verify .\audiophile-player-setup-vX.Y.Z-win-x64.exe -R androxylo/audiophile_player
```

The in-app updater performs signature and SHA-256 verification automatically. `cargo binstall` relies on HTTPS and crates.io metadata only; it does not check `SHA256SUMS.minisig`.

The updater enforces:
- Signature matches one of the two embedded public keys (legacy non-prehashed Ed25519 is rejected).
- Signed trusted comment equals `audiophile-player version:<tag> file:SHA256SUMS` verbatim (anti-mix-and-match).
- Target release version is strictly greater than the currently running version (anti-rollback).
- Downloaded binary SHA-256 (computed via Windows BCrypt) matches the signed `SHA256SUMS` line before execution.

### Key rotation & compromise policy

- **Planned rotation:** The next public key is shipped in slot 1 at least one release before signing switches to it.
- **Key compromise:** A new release is signed with the pre-staged next key (slot 1) and removes the compromised key from slot 0. Installations older than the last release carrying the next key require a manual reinstall from GitHub Releases.

## Unsigned Windows Binaries (SmartScreen & Smart App Control)

Release binaries are currently **not Authenticode code-signed**:

- **Windows Defender SmartScreen** may show *"Windows protected your PC"* on manual downloads — verify the SHA-256/Minisign signature above, then click **More info → Run anyway**.
- **Windows 11 Smart App Control (SAC):** On Windows 11 22H2+ installs where SAC is set to **On**, unsigned executables are blocked with no per-app bypass (including executables compiled from source). See [Windows warnings (unsigned app)](README.md#windows-warnings-unsigned-app).
- In-app updates downloaded via WinHTTP do not carry Mark-of-the-Web, so SmartScreen does not prompt on silent upgrades (Windows UAC still prompts once for Setup installs).

## Code signing policy

Free code signing provided by [SignPath.io](https://signpath.io/), certificate by [SignPath Foundation](https://signpath.org/) (onboarding in progress; releases before onboarding completes remain unsigned).

| Role | Maintainer |
|---|---|
| Author / Committer | `androxylo` |
| Reviewer | `androxylo` |
| Approver | `androxylo` |

- **Build provenance:** Release binaries (`audiophile-player.exe` and Windows Setup) are built exclusively by GitHub Actions on GitHub-hosted runners from public git tags; each signing request is manually approved. The optional ACX kernel driver (`drivers/ap-exclusive-acx`) is never submitted for user-mode code signing.
- **Privacy:** This program sends no telemetry or user data. The only outbound network request is the opt-out GitHub Releases update check (`updates.check = false` / `AP_NO_UPDATE_CHECK=1`).
