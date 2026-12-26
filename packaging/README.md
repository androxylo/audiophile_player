# Packaging Manifests (Templates)

These files are **templates** kept in-repo for reference and first-time submission.

The sources of truth once published are:

- **winget:** `microsoft/winget-pkgs` under `manifests/a/androxylo/AudiophilePlayer/`
- **Scoop:** `androxylo/scoop-bucket` under `bucket/audiophile-player.json`

Key fields:

- Package ID: `androxylo.AudiophilePlayer`
- Moniker / command: `audiophile-player`
- Installer type: Inno Setup (`Scope: machine`, `ElevationRequirement: elevatesSelf`, `MinimumOSVersion: 10.0.19045.0`)
- Manifest schema version: `1.28.0` (keep whatever `komac` emits on automated updates)

Automated updates run in `.github/workflows/release.yml` (`publish-packages` job) once
`ENABLE_PACKAGE_PUBLISH=true` and `WINGET_PAT` / `SCOOP_BUCKET_TOKEN` are configured in the
`packaging` GitHub Environment. See [docs/RELEASING.md](../docs/RELEASING.md).
