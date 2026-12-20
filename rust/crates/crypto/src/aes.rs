//! AES-128 without padding: CBC for sound packets, CTR for pictures.

use aws_lc_rs::cipher::{
    AES_128, EncryptingKey, EncryptionContext, StreamingEncryptingKey, UnboundCipherKey,
};
use aws_lc_rs::iv::FixedLength;

use crate::CryptoError;

fn key(bytes: &[u8; 16]) -> Result<UnboundCipherKey, CryptoError> {
    Ok(UnboundCipherKey::new(&AES_128, bytes)?)
}

fn context(iv: &[u8; 16]) -> EncryptionContext {
    EncryptionContext::Iv128(FixedLength::from(iv))
}

/// CBC that starts every packet with the same IV, as AirPlay wants it for sound.
pub struct AesCbc {
    key: EncryptingKey,
    iv: [u8; 16],
}

impl AesCbc {
    pub fn new(key_bytes: &[u8; 16], iv: [u8; 16]) -> Result<Self, CryptoError> {
        let key = EncryptingKey::cbc(key(key_bytes)?)?;
        Ok(Self { key, iv })
    }

    /// Encrypts one packet in place. Bytes at the end that do not fill a block of 16 stay as they
    /// are: receivers expect them in the clear.
    pub fn encrypt(&self, packet: &mut [u8]) -> Result<(), CryptoError> {
        let whole = packet.len() - packet.len() % 16;
        if whole > 0 {
            let blocks = &mut packet[..whole];
            self.key.less_safe_encrypt(blocks, context(&self.iv))?;
        }
        Ok(())
    }
}

/// CTR whose key stream goes on from one call to the next, also inside a block.
pub struct AesCtr(StreamingEncryptingKey);

impl AesCtr {
    pub fn new(key_bytes: &[u8; 16], iv: &[u8; 16]) -> Result<Self, CryptoError> {
        let cipher = StreamingEncryptingKey::less_safe_ctr(key(key_bytes)?, context(iv))?;
        Ok(Self(cipher))
    }

    pub fn encrypt(&mut self, data: &[u8]) -> Result<Vec<u8>, CryptoError> {
        // aws-lc-rs asks for room for one more block in every mode.
        let mut out = vec![0; data.len() + 15];
        let written = self.0.update(data, &mut out)?.written().len();
        out.truncate(written);
        Ok(out)
    }
}
