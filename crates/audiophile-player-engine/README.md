# audiophile-player-engine

[![crates.io](https://img.shields.io/crates/v/audiophile-player-engine.svg)](https://crates.io/crates/audiophile-player-engine) [![docs.rs](https://docs.rs/audiophile-player-engine/badge.svg)](https://docs.rs/audiophile-player-engine)

The engine behind the `audiophile-player` binary: playback pipeline, Ultimate Mode, offline library scanner, prefetch, filter database access, the CLI (specification, parsing, diagnostics, lifecycle) and the stdio MCP server. The player documentation (Quick Start, Getting Started, Sound Engine, Ultimate Mode) is embedded and served as MCP resources `ap://docs/*`. The `verify` feature adds the hardware-free `file_wire_sink` and the inspection hooks used by `audiophile-player-verify`. Most users want `cargo install audiophile-player` instead.

Part of [audiophile_player](https://github.com/androxylo/audiophile_player), published so that the end-user binaries can be installed from crates.io (`cargo install audiophile-player --locked`). The API follows the application's needs and is not stable.

## Usage

```rust
use std::process::ExitCode;

fn main() -> ExitCode {
    audiophile_player_engine::run_cli_main()
}
```

## Platform

Part of a Windows-only application (supported runtime: Windows 10/11 x64). The code also compiles on other hosts, but is not supported or tested there.

## Community

Official forum thread: [Super Best Audio Friends — Open-Source Audiophile Player](https://www.superbestaudiofriends.org/index.php?threads/opensource-audiophile-player.15837/)

## License

GPL-3.0-or-later. See [LICENSE](https://github.com/androxylo/audiophile_player/blob/main/LICENSE).
