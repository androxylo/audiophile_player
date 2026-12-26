# Releasing Audiophile Player

This guide covers releasing `audiophile_player`, maintaining Minisign 2.x release signing, and keeping companion repositories and package managers aligned.

## Prerequisites

1. GitHub **Environment `release`** configured on `androxylo/audiophile_player` (recommended: required reviewer = maintainer) with secrets:
   - `MINISIGN_KEY` — full contents of `audiophile-player.key` (offline backup stored securely outside the repo).
   - `MINISIGN_PASSWORD` — passphrase for `audiophile-player.key`.
2. GitHub **Environment `crates-io`** configured for Trusted Publishing (OIDC) across all 11 crates (`audiophile-player-*` and `audiophile-player`).
3. Recommended: GitHub branch/tag ruleset protecting `v*` tags so only maintainers can create or delete release tags.

## Immutable Release Policy

- Never overwrite a published (non-draft) GitHub Release. `release.yml` refuses to clobber existing published assets unless `allow_clobber=true` is explicitly passed on manual dispatch.
- If a fix is needed after publishing, bump the patch version (`0.7.1`) and cut a new tag.
- Prerelease tags (e.g. `v0.7.0-rc1`) automatically publish with `--prerelease=true --latest=false` and skip `crates.io` publishing.

## Standard Release Order (Cross-Repo Coupling)

`roomfir` depends on `audiophile-player-{core,dsp,output-win,capture,verify}` from crates.io:

1. **Bump & release `audiophile_player`:**
   - Update `[workspace.package].version` and `[workspace.dependencies]` versions in root `Cargo.toml`, plus `drivers/ap-exclusive-acx/Cargo.toml` & `Cargo.lock` (verify with `cargo metadata --manifest-path drivers/ap-exclusive-acx/Cargo.toml --locked`).
   - Move `Unreleased` notes to `## vX.Y.Z` in `docs/WHATS_NEW.md` (keep the 2-sentence **"For listeners"** summary at the top).
   - Verify locally: `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets --locked -- -D warnings`, `cargo test --release --workspace --locked`, and `cdp-check.js`.
   - Commit, push `main`, wait for CI green.
   - Tag and push: `git tag -a vX.Y.Z -m "Audiophile Player vX.Y.Z"` and `git push origin vX.Y.Z`.
2. **Wait for `release.yml` to finish all 3 jobs:**
   - `build-and-test` (static-CRT check, Inno Setup build, silent install/upgrade/uninstall smoke test with `/NORELAUNCH`, version-less `latest` copies, `SHA256SUMS`).
   - `publish-release` (build provenance attestations, pinned Minisign 2.0.1 signing & verification against embedded pubkey, draft-then-publish release).
   - `publish-crates` (OIDC publish of all 11 crates in dependency order).
3. **Package managers (automated after first submission):**
   - `publish-packages` in `.github/workflows/release.yml` automatically updates `androxylo/scoop-bucket` and submits a `microsoft/winget-pkgs` PR via `komac` once repository variable `ENABLE_PACKAGE_PUBLISH=true` and environment `packaging` secrets (`SCOOP_BUCKET_TOKEN`, `WINGET_PAT`) are configured.
   - **First-time manual setup:**
     1. Submit `audiophile-player-setup-vX.Y.Z-win-x64.exe` to Microsoft WDSI (<https://www.microsoft.com/wdsi/filesubmission>) to minimize Defender false positives (any AV flag fails winget validation).
     2. `androxylo/scoop-bucket` is live with `bucket/audiophile-player.json` — ensure the repo has the `scoop-bucket` topic and **Settings → Actions → General → Read and write permissions** enabled so Excavator auto-updates it.
     3. Run `komac new` / `wingetcreate new` to submit the initial PR to `microsoft/winget-pkgs` (expect 2–3 weeks moderator review).
   - Never hand-edit hashes into `packaging/` templates before tagging; see [packaging/README.md](../packaging/README.md).
4. **Bump `roomfir` (when releasing a new minor/major AP version):**
   - Update `audiophile-player-*` versions in `roomfir/Cargo.toml`, run `cargo update`, test, and tag `roomfir`.

## Minisign 2.x Key Rotation & Compromise Recovery

- Public keys live in `crates/audiophile-player-engine/src/update/keys.rs` (`UPDATE_PUBKEYS[0]` = current, `UPDATE_PUBKEYS[1]` = next) and in `SECURITY.md`.
- **Planned rotation:**
  1. Generate a new offline SLH-DSA keypair (`minisign -G`).
  2. Ship the new public key in `UPDATE_PUBKEYS[1]` at least one full release before switching.
  3. Update `MINISIGN_KEY` / `MINISIGN_PASSWORD` in GitHub Environment `release` and promote the new key to `UPDATE_PUBKEYS[0]` (with a fresh slot-1 backup key).
- **Compromise recovery:**
  1. Immediately replace `MINISIGN_KEY` / `MINISIGN_PASSWORD` with the pre-staged slot-1 key.
  2. Remove the compromised key from `UPDATE_PUBKEYS` and ship a new release signed with slot 1.
  3. Update `SECURITY.md` noting that clients older than the last release containing slot 1 must reinstall manually.
