# audiophile-player-upnp

[![crates.io](https://img.shields.io/crates/v/audiophile-player-upnp.svg)](https://crates.io/crates/audiophile-player-upnp) [![docs.rs](https://docs.rs/audiophile-player-upnp/badge.svg)](https://docs.rs/audiophile-player-upnp)

A pure-Rust UPnP AV MediaRenderer: SSDP discovery, AVTransport, ConnectionManager, RenderingControl and GENA eventing, with gapless next-track support. Entry points are `UpnpRendererServer` and `UpnpRendererConfig`.

Part of [audiophile_player](https://github.com/androxylo/audiophile_player), published so that the end-user binaries can be installed from crates.io (`cargo install audiophile-player --locked`). The API follows the application's needs and is not stable.

## Platform

Part of a Windows-only application (supported runtime: Windows 10/11 x64). The code also compiles on other hosts, but is not supported or tested there.

## Community

Official forum thread: [Super Best Audio Friends — Open-Source Audiophile Player](https://www.superbestaudiofriends.org/index.php?threads/opensource-audiophile-player.15837/)

## License

GPL-3.0-or-later. See [LICENSE](https://github.com/androxylo/audiophile_player/blob/main/LICENSE).
