// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Localhost HTTP control UI and authenticated `/api/v1` API.
//!
//! Strict scope:
//! - Select a folder (scrollable for large folders) or `.flac` file.
//! - **Play Random**, **Play Sequential**, **Next**, and unified **Pause** (releases the DAC
//!   driver immediately so Audirvana or another player can use the DAC while paused).
//! - Bounded bottom action log (discards history beyond latest 50 entries).
//! - Direct link to the GitHub manual (`https://github.com/androxylo/audiophile_player`).
//! - Safe conventional localhost port picker (`8085..=8199` — never 80 or 8080, never hijacks).
//! - **Strictly NO volume control.**

pub mod browser;
pub mod log;
pub mod security;
pub mod server;
pub mod state;

/// Manual URL linked directly from the local control page.
pub const GITHUB_MANUAL_URL: &str = "https://github.com/androxylo/audiophile_player";
