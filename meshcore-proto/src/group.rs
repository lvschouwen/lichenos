//! Group datagrams (GRP_TXT, GRP_DATA): `channel hash (1) || MAC (2) || AES-128-ECB blocks`, the MAC the first two bytes
//! of HMAC-SHA256 over the ciphertext keyed with the whole 32-byte channel secret, the AES key its first 16 bytes
//! (`Utils::encryptThenMAC`, `MACThenDecrypt`). A 16-byte channel key is zero-padded to 32 for the MAC, as the firmware
//! does; the channel hash is the first byte of SHA-256 of the key as it was given (16 or 32 bytes).
//!
//! ECB with a 2-byte MAC is the wire format, not a recommendation: it is what interoperates. The decrypt checks the MAC
//! before it decrypts and compares it in constant time.
use crate::{
    CIPHER_BLOCK_SIZE, CIPHER_KEY_SIZE, CIPHER_MAC_SIZE, MAX_GROUP_DATA_LENGTH, MAX_PACKET_PAYLOAD, PATH_HASH_SIZE,
};
use aes::cipher::{Array, BlockCipherDecrypt, BlockCipherEncrypt, KeyInit};
use aes::Aes128;
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GroupError {
    /// The output buffer is too small, or the data would not fit one packet.
    NoRoom,
    /// Not `MAC || whole blocks`, or the MAC does not match.
    BadMac,
    /// A GRP_DATA whose header is short or names more data than it holds.
    Malformed,
    /// The packet is not for this channel (hash byte).
    OtherChannel,
}

/// A group channel's key: 16 bytes (AES-128 key, zero-padded to 32 for the MAC) or 32 (the first half is the AES key).
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Channel {
    secret: [u8; 32],
    hash: u8,
}

impl core::fmt::Debug for Channel {
    // the secret never reaches a log
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "Channel(hash {:02x})", self.hash)
    }
}

impl Channel {
    pub fn from_key16(key: &[u8; 16]) -> Channel {
        let mut secret = [0u8; 32];
        secret[..16].copy_from_slice(key);
        Channel { secret, hash: Sha256::digest(key)[0] }
    }
    pub fn from_key32(key: &[u8; 32]) -> Channel {
        Channel { secret: *key, hash: Sha256::digest(key)[0] }
    }
    /// The byte a packet names its channel by.
    pub fn hash(&self) -> u8 {
        self.hash
    }

    fn mac(&self, cipher: &[u8]) -> [u8; CIPHER_MAC_SIZE] {
        // an HMAC key of any length is valid: new_from_slice cannot fail for it
        let mut m = <Hmac<Sha256> as KeyInit>::new_from_slice(&self.secret).expect("HMAC takes any key length");
        m.update(cipher);
        let d = m.finalize().into_bytes();
        [d[0], d[1]]
    }

    fn cipher(&self) -> Aes128 {
        let mut key = [0u8; CIPHER_KEY_SIZE];
        key.copy_from_slice(&self.secret[..CIPHER_KEY_SIZE]);
        Aes128::new(&Array::from(key))
    }

    /// `encryptThenMAC`: `MAC || ciphertext` into `dest` (the last partial block zero-padded); the bytes written.
    pub fn encrypt_then_mac(&self, dest: &mut [u8], plain: &[u8]) -> Result<usize, GroupError> {
        let blocks = plain.len().div_ceil(CIPHER_BLOCK_SIZE);
        let end = CIPHER_MAC_SIZE + blocks * CIPHER_BLOCK_SIZE;
        let out = dest.get_mut(..end).ok_or(GroupError::NoRoom)?;
        let aes = self.cipher();
        let body = &mut out[CIPHER_MAC_SIZE..];
        for (i, chunk) in plain.chunks(CIPHER_BLOCK_SIZE).enumerate() {
            let mut block = [0u8; CIPHER_BLOCK_SIZE];
            block[..chunk.len()].copy_from_slice(chunk);
            let mut enc = [0u8; CIPHER_BLOCK_SIZE];
            let mut b = Array::from(block);
            aes.encrypt_block(&mut b);
            enc.copy_from_slice(&b);
            body[i * CIPHER_BLOCK_SIZE..(i + 1) * CIPHER_BLOCK_SIZE].copy_from_slice(&enc);
        }
        let mac = self.mac(&out[CIPHER_MAC_SIZE..]);
        out[..CIPHER_MAC_SIZE].copy_from_slice(&mac);
        Ok(end)
    }

    /// `MACThenDecrypt`: the MAC first (constant time), then the blocks into `dest`; the plaintext length is the
    /// ciphertext's, a multiple of 16 (the trailing zeros are the caller's to trim by its own length field).
    pub fn mac_then_decrypt(&self, dest: &mut [u8], src: &[u8]) -> Result<usize, GroupError> {
        if src.len() <= CIPHER_MAC_SIZE || !(src.len() - CIPHER_MAC_SIZE).is_multiple_of(CIPHER_BLOCK_SIZE) {
            return Err(GroupError::BadMac);
        }
        let (mac, cipher) = src.split_at(CIPHER_MAC_SIZE);
        let want = self.mac(cipher);
        let diff = mac.iter().zip(&want).fold(0u8, |a, (x, y)| a | (x ^ y));
        if diff != 0 {
            return Err(GroupError::BadMac);
        }
        let out = dest.get_mut(..cipher.len()).ok_or(GroupError::NoRoom)?;
        let aes = self.cipher();
        for (o, c) in out.chunks_mut(CIPHER_BLOCK_SIZE).zip(cipher.chunks(CIPHER_BLOCK_SIZE)) {
            let mut dec = [0u8; CIPHER_BLOCK_SIZE];
            let mut b = Array::from(<[u8; CIPHER_BLOCK_SIZE]>::try_from(c).expect("whole blocks"));
            aes.decrypt_block(&mut b);
            dec.copy_from_slice(&b);
            o.copy_from_slice(&dec);
        }
        Ok(cipher.len())
    }

    /// The payload of a group datagram carrying `plain` (`createGroupDatagram`): `hash || MAC || ciphertext`.
    pub fn seal(&self, payload: &mut [u8], plain: &[u8]) -> Result<usize, GroupError> {
        if plain.len() + PATH_HASH_SIZE + CIPHER_BLOCK_SIZE - 1 > MAX_PACKET_PAYLOAD {
            return Err(GroupError::NoRoom);
        }
        let first = payload.first_mut().ok_or(GroupError::NoRoom)?;
        *first = self.hash;
        Ok(PATH_HASH_SIZE + self.encrypt_then_mac(&mut payload[PATH_HASH_SIZE..], plain)?)
    }

    /// The plaintext of a group datagram's payload for this channel; `OtherChannel` when the hash byte differs (try the
    /// next channel of that hash), `BadMac` when it matches the hash but not the key.
    pub fn open(&self, plain: &mut [u8], payload: &[u8]) -> Result<usize, GroupError> {
        match payload.split_first() {
            Some((h, rest)) if *h == self.hash => self.mac_then_decrypt(plain, rest),
            Some(_) => Err(GroupError::OtherChannel),
            None => Err(GroupError::BadMac),
        }
    }

    /// A GRP_DATA payload: `data_type (u16 LE) || data_len || blob`, sealed.
    pub fn seal_data(&self, payload: &mut [u8], data_type: u16, blob: &[u8]) -> Result<usize, GroupError> {
        if blob.len() > MAX_GROUP_DATA_LENGTH {
            return Err(GroupError::NoRoom);
        }
        let mut plain = [0u8; 3 + MAX_GROUP_DATA_LENGTH];
        plain[..2].copy_from_slice(&data_type.to_le_bytes());
        plain[2] = blob.len() as u8;
        plain[3..3 + blob.len()].copy_from_slice(blob);
        self.seal(payload, &plain[..3 + blob.len()])
    }

    /// Open a GRP_DATA payload into `buf`: the data type and the blob (a slice of `buf`).
    pub fn open_data<'a>(&self, buf: &'a mut [u8], payload: &[u8]) -> Result<(u16, &'a [u8]), GroupError> {
        let n = self.open(buf, payload)?;
        if n < 3 {
            return Err(GroupError::Malformed);
        }
        let data_type = u16::from_le_bytes([buf[0], buf[1]]);
        let len = buf[2] as usize;
        if len > n - 3 {
            return Err(GroupError::Malformed);
        }
        Ok((data_type, &buf[3..3 + len]))
    }
}
