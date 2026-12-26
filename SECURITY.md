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
- **Opt-in kernel driver excluded from Setup:** The optional ACX virtual render driver for Tidal Desktop Exclusive Mode is never bundled inside the Windows Setup installer or installed automatically.

## Release Signing (Minisign 2.x / SLH-DSA)

Release `SHA256SUMS` manifests are signed in CI with **Minisign 2.x** (post-quantum **SLH-DSA-SHA2-128s**) and verified automatically against the public keys compiled into `audiophile-player` (`crates/audiophile-player-engine/src/update/keys.rs`) before any update binary is downloaded or executed.

| Slot | Key file | Key ID | Public key |
|---|---|---|---|
| Current (primary) | `audiophile-player.pub` | `963271384a3cce62` | `U0yWMnE4SjzOYoNnb5Iii84ZYMlUwtAdSyiNmZ4sIO+hpJjqgYIJ6b3X` |
| Next (rotation) | `audiophile-player-next.pub` | `bfc581add8c8e1d5` | `U0y/xYGt2Mjh1R1Kod8VvcJacSLtm5fCpQUdqAx8V7wEBbqStU3Y/1g+` |

### Manual verification

Download `SHA256SUMS`, `SHA256SUMS.minisig`, and the release asset from GitHub Releases, then run:

```powershell
minisign -V -P U0yWMnE4SjzOYoNnb5Iii84ZYMlUwtAdSyiNmZ4sIO+hpJjqgYIJ6b3X -m SHA256SUMS -x SHA256SUMS.minisig
Get-FileHash -Algorithm SHA256 .\audiophile-player-setup-vX.Y.Z-win-x64.exe
gh attestation verify .\audiophile-player-setup-vX.Y.Z-win-x64.exe -R androxylo/audiophile_player
```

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
- **Windows 11 Smart App Control (SAC):** On clean Windows 11 22H2+ installs with SAC enabled, unsigned executables may be blocked with no "Run anyway" button. Until code signing is added, users with SAC enabled can build from source (`bootstrap.ps1` or `cargo install audiophile-player --locked`).
- In-app updates downloaded via WinHTTP do not carry Mark-of-the-Web, so SmartScreen does not prompt on silent upgrades (Windows UAC still prompts once for Setup installs).
