# audiophile-player-core

[![crates.io](https://img.shields.io/crates/v/audiophile-player-core.svg)](https://crates.io/crates/audiophile-player-core) [![docs.rs](https://docs.rs/audiophile-player-core/badge.svg)](https://docs.rs/audiophile-player-core)

Domain types and shared logic: pure `f64` stereo buffers, 8fS (352.8 / 384 kHz) rate families, headroom policy, FLAC metadata, TOML configuration (`config.toml`), the Schema-3 filter database and the Schema-2 `my-filters.yaml` reader.

Part of [audiophile_player](https://github.com/androxylo/audiophile_player), published so that the end-user binaries can be installed from crates.io (`cargo install audiophile-player --locked`). The API follows the application's needs and is not stable.

## Usage

```rust
use audiophile_player_core::config::ALL_KNOWN_CONFIG_KEYS;

fn main() {
    for key in ALL_KNOWN_CONFIG_KEYS {
        println!("{key}");
    }
}
```

## Platform

Part of a Windows-only application (supported runtime: Windows 10/11 x64). The code also compiles on other hosts, but is not supported or tested there.

## Community

Official forum thread: [Super Best Audio Friends — Open-Source Audiophile Player](https://www.superbestaudiofriends.org/index.php?threads/opensource-audiophile-player.15837/)

## License

GPL-3.0-or-later. See [LICENSE](https://github.com/androxylo/audiophile_player/blob/main/LICENSE).
