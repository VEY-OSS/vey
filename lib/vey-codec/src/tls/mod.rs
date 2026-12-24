/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2024-2025 ByteDance and/or its affiliates.
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RawVersion {
    major: u8,
    minor: u8,
}

impl RawVersion {
    pub const fn new(major: u8, minor: u8) -> Self {
        RawVersion { major, minor }
    }

    pub fn is_tlcp(&self) -> bool {
        (self.major == 1) && (self.minor == 1)
    }

    pub fn major(&self) -> u8 {
        self.major
    }

    pub fn minor(&self) -> u8 {
        self.minor
    }
}

mod record;
pub use record::{ContentType, Record, RecordHeader, RecordParseError};

mod handshake;
#[cfg(feature = "quic")]
pub(crate) use handshake::HandshakeHeader;
pub use handshake::{
    ClientHello, ClientHelloParseError, HandshakeCoalesceError, HandshakeCoalescer,
    HandshakeMessage, HandshakeType,
};

mod extension;
pub use extension::{ExtensionList, ExtensionParseError, ExtensionType};

#[cfg(test)]
mod tests;
