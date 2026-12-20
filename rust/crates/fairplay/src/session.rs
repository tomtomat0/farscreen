// SPDX-License-Identifier: LGPL-3.0-or-later
//
// Ported from doubletake (https://github.com/omarroth/doubletake),
// internal/airplay/{fpsap,fairplay,fairplay_crypto,receiver_fairplay}.go, Copyright (c) the doubletake authors.
//
// This library is free software: you can redistribute it and/or modify it under the terms of the
// GNU Lesser General Public License as published by the Free Software Foundation, either version 3
// of the License, or (at your option) any later version. It is distributed WITHOUT ANY WARRANTY;
// without even the implied warranty of MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See
// the files LICENSE and NOTICE of this crate.

//! The four messages of `POST /fp-setup` and the `ekey` record.

use std::fmt;

use aws_lc_rs::cipher::{
    AES_128, DecryptingKey, DecryptionContext, EncryptingKey, UnboundCipherKey,
};
use aws_lc_rs::constant_time::verify_slices_are_equal;
use aws_lc_rs::digest::{Context, SHA512};
use aws_lc_rs::hmac;

use crate::exchange::{confirmation, descriptor, wrapping_key};
use crate::message::{Mode, decrypt, encrypt, xor};
use crate::{FairPlayError, Random, Sap};

const MAGIC: [u8; 4] = *b"FPLY";
/// The third byte offers every mode. It is a bit mask, not a mode.
const M1_PAYLOAD: [u8; 4] = [0x02, 0x00, 0x03, 0xbb];
const M2_MARKER: u8 = 2;
const M3_LABEL: [u8; 3] = [0x8f, 0x1a, 0x9c];
const EKEY_HEADER: [u8; 16] = [
    0x46, 0x50, 0x4c, 0x59, 0x01, 0x02, 0x01, 0x00, 0x00, 0x00, 0x00, 0x3c, 0x00, 0x00, 0x00, 0x00,
];

/// The value of the `X-Apple-ET` header for this kind of FairPlay.
pub const ENCRYPTION_TYPE: &str = "32";

/// An empty message of `N` bytes: 12 bytes of header, then the payload.
pub(crate) fn new_record<const N: usize>(kind: u8) -> [u8; N] {
    let mut record = [0; N];
    record[..4].copy_from_slice(&MAGIC);
    record[4..8].copy_from_slice(&[3, 1, kind, 0]);
    record[8..12].copy_from_slice(&(N as u32 - 12).to_be_bytes());
    record
}

fn sized<const N: usize>(bytes: &[u8]) -> Result<&[u8; N], FairPlayError> {
    bytes.try_into().map_err(|_| FairPlayError::Length {
        got: bytes.len(),
        want: N,
    })
}

fn check_record<const N: usize>(bytes: &[u8], kind: u8) -> Result<&[u8; N], FairPlayError> {
    let record = sized::<N>(bytes)?;
    if record[..12] == new_record::<N>(kind)[..12] {
        Ok(record)
    } else {
        Err(FairPlayError::Header)
    }
}

/// `N` bytes of a message whose length was checked.
fn part<const N: usize>(record: &[u8], at: usize) -> [u8; N] {
    std::array::from_fn(|i| record[at + i])
}

fn new_sap(entropy: &[u8; 126]) -> Sap {
    let mut sap = [0; 128];
    sap[1] = 1;
    sap[2..].copy_from_slice(entropy);
    sap
}

fn ekey_mac(sender: &Sap, receiver: &Sap, prefix: &[u8], raw_key: &[u8; 16]) -> hmac::Tag {
    let key = descriptor(sender, receiver);
    let key = hmac::Key::new(hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, &key);
    let mut context = hmac::Context::with_key(&key);
    context.update(prefix);
    context.update(raw_key);
    context.sign()
}

/// Wraps `raw_key` for the receiver. `sender` is the plain SAP that m3 carried.
pub(crate) fn wrap_key(
    sender: &Sap,
    receiver: &Sap,
    raw_key: &[u8; 16],
    mask: &[u8; 16],
) -> Result<[u8; 72], FairPlayError> {
    let mut ekey = [0; 72];
    ekey[..16].copy_from_slice(&EKEY_HEADER);
    ekey[16..32].copy_from_slice(mask);
    ekey[32..36].copy_from_slice(&16_u32.to_be_bytes());
    let mut wrapped = xor(raw_key, mask);
    let key = UnboundCipherKey::new(&AES_128, &wrapping_key(sender, receiver))?;
    EncryptingKey::ecb(key)?.encrypt(&mut wrapped)?;
    ekey[56..].copy_from_slice(&wrapped);
    let mac = ekey_mac(sender, receiver, &ekey[..36], raw_key);
    ekey[36..56].copy_from_slice(mac.as_ref());
    Ok(ekey)
}

/// The key inside `ekey`, not yet authenticated.
pub(crate) fn unwrap_unchecked(
    sender: &Sap,
    receiver: &Sap,
    ekey: &[u8; 72],
) -> Result<[u8; 16], FairPlayError> {
    let mut wrapped: [u8; 16] = part(ekey, 56);
    let key = UnboundCipherKey::new(&AES_128, &wrapping_key(sender, receiver))?;
    DecryptingKey::ecb(key)?.decrypt(&mut wrapped, DecryptionContext::None)?;
    Ok(xor(&wrapped, &part(ekey, 16)))
}

/// The key that the streams of a session are derived from: the FairPlay key itself or, with the
/// shared secret of pair-verify, the start of SHA-512 over both. An empty secret counts as none.
pub fn stream_master_key(raw_key: &[u8; 16], secret: Option<&[u8]>) -> [u8; 16] {
    let Some(secret) = secret.filter(|secret| !secret.is_empty()) else {
        return *raw_key;
    };
    let mut hash = Context::new(&SHA512);
    hash.update(raw_key);
    hash.update(secret);
    part(hash.finish().as_ref(), 0)
}

struct Agreed {
    remote_sap: Sap,
    confirmation: [u8; 20],
}

/// The sending side of one exchange.
pub struct FairPlaySender {
    local_sap: Sap,
    agreed: Option<Agreed>,
}

impl FairPlaySender {
    pub fn new(random: Random) -> Self {
        let mut entropy = [0; 126];
        random(&mut entropy);
        Self::from_entropy(&entropy)
    }

    pub(crate) fn from_entropy(entropy: &[u8; 126]) -> Self {
        Self {
            local_sap: new_sap(entropy),
            agreed: None,
        }
    }

    /// The first message for the receiver.
    pub fn message1(&self) -> [u8; 16] {
        let mut m1 = new_record(1);
        m1[12..].copy_from_slice(&M1_PAYLOAD);
        m1
    }

    /// Takes the receiver's answer to m1 and makes the second message for it, m3.
    pub fn exchange_m3(&mut self, m2: &[u8]) -> Result<[u8; 164], FairPlayError> {
        let m2: &[u8; 142] = check_record(m2, 2)?;
        if m2[12] != M2_MARKER {
            return Err(FairPlayError::Marker(m2[12]));
        }
        let mode = Mode::try_from(m2[13])?;
        let remote_sap = decrypt(mode, &part(m2, 14));
        let confirmation = confirmation(&self.local_sap, &remote_sap);
        let mut m3 = new_record(3);
        m3[12] = mode.number();
        m3[13..16].copy_from_slice(&M3_LABEL);
        m3[16..144].copy_from_slice(&encrypt(mode, &self.local_sap));
        m3[144..].copy_from_slice(&confirmation);
        self.agreed = Some(Agreed {
            remote_sap,
            confirmation,
        });
        Ok(m3)
    }

    /// Checks the receiver's answer to m3.
    pub fn confirm_m4(&self, m4: &[u8]) -> Result<(), FairPlayError> {
        let agreed = self.agreed.as_ref().ok_or(FairPlayError::NotReady)?;
        let m4: &[u8; 32] = check_record(m4, 4)?;
        verify_slices_are_equal(&m4[12..], &agreed.confirmation)
            .map_err(|_| FairPlayError::Confirmation)
    }

    /// The `ekey` record that carries the stream key to the receiver of this exchange.
    pub fn wrap_key(&self, raw_key: &[u8; 16], random: Random) -> Result<[u8; 72], FairPlayError> {
        let agreed = self.agreed.as_ref().ok_or(FairPlayError::NotReady)?;
        let mut mask = [0; 16];
        random(&mut mask);
        wrap_key(&self.local_sap, &agreed.remote_sap, raw_key, &mask)
    }
}

enum Phase {
    WaitingForM1,
    WaitingForM3,
    Complete(Box<Sap>),
}

/// The receiving side, for tests.
pub struct FairPlayReceiver {
    sap: Sap,
    mode: Mode,
    phase: Phase,
}

impl FairPlayReceiver {
    pub fn new(random: Random) -> Self {
        let mut entropy = [0; 126];
        random(&mut entropy);
        Self::from_entropy(&entropy, Mode::THREE)
    }

    pub(crate) fn from_entropy(entropy: &[u8; 126], mode: Mode) -> Self {
        Self {
            sap: new_sap(entropy),
            mode,
            phase: Phase::WaitingForM1,
        }
    }

    pub fn is_complete(&self) -> bool {
        matches!(self.phase, Phase::Complete(_))
    }

    /// Answers m1 with m2 and m3 with m4.
    pub fn exchange(&mut self, request: &[u8]) -> Result<Vec<u8>, FairPlayError> {
        match self.phase {
            Phase::WaitingForM1 => self.answer_m1(request).map(Vec::from),
            Phase::WaitingForM3 => self.answer_m3(request).map(Vec::from),
            Phase::Complete(_) => Err(FairPlayError::AlreadyComplete),
        }
    }

    fn answer_m1(&mut self, m1: &[u8]) -> Result<[u8; 142], FairPlayError> {
        let m1: &[u8; 16] = check_record(m1, 1)?;
        if m1[12..] != M1_PAYLOAD {
            return Err(FairPlayError::Capabilities);
        }
        let mut m2 = new_record(2);
        m2[12] = M2_MARKER;
        m2[13] = self.mode.number();
        m2[14..].copy_from_slice(&encrypt(self.mode, &self.sap));
        self.phase = Phase::WaitingForM3;
        Ok(m2)
    }

    fn answer_m3(&mut self, m3: &[u8]) -> Result<[u8; 32], FairPlayError> {
        let m3: &[u8; 164] = check_record(m3, 3)?;
        if m3[12] != self.mode.number() {
            return Err(FairPlayError::Mode(m3[12]));
        }
        if m3[13..16] != M3_LABEL {
            return Err(FairPlayError::Header);
        }
        let sender = decrypt(self.mode, &part(m3, 16));
        verify_slices_are_equal(&m3[144..], &confirmation(&sender, &self.sap))
            .map_err(|_| FairPlayError::Confirmation)?;
        let mut m4 = new_record(4);
        m4[12..].copy_from_slice(&m3[144..]);
        self.phase = Phase::Complete(Box::new(sender));
        Ok(m4)
    }

    /// The stream key inside `ekey`, after checking that it belongs to this exchange.
    pub fn unwrap_key(&self, ekey: &[u8]) -> Result<[u8; 16], FairPlayError> {
        let Phase::Complete(sender) = &self.phase else {
            return Err(FairPlayError::NotReady);
        };
        let ekey: &[u8; 72] = sized(ekey)?;
        if ekey[..16] != EKEY_HEADER || ekey[32..36] != 16_u32.to_be_bytes() {
            return Err(FairPlayError::Header);
        }
        let raw_key = unwrap_unchecked(sender, &self.sap, ekey)?;
        let mac = ekey_mac(sender, &self.sap, &ekey[..36], &raw_key);
        verify_slices_are_equal(mac.as_ref(), &ekey[36..56])
            .map_err(|_| FairPlayError::Authentication)?;
        Ok(raw_key)
    }
}

// The SAPs are secret, so neither side prints them.
impl fmt::Debug for FairPlaySender {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FairPlaySender")
            .field("agreed", &self.agreed.is_some())
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for FairPlayReceiver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FairPlayReceiver")
            .field("complete", &self.is_complete())
            .finish_non_exhaustive()
    }
}
