// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Tidal source kind and related types.
//!
//! Tidal Desktop audio is not fetched or decoded here. In Exclusive Mode it is captured as PCM
//! from the opt-in ACX virtual render driver (`drivers/ap-exclusive-acx`) by
//! [`stream_capture`](crate::stream_capture), which keeps the Windows mixer out of the path.
//! Standard mixer-involving virtual audio cables are not supported.

/// Source kind distinguishing local FLAC files from network UPnP/Tidal and live capture streams
/// (used for on-the-fly DSP selection and `-3 dB` unknown-peak headroom).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceKind {
    LocalFlac,
    UpnpUrl,
    TidalStream,
    StreamCapture,
}
