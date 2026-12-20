// SPDX-License-Identifier: LGPL-3.0-or-later
//
// Ported from doubletake (https://github.com/omarroth/doubletake),
// internal/airplay, Copyright (c) the doubletake authors.
//
// This library is free software: you can redistribute it and/or modify it under the terms of the
// GNU Lesser General Public License as published by the Free Software Foundation, either version 3
// of the License, or (at your option) any later version. It is distributed WITHOUT ANY WARRANTY;
// without even the implied warranty of MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See
// the files LICENSE and NOTICE of this crate.

//! The FairPlay handshake of AirPlay screen mirroring (FairPlay SAP, encryption type 32).
//!
//! [`FairPlaySender`] makes the messages m1 and m3 of `POST /fp-setup`, checks m4 and then wraps
//! the stream key into the 72-byte `ekey` record. [`FairPlayReceiver`] is the other side, for tests.
//! All of it is a port of doubletake, see the file NOTICE. This crate takes and returns bytes and
//! knows nothing of the program around it.

#![forbid(unsafe_code)]

mod exchange;
mod md5;
mod message;
mod sap_hash;
mod session;
mod tables;
#[cfg(test)]
mod tests;

pub use session::{ENCRYPTION_TYPE, FairPlayReceiver, FairPlaySender, stream_master_key};

/// Fills a buffer with random bytes from a source made for keys. Tests pass a fixed pattern.
pub type Random = fn(&mut [u8]);

/// What each side contributes: the bytes 0 and 1, then 126 random bytes.
type Sap = [u8; 128];

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum FairPlayError {
    #[error("FairPlay message of {got} bytes instead of {want}")]
    Length { got: usize, want: usize },
    #[error("not the expected FairPlay message")]
    Header,
    #[error("unknown marker {0} in the FairPlay message m2")]
    Marker(u8),
    #[error("FairPlay mode {0} is not supported")]
    Mode(u8),
    #[error("the sender offers other FairPlay modes than expected")]
    Capabilities,
    #[error("the FairPlay confirmation is wrong")]
    Confirmation,
    #[error("the FairPlay key record is not authentic")]
    Authentication,
    #[error("the FairPlay exchange is not finished")]
    NotReady,
    #[error("the FairPlay exchange is already finished")]
    AlreadyComplete,
    #[error("the cipher failed")]
    Cipher,
}

impl From<aws_lc_rs::error::Unspecified> for FairPlayError {
    fn from(_: aws_lc_rs::error::Unspecified) -> Self {
        Self::Cipher
    }
}
