// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Compiled-in Minisign 2.x (SLH-DSA post-quantum / Ed25519) public keys used to authenticate
//! release `SHA256SUMS` manifests before downloading or running any update binary.
//!
//! Rotation procedure:
//! - Slot 0 is the current release-signing public key (`audiophile-player.pub`).
//! - Slot 1 is the pre-staged next/rotation public key (`audiophile-player-next.pub`).
//! - Either key is accepted during verification so rotation or emergency compromise recovery can
//!   switch seamlessly without locking out existing installations.

/// Embedded Minisign public keys (`current`, `next`).
pub const UPDATE_PUBKEYS: [&str; 2] = [
    // Primary: audiophile-player.pub (Minisign 2.x SLH-DSA, key ID 963271384a3cce62)
    "U0yWMnE4SjzOYoNnb5Iii84ZYMlUwtAdSyiNmZ4sIO+hpJjqgYIJ6b3X",
    // Next / rotation: audiophile-player-next.pub (Minisign 2.x SLH-DSA, key ID bfc581add8c8e1d5)
    "U0y/xYGt2Mjh1R1Kod8VvcJacSLtm5fCpQUdqAx8V7wEBbqStU3Y/1g+",
];
