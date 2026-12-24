# audiophile-player-stream-protocol

[![crates.io](https://img.shields.io/crates/v/audiophile-player-stream-protocol.svg)](https://crates.io/crates/audiophile-player-stream-protocol) [![docs.rs](https://docs.rs/audiophile-player-stream-protocol/badge.svg)](https://docs.rs/audiophile-player-stream-protocol)

The shared `no_std` kernel/user-mode ABI (IOCTL codes, packed structs, ring and timing math) between the player and its opt-in exclusive-mode ACX virtual render driver (`drivers/ap-exclusive-acx`). It has no dependencies and builds in `no_std` environments.

Part of [audiophile_player](https://github.com/androxylo/audiophile_player), published so that the end-user binaries can be installed from crates.io (`cargo install audiophile-player --locked`). The API follows the application's needs and is not stable.

## Usage

```rust
use audiophile_player_stream_protocol::{AP_STREAM_ABI_VERSION, DEVICE_WIN32_PATH};

fn main() {
    println!("ABI v{AP_STREAM_ABI_VERSION} at {DEVICE_WIN32_PATH}");
}
```

## Platform

Types are portable; the driver itself is Windows-only.

## Community

Official forum thread: [Super Best Audio Friends — Open-Source Audiophile Player](https://www.superbestaudiofriends.org/index.php?threads/opensource-audiophile-player.15837/)

## License

GPL-3.0-or-later. See [LICENSE](https://github.com/androxylo/audiophile_player/blob/main/LICENSE).
