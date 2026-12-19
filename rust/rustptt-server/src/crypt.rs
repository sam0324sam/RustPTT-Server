//! Mumble UDP encryption: OCB2-AES128 with Mumble's 4-byte packet header
//! (`[iv byte][3 tag bytes][ciphertext]`), nonce tracking, replay history and statistics.
//! Mirrors Mumble's CryptStateOCB2, including the XEX* counter-cryptanalysis checks.

use aes::cipher::{BlockEncrypt, KeyInit};
use aes::Aes128;
use std::time::{Duration, Instant};

pub const BLOCK: usize = 16;
pub const HEADER: usize = 4;

fn s2(v: u128) -> u128 {
    (v << 1) ^ if v >> 127 == 1 { 0x87 } else { 0 }
}

fn s3(v: u128) -> u128 {
    s2(v) ^ v
}

struct Ocb {
    aes: Aes128,
}

impl Ocb {
    fn new(key: &[u8; BLOCK]) -> Self {
        Self { aes: Aes128::new(key.into()) }
    }

    fn aes(&self, v: u128) -> u128 {
        let mut block = v.to_be_bytes().into();
        self.aes.encrypt_block(&mut block);
        u128::from_be_bytes(block.into())
    }

    fn pad(&self, delta: u128, rem: usize) -> u128 {
        self.aes(((rem as u128) * 8) ^ delta)
    }

    /// Encrypts in place; returns the 16-byte tag. The plaintext is modified first if it would
    /// otherwise enable the XEX* attack (flipping one bit of an all-zero block, as Mumble does).
    fn encrypt(&self, nonce: &[u8; BLOCK], data: &mut [u8]) -> [u8; BLOCK] {
        let mut delta = self.aes(u128::from_be_bytes(*nonce));
        let mut checksum = 0u128;
        let mut off = 0;
        let len = data.len();
        while len - off > BLOCK {
            let block = &mut data[off..off + BLOCK];
            if data_len_is_last_full(len - off) && block[..BLOCK - 1].iter().all(|&b| b == 0) {
                block[0] ^= 1;
            }
            let plain = u128::from_be_bytes(block.try_into().unwrap());
            delta = s2(delta);
            let enc = self.aes(delta ^ plain) ^ delta;
            checksum ^= plain;
            block.copy_from_slice(&enc.to_be_bytes());
            off += BLOCK;
        }
        let rem = data.len() - off;
        delta = s2(delta);
        let pad = self.pad(delta, rem).to_be_bytes();
        let mut tmp = pad;
        tmp[..rem].copy_from_slice(&data[off..]);
        checksum ^= u128::from_be_bytes(tmp);
        for (i, b) in data[off..].iter_mut().enumerate() {
            *b = tmp[i] ^ pad[i];
        }
        self.aes(s3(delta) ^ checksum).to_be_bytes()
    }

    /// Decrypts in place; returns the computed tag, or None if the XEX* check fails.
    fn decrypt(&self, nonce: &[u8; BLOCK], data: &mut [u8]) -> Option<[u8; BLOCK]> {
        let mut delta = self.aes(u128::from_be_bytes(*nonce));
        let mut checksum = 0u128;
        let mut off = 0;
        while data.len() - off > BLOCK {
            let block = &mut data[off..off + BLOCK];
            delta = s2(delta);
            let enc = u128::from_be_bytes((&*block).try_into().unwrap());
            let mut b = (delta ^ enc).to_be_bytes().into();
            self.aes_decrypt(&mut b);
            let plain = u128::from_be_bytes(b.into()) ^ delta;
            checksum ^= plain;
            block.copy_from_slice(&plain.to_be_bytes());
            off += BLOCK;
        }
        let rem = data.len() - off;
        delta = s2(delta);
        let pad = self.pad(delta, rem).to_be_bytes();
        let mut tmp = [0u8; BLOCK];
        tmp[..rem].copy_from_slice(&data[off..]);
        for i in 0..BLOCK {
            tmp[i] ^= pad[i];
        }
        checksum ^= u128::from_be_bytes(tmp);
        data[off..].copy_from_slice(&tmp[..rem]);
        if tmp[..BLOCK - 1] == delta.to_be_bytes()[..BLOCK - 1] {
            return None;
        }
        Some(self.aes(s3(delta) ^ checksum).to_be_bytes())
    }

    fn aes_decrypt(&self, block: &mut aes::Block) {
        use aes::cipher::BlockDecrypt;
        self.aes.decrypt_block(block);
    }
}

#[inline]
fn data_len_is_last_full(remaining: usize) -> bool {
    remaining - BLOCK <= BLOCK
}

fn increment_le(iv: &mut [u8]) {
    for b in iv {
        *b = b.wrapping_add(1);
        if *b != 0 {
            break;
        }
    }
}

fn decrement_le(iv: &mut [u8]) {
    for b in iv {
        let prev = *b;
        *b = prev.wrapping_sub(1);
        if prev != 0 {
            break;
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub good: u32,
    pub late: u32,
    pub lost: u32,
    pub resync: u32,
}

/// Per-client crypt state, seen from the server: encrypt with the server nonce,
/// decrypt with the client nonce.
pub struct CryptState {
    ocb: Ocb,
    pub key: [u8; BLOCK],
    pub encrypt_iv: [u8; BLOCK],
    pub decrypt_iv: [u8; BLOCK],
    history: [u8; 256],
    pub stats: Stats,
    last_good: Instant,
    last_request: Instant,
}

/// Why a UDP packet failed to decrypt.
#[derive(Debug, PartialEq, Eq)]
pub enum DecryptError {
    /// Not ours / corrupt / replayed.
    Invalid,
    /// Invalid, and nothing decrypted for >5 s: the caller should ask the client to resync.
    NeedResync,
}

impl CryptState {
    pub fn new_random() -> Self {
        use rand::RngCore;
        let mut rng = rand::thread_rng();
        let mut key = [0u8; BLOCK];
        let mut enc = [0u8; BLOCK];
        let mut dec = [0u8; BLOCK];
        rng.fill_bytes(&mut key);
        rng.fill_bytes(&mut enc);
        rng.fill_bytes(&mut dec);
        Self::with_keys(key, enc, dec)
    }

    pub fn with_keys(key: [u8; BLOCK], encrypt_iv: [u8; BLOCK], decrypt_iv: [u8; BLOCK]) -> Self {
        let now = Instant::now();
        Self {
            ocb: Ocb::new(&key),
            key,
            encrypt_iv,
            decrypt_iv,
            history: [decrypt_iv[1].wrapping_sub(1); 256],
            stats: Stats::default(),
            last_good: now,
            last_request: now,
        }
    }

    /// Client-requested resync: the client sent its current encrypt nonce.
    pub fn set_decrypt_iv(&mut self, iv: &[u8]) -> bool {
        if iv.len() != BLOCK {
            return false;
        }
        self.decrypt_iv.copy_from_slice(iv);
        self.stats.resync = self.stats.resync.wrapping_add(1);
        true
    }

    pub fn encrypt(&mut self, plain: &[u8]) -> Vec<u8> {
        increment_le(&mut self.encrypt_iv);
        let mut out = Vec::with_capacity(plain.len() + HEADER);
        out.extend_from_slice(&[self.encrypt_iv[0], 0, 0, 0]);
        out.extend_from_slice(plain);
        let tag = self.ocb.encrypt(&self.encrypt_iv, &mut out[HEADER..]);
        out[1..4].copy_from_slice(&tag[..3]);
        out
    }

    pub fn decrypt(&mut self, packet: &[u8]) -> Result<Vec<u8>, DecryptError> {
        if packet.len() < HEADER {
            return Err(DecryptError::Invalid);
        }
        let save_iv = self.decrypt_iv;
        let iv_byte = packet[0];
        let cur = self.decrypt_iv[0];
        let mut restore = false;
        let mut late: i32 = 0;
        let mut lost: i32 = 0;

        if cur.wrapping_add(1) == iv_byte {
            // In order.
            if iv_byte > cur {
                self.decrypt_iv[0] = iv_byte;
            } else if iv_byte < cur {
                self.decrypt_iv[0] = iv_byte;
                increment_le(&mut self.decrypt_iv[1..]);
            } else {
                return Err(self.fail());
            }
        } else {
            let mut diff = i32::from(iv_byte) - i32::from(cur);
            if diff > 128 {
                diff -= 256;
            } else if diff < -128 {
                diff += 256;
            }
            if iv_byte < cur && diff > -30 && diff < 0 {
                // Late packet, no wraparound.
                late = 1;
                lost = -1;
                self.decrypt_iv[0] = iv_byte;
                restore = true;
            } else if iv_byte > cur && diff > -30 && diff < 0 {
                // Late packet from before a wraparound.
                late = 1;
                lost = -1;
                self.decrypt_iv[0] = iv_byte;
                decrement_le(&mut self.decrypt_iv[1..]);
                restore = true;
            } else if iv_byte > cur && diff > 0 {
                // Lost a few packets.
                lost = i32::from(iv_byte) - i32::from(cur) - 1;
                self.decrypt_iv[0] = iv_byte;
            } else if iv_byte < cur && diff > 0 {
                // Lost a few packets across a wraparound.
                lost = 256 - i32::from(cur) + i32::from(iv_byte) - 1;
                self.decrypt_iv[0] = iv_byte;
                increment_le(&mut self.decrypt_iv[1..]);
            } else {
                return Err(self.fail());
            }
            if self.history[usize::from(self.decrypt_iv[0])] == self.decrypt_iv[1] {
                self.decrypt_iv = save_iv;
                return Err(self.fail());
            }
        }

        let mut plain = packet[HEADER..].to_vec();
        let tag = self.ocb.decrypt(&self.decrypt_iv, &mut plain);
        match tag {
            Some(tag) if tag[..3] == packet[1..4] => {}
            _ => {
                self.decrypt_iv = save_iv;
                return Err(self.fail());
            }
        }
        self.history[usize::from(self.decrypt_iv[0])] = self.decrypt_iv[1];
        if restore {
            self.decrypt_iv = save_iv;
        }
        self.stats.good = self.stats.good.wrapping_add(1);
        self.stats.late = self.stats.late.wrapping_add(late as u32);
        self.stats.lost = self.stats.lost.wrapping_add(lost as u32);
        self.last_good = Instant::now();
        Ok(plain)
    }

    fn fail(&mut self) -> DecryptError {
        let now = Instant::now();
        if now.duration_since(self.last_good) > Duration::from_secs(5)
            && now.duration_since(self.last_request) > Duration::from_secs(5)
        {
            self.last_request = now;
            DecryptError::NeedResync
        } else {
            DecryptError::Invalid
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex16(s: &str) -> [u8; 16] {
        hex::decode(s).unwrap().try_into().unwrap()
    }

    // OCB2-AES-128 vectors (Mumble TestCrypt); cross-checked against the RustPTT client's
    // ocb-aes128-rs implementation.
    #[test]
    fn ocb_vectors() {
        let key = hex16("000102030405060708090a0b0c0d0e0f");
        let nonce = hex16("000102030405060708090a0b0c0d0e0f");
        let ocb = Ocb::new(&key);

        let mut empty: [u8; 0] = [];
        assert_eq!(hex::encode(ocb.encrypt(&nonce, &mut empty)), "bf3108130773ad5ec70ec69e7875a7b0");

        let mut data: Vec<u8> = (0u8..40).collect();
        let tag = ocb.encrypt(&nonce, &mut data);
        assert_eq!(
            hex::encode(&data),
            "f75d6bc8b4dc8d66b836a2b08b32a6369f1cd3c5228d79fd6c267f5f6aa7b231c7dfb9d59951ae9c"
        );
        assert_eq!(hex::encode(tag), "9db0cdf880f73e3e10d4eb3217766688");
    }

    #[test]
    fn roundtrip_between_peers() {
        let mut server = CryptState::new_random();
        let mut client = CryptState::with_keys(server.key, server.decrypt_iv, server.encrypt_iv);
        for len in [0usize, 1, 15, 16, 17, 31, 32, 33, 100, 1000] {
            let msg: Vec<u8> = (0..len).map(|i| (i * 7 + 3) as u8).collect();
            let pkt = client.encrypt(&msg);
            assert_eq!(server.decrypt(&pkt).unwrap(), msg, "client->server len {len}");
            let pkt = server.encrypt(&msg);
            assert_eq!(client.decrypt(&pkt).unwrap(), msg, "server->client len {len}");
        }
        assert_eq!(server.stats.good, 10);
    }

    #[test]
    fn replay_and_late_packets() {
        let mut server = CryptState::new_random();
        let mut client = CryptState::with_keys(server.key, server.decrypt_iv, server.encrypt_iv);
        let p1 = client.encrypt(b"one");
        let p2 = client.encrypt(b"two");
        let p3 = client.encrypt(b"three");
        assert!(server.decrypt(&p1).is_ok());
        assert!(server.decrypt(&p3).is_ok()); // p2 lost for now
        assert_eq!(server.stats.lost, 1);
        assert_eq!(server.decrypt(&p2).unwrap(), b"two"); // late
        assert_eq!(server.stats.late, 1);
        assert_eq!(server.stats.lost, 0);
        assert!(server.decrypt(&p2).is_err()); // replay
        let mut tampered = client.encrypt(b"four");
        *tampered.last_mut().unwrap() ^= 1;
        assert!(server.decrypt(&tampered).is_err());
    }

    #[test]
    fn many_packets_cross_iv_wraparound() {
        let mut server = CryptState::new_random();
        let mut client = CryptState::with_keys(server.key, server.decrypt_iv, server.encrypt_iv);
        for i in 0..1000u32 {
            let pkt = client.encrypt(&i.to_le_bytes());
            assert_eq!(server.decrypt(&pkt).unwrap(), i.to_le_bytes());
        }
    }

    #[test]
    fn first_out_of_order_packet_after_key_setup_is_not_a_replay() {
        let key = [7u8; 16];
        let mut dec = [0u8; 16];
        dec[0] = 5; // decrypt_iv[1] == 0, the value an all-zero history would match
        let enc = [9u8; 16];
        let mut server = CryptState::with_keys(key, enc, dec);
        let mut client = CryptState::with_keys(key, dec, enc);
        let p1 = client.encrypt(b"one"); // iv byte 6
        let p2 = client.encrypt(b"two"); // iv byte 7, arrives first
        assert_eq!(server.decrypt(&p2).unwrap(), b"two");
        assert_eq!(server.decrypt(&p1).unwrap(), b"one"); // late, still accepted
        assert!(server.decrypt(&p2).is_err()); // a real replay is still caught
    }
}
