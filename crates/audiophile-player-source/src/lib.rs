// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Audio sources: local FLAC files, HTTP/UPnP lossless streams, and exclusive live-capture interfaces.

pub mod flac;
pub mod http_stream;
pub mod library;
pub mod md5;
pub mod source_kind;
pub mod stream_capture;

/// Legacy module alias for [`source_kind`].
#[deprecated(since = "0.7.2", note = "renamed to source_kind")]
pub mod tidal {
    pub use crate::source_kind::*;
}
