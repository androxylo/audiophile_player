# audiophile-player-source

[![crates.io](https://img.shields.io/crates/v/audiophile-player-source.svg)](https://crates.io/crates/audiophile-player-source) [![docs.rs](https://docs.rs/audiophile-player-source/badge.svg)](https://docs.rs/audiophile-player-source)

Audio sources: a local FLAC library (recursive shuffle, RAM decode, ReplayGain, STREAMINFO MD5), HTTP/UPnP lossless streams, and live capture from the opt-in exclusive-mode ACX virtual driver (`stream_capture`, used for Tidal Desktop Exclusive).

Part of [audiophile_player](https://github.com/androxylo/audiophile_player), published so that the end-user binaries can be installed from crates.io (`cargo install audiophile-player --locked`). The API follows the application's needs and is not stable.

## Platform

Part of a Windows-only application (supported runtime: Windows 10/11 x64). The code also compiles on other hosts, but is not supported or tested there. The `stream_capture` module needs the Windows driver at run time.

## Community

Official forum thread: [Super Best Audio Friends — Open-Source Audiophile Player](https://www.superbestaudiofriends.org/index.php?threads/opensource-audiophile-player.15837/)

## License

GPL-3.0-or-later. See [LICENSE](https://github.com/androxylo/audiophile_player/blob/main/LICENSE).
