//! ADVERT: `public key (32) || timestamp (u32 LE) || signature (64) || app data`, the Ed25519 signature over
//! `public key || timestamp || app data` with the app data cut at `MAX_ADVERT_DATA_SIZE` (`Mesh::onRecvPacket`).
use crate::{MAX_ADVERT_DATA_SIZE, PUB_KEY_SIZE, SIGNATURE_SIZE};
use ed25519_compact::{PublicKey, Signature};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdvertError {
    /// Shorter than key, timestamp and signature.
    Short,
    /// The key is not a point, or the signature does not verify.
    BadSignature,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Advert<'a> {
    pub pub_key: [u8; PUB_KEY_SIZE],
    pub timestamp: u32,
    pub signature: [u8; SIGNATURE_SIZE],
    /// At most `MAX_ADVERT_DATA_SIZE` bytes: what the firmware keeps (and signs), the rest is ignored.
    pub app_data: &'a [u8],
}

const FIXED: usize = PUB_KEY_SIZE + 4 + SIGNATURE_SIZE;

impl<'a> Advert<'a> {
    pub fn parse(payload: &'a [u8]) -> Result<Advert<'a>, AdvertError> {
        if payload.len() < FIXED {
            return Err(AdvertError::Short);
        }
        let mut pub_key = [0u8; PUB_KEY_SIZE];
        pub_key.copy_from_slice(&payload[..PUB_KEY_SIZE]);
        let timestamp = u32::from_le_bytes([payload[32], payload[33], payload[34], payload[35]]);
        let mut signature = [0u8; SIGNATURE_SIZE];
        signature.copy_from_slice(&payload[36..FIXED]);
        let rest = &payload[FIXED..];
        Ok(Advert { pub_key, timestamp, signature, app_data: &rest[..rest.len().min(MAX_ADVERT_DATA_SIZE)] })
    }

    /// The bytes the signature covers.
    pub fn message(&self, out: &mut [u8; PUB_KEY_SIZE + 4 + MAX_ADVERT_DATA_SIZE]) -> usize {
        out[..PUB_KEY_SIZE].copy_from_slice(&self.pub_key);
        out[PUB_KEY_SIZE..PUB_KEY_SIZE + 4].copy_from_slice(&self.timestamp.to_le_bytes());
        out[PUB_KEY_SIZE + 4..PUB_KEY_SIZE + 4 + self.app_data.len()].copy_from_slice(self.app_data);
        PUB_KEY_SIZE + 4 + self.app_data.len()
    }

    /// Whether the node holding `pub_key` signed this advert.
    pub fn verify(&self) -> Result<(), AdvertError> {
        let mut msg = [0u8; PUB_KEY_SIZE + 4 + MAX_ADVERT_DATA_SIZE];
        let n = self.message(&mut msg);
        let key = PublicKey::from_slice(&self.pub_key).map_err(|_| AdvertError::BadSignature)?;
        let sig = Signature::from_slice(&self.signature).map_err(|_| AdvertError::BadSignature)?;
        key.verify(&msg[..n], &sig).map_err(|_| AdvertError::BadSignature)
    }
}
