# audiophile-player-output-win

[![crates.io](https://img.shields.io/crates/v/audiophile-player-output-win.svg)](https://crates.io/crates/audiophile-player-output-win) [![docs.rs](https://docs.rs/audiophile-player-output-win/badge.svg)](https://docs.rs/audiophile-player-output-win)

Zero-mixer Windows audio output: event-driven WASAPI Exclusive (with a push fallback) and direct WDM-KS WaveRT kernel streaming, plus device probing and process hygiene. The `verify` feature exposes hooks for the verification tools.

Part of [audiophile_player](https://github.com/androxylo/audiophile_player), published so that the end-user binaries can be installed from crates.io (`cargo install audiophile-player --locked`). The API follows the application's needs and is not stable.

## Platform

Windows-only: it uses Windows audio APIs and builds on Windows (MSVC toolchain). Other hosts are not supported.

## Community

Official forum thread: [Super Best Audio Friends — Open-Source Audiophile Player](https://www.superbestaudiofriends.org/index.php?threads/opensource-audiophile-player.15837/)

## License

GPL-3.0-or-later. See [LICENSE](https://github.com/androxylo/audiophile_player/blob/main/LICENSE).
