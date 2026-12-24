# audiophile-player-verify

[![crates.io](https://img.shields.io/crates/v/audiophile-player-verify.svg)](https://crates.io/crates/audiophile-player-verify) [![docs.rs](https://docs.rs/audiophile-player-verify/badge.svg)](https://docs.rs/audiophile-player-verify)

Independent `f64` loopback null-test suite, harshness and noise-transfer metrics, and the `audiophile-player-null` command-line tool for checking [Audiophile Player](https://github.com/androxylo/audiophile_player)'s output against a reference. It builds its own signal path from `audiophile-player-dsp` and `audiophile-player-output-win` with their `verify` features on, so it can test the pipeline without a DAC.

Installs the `audiophile-player-null` binary.

```sh
cargo install audiophile-player-verify --locked
audiophile-player-null --help
```

A synthetic CC0 24/96 FLAC fixture is embedded, so no source checkout is needed.

## Platform

Part of a Windows-only application (supported runtime: Windows 10/11 x64). It depends on the Windows output crate; other hosts are not supported.

## Community

Official forum thread: [Super Best Audio Friends — Open-Source Audiophile Player](https://www.superbestaudiofriends.org/index.php?threads/opensource-audiophile-player.15837/)

## License

GPL-3.0-or-later. See [LICENSE](https://github.com/androxylo/audiophile_player/blob/main/LICENSE).
