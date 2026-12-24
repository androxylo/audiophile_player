# audiophile-player-capture

[![crates.io](https://img.shields.io/crates/v/audiophile-player-capture.svg)](https://crates.io/crates/audiophile-player-capture) [![docs.rs](https://docs.rs/audiophile-player-capture/badge.svg)](https://docs.rs/audiophile-player-capture)

Calibrated mono `f64` microphone capture (for example a UMIK-1) over WASAPI, preferring Exclusive mode, built on `audiophile-player-output-win`. It is used for room measurement with [roomfir](https://github.com/androxylo/roomfir).

Part of [audiophile_player](https://github.com/androxylo/audiophile_player), published so that the end-user binaries can be installed from crates.io (`cargo install audiophile-player --locked`). The API follows the application's needs and is not stable.

## Platform

Windows-only: it uses Windows audio APIs and builds on Windows (MSVC toolchain). Other hosts are not supported.

## Community

Official forum thread: [Super Best Audio Friends — Open-Source Audiophile Player](https://www.superbestaudiofriends.org/index.php?threads/opensource-audiophile-player.15837/)

## License

GPL-3.0-or-later. See [LICENSE](https://github.com/androxylo/audiophile_player/blob/main/LICENSE).
