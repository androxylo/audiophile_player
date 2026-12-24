# audiophile-player-dsp

[![crates.io](https://img.shields.io/crates/v/audiophile-player-dsp.svg)](https://crates.io/crates/audiophile-player-dsp) [![docs.rs](https://docs.rs/audiophile-player-dsp/badge.svg)](https://docs.rs/audiophile-player-dsp)

Pure `f64` DSP engine locked to 352.8 / 384 kHz: filters up to 4M taps designed in double-double precision, upsampling, de-emphasis, partitioned (UPOLS) room-correction convolution, integer channel delay, last-stage downsampling, 8x true-peak scanning and noise-shaped quantization. The `verify` feature exposes extra inspection hooks for the verification tools; it does not change playback.

Part of [audiophile_player](https://github.com/androxylo/audiophile_player), published so that the end-user binaries can be installed from crates.io (`cargo install audiophile-player --locked`). The API follows the application's needs and is not stable.

## Usage

```rust
use audiophile_player_dsp::MAX_FILTER_TAPS;

fn main() {
    println!("longest supported filter: {MAX_FILTER_TAPS} taps");
}
```

## Platform

Part of a Windows-only application (supported runtime: Windows 10/11 x64). The code also compiles on other hosts, but is not supported or tested there.

## Community

Official forum thread: [Super Best Audio Friends — Open-Source Audiophile Player](https://www.superbestaudiofriends.org/index.php?threads/opensource-audiophile-player.15837/)

## License

GPL-3.0-or-later. See [LICENSE](https://github.com/androxylo/audiophile_player/blob/main/LICENSE).
