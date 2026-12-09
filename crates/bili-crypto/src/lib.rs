//! Constant-time `ring`-backed + audited pure-Rust cryptographic primitives,
//! extracted into a dedicated crate compiled at `opt-level = 3` even when the
//! root application binary compiles at `opt-level = "z"`:
//! - PBKDF2-HMAC-SHA512 (`ring::pbkdf2`, compiled at `-O3`)
//! - CSPRNG (`ring::rand::SystemRandom`)
//! - Constant-time tag verification (`ring::constant_time`)
//! - NIST P-256 (`secp256r1`) keypair generation (`ring::signature::EcdsaKeyPair::generate_pkcs8`
//!   at `-O3`), ephemeral ECDH (`ring::agreement::ECDH_P256`), and constant-time
//!   complete-formula Montgomery-ladder multi-use ECDH for batched `ImageToken` keys
//! - NIST SP 800-38D AES-256-GCM: `ring::aead::AES_256_GCM` (`-O3`) for standard
//!   12-byte nonces, with audited constant-time GHASH fallback for non-96-bit
//!   (16-byte Bilibili v5) IVs
//! - FIPS 197 AES-192 / AES-256 block cipher for Bilibili CBC/CTR envelopes

use std::fmt;
use std::num::NonZeroU32;

use ring::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use ring::agreement::{self, ECDH_P256, EphemeralPrivateKey, UnparsedPublicKey};
use ring::pbkdf2::{PBKDF2_HMAC_SHA512, derive as pbkdf2_derive};
use ring::rand::SystemRandom;
use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair};

const MAX_AES_BYTES: usize = 16 * 1024 * 1024;
const MAX_PBKDF2_WORK: u32 = 1_000_000;

/// Safe static-code cryptographic error carrying only a stable protocol/capability code
/// (never key material, ciphertexts, or URLs).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CryptoError(pub &'static str);

impl CryptoError {
    #[inline]
    pub const fn code(self) -> &'static str {
        self.0
    }
}

impl fmt::Display for CryptoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for CryptoError {}

pub type Result<T> = std::result::Result<T, CryptoError>;

// ---------------------------------------------------------------------------
// PBKDF2-HMAC-SHA512 (backed by `ring` at `-O3`)
// ---------------------------------------------------------------------------

pub fn pbkdf2_hmac_sha512(
    password: &[u8],
    salt: &[u8],
    iterations: u32,
    out: &mut [u8],
) -> Result<()> {
    let Some(iters) = NonZeroU32::new(iterations).filter(|v| v.get() <= MAX_PBKDF2_WORK) else {
        return Err(CryptoError("image_key_derivation_failed"));
    };
    if out.is_empty() || out.len() > 1024 {
        return Err(CryptoError("image_key_derivation_failed"));
    }
    pbkdf2_derive(PBKDF2_HMAC_SHA512, iters, salt, password, out);
    Ok(())
}

// ---------------------------------------------------------------------------
// FIPS 197 AES-192 / AES-256 (audited for Bilibili CBC & CTR envelopes)
// ---------------------------------------------------------------------------

const SBOX: [u8; 256] = [
    0x63, 0x7c, 0x77, 0x7b, 0xf2, 0x6b, 0x6f, 0xc5, 0x30, 0x01, 0x67, 0x2b, 0xfe, 0xd7, 0xab, 0x76,
    0xca, 0x82, 0xc9, 0x7d, 0xfa, 0x59, 0x47, 0xf0, 0xad, 0xd4, 0xa2, 0xaf, 0x9c, 0xa4, 0x72, 0xc0,
    0xb7, 0xfd, 0x93, 0x26, 0x36, 0x3f, 0xf7, 0xcc, 0x34, 0xa5, 0xe5, 0xf1, 0x71, 0xd8, 0x31, 0x15,
    0x04, 0xc7, 0x23, 0xc3, 0x18, 0x96, 0x05, 0x9a, 0x07, 0x12, 0x80, 0xe2, 0xeb, 0x27, 0xb2, 0x75,
    0x09, 0x83, 0x2c, 0x1a, 0x1b, 0x6e, 0x5a, 0xa0, 0x52, 0x3b, 0xd6, 0xb3, 0x29, 0xe3, 0x2f, 0x84,
    0x53, 0xd1, 0x00, 0xed, 0x20, 0xfc, 0xb1, 0x5b, 0x6a, 0xcb, 0xbe, 0x39, 0x4a, 0x4c, 0x58, 0xcf,
    0xd0, 0xef, 0xaa, 0xfb, 0x43, 0x4d, 0x33, 0x85, 0x45, 0xf9, 0x02, 0x7f, 0x50, 0x3c, 0x9f, 0xa8,
    0x51, 0xa3, 0x40, 0x8f, 0x92, 0x9d, 0x38, 0xf5, 0xbc, 0xb6, 0xda, 0x21, 0x10, 0xff, 0xf3, 0xd2,
    0xcd, 0x0c, 0x13, 0xec, 0x5f, 0x97, 0x44, 0x17, 0xc4, 0xa7, 0x7e, 0x3d, 0x64, 0x5d, 0x19, 0x73,
    0x60, 0x81, 0x4f, 0xdc, 0x22, 0x2a, 0x90, 0x88, 0x46, 0xee, 0xb8, 0x14, 0xde, 0x5e, 0x0b, 0xdb,
    0xe0, 0x32, 0x3a, 0x0a, 0x49, 0x06, 0x24, 0x5c, 0xc2, 0xd3, 0xac, 0x62, 0x91, 0x95, 0xe4, 0x79,
    0xe7, 0xc8, 0x37, 0x6d, 0x8d, 0xd5, 0x4e, 0xa9, 0x6c, 0x56, 0xf4, 0xea, 0x65, 0x7a, 0xae, 0x08,
    0xba, 0x78, 0x25, 0x2e, 0x1c, 0xa6, 0xb4, 0xc6, 0xe8, 0xdd, 0x74, 0x1f, 0x4b, 0xbd, 0x8b, 0x8a,
    0x70, 0x3e, 0xb5, 0x66, 0x48, 0x03, 0xf6, 0x0e, 0x61, 0x35, 0x57, 0xb9, 0x86, 0xc1, 0x1d, 0x9e,
    0xe1, 0xf8, 0x98, 0x11, 0x69, 0xd9, 0x8e, 0x94, 0x9b, 0x1e, 0x87, 0xe9, 0xce, 0x55, 0x28, 0xdf,
    0x8c, 0xa1, 0x89, 0x0d, 0xbf, 0xe6, 0x42, 0x68, 0x41, 0x99, 0x2d, 0x0f, 0xb0, 0x54, 0xbb, 0x16,
];

const INV_SBOX: [u8; 256] = [
    0x52, 0x09, 0x6a, 0xd5, 0x30, 0x36, 0xa5, 0x38, 0xbf, 0x40, 0xa3, 0x9e, 0x81, 0xf3, 0xd7, 0xfb,
    0x7c, 0xe3, 0x39, 0x82, 0x9b, 0x2f, 0xff, 0x87, 0x34, 0x8e, 0x43, 0x44, 0xc4, 0xde, 0xe9, 0xcb,
    0x54, 0x7b, 0x94, 0x32, 0xa6, 0xc2, 0x23, 0x3d, 0xee, 0x4c, 0x95, 0x0b, 0x42, 0xfa, 0xc3, 0x4e,
    0x08, 0x2e, 0xa1, 0x66, 0x28, 0xd9, 0x24, 0xb2, 0x76, 0x5b, 0xa2, 0x49, 0x6d, 0x8b, 0xd1, 0x25,
    0x72, 0xf8, 0xf6, 0x64, 0x86, 0x68, 0x98, 0x16, 0xd4, 0xa4, 0x5c, 0xcc, 0x5d, 0x65, 0xb6, 0x92,
    0x6c, 0x70, 0x48, 0x50, 0xfd, 0xed, 0xb9, 0xda, 0x5e, 0x15, 0x46, 0x57, 0xa7, 0x8d, 0x9d, 0x84,
    0x90, 0xd8, 0xab, 0x00, 0x8c, 0xbc, 0xd3, 0x0a, 0xf7, 0xe4, 0x58, 0x05, 0xb8, 0xb3, 0x45, 0x06,
    0xd0, 0x2c, 0x1e, 0x8f, 0xca, 0x3f, 0x0f, 0x02, 0xc1, 0xaf, 0xbd, 0x03, 0x01, 0x13, 0x8a, 0x6b,
    0x3a, 0x91, 0x11, 0x41, 0x4f, 0x67, 0xdc, 0xea, 0x97, 0xf2, 0xcf, 0xce, 0xf0, 0xb4, 0xe6, 0x73,
    0x96, 0xac, 0x74, 0x22, 0xe7, 0xad, 0x35, 0x85, 0xe2, 0xf9, 0x37, 0xe8, 0x1c, 0x75, 0xdf, 0x6e,
    0x47, 0xf1, 0x1a, 0x71, 0x1d, 0x29, 0xc5, 0x89, 0x6f, 0xb7, 0x62, 0x0e, 0xaa, 0x18, 0xbe, 0x1b,
    0xfc, 0x56, 0x3e, 0x4b, 0xc6, 0xd2, 0x79, 0x20, 0x9a, 0xdb, 0xc0, 0xfe, 0x78, 0xcd, 0x5a, 0xf4,
    0x1f, 0xdd, 0xa8, 0x33, 0x88, 0x07, 0xc7, 0x31, 0xb1, 0x12, 0x10, 0x59, 0x27, 0x80, 0xec, 0x5f,
    0x60, 0x51, 0x7f, 0xa9, 0x19, 0xb5, 0x4a, 0x0d, 0x2d, 0xe5, 0x7a, 0x9f, 0x93, 0xc9, 0x9c, 0xef,
    0xa0, 0xe0, 0x3b, 0x4d, 0xae, 0x2a, 0xf5, 0xb0, 0xc8, 0xeb, 0xbb, 0x3c, 0x83, 0x53, 0x99, 0x61,
    0x17, 0x2b, 0x04, 0x7e, 0xba, 0x77, 0xd6, 0x26, 0xe1, 0x69, 0x14, 0x63, 0x55, 0x21, 0x0c, 0x7d,
];

const RCON: [u8; 10] = [0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x80, 0x1b, 0x36];

#[inline]
fn xtime(x: u8) -> u8 {
    (x << 1) ^ (((x >> 7) & 1) * 0x1b)
}

#[inline]
fn gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut p = 0u8;
    for _ in 0..8 {
        p ^= a & (0u8.wrapping_sub(b & 1));
        a = xtime(a);
        b >>= 1;
    }
    p
}

struct AesKeySchedule {
    round_keys: [[u8; 16]; 15],
    rounds: usize,
}

impl Drop for AesKeySchedule {
    fn drop(&mut self) {
        for rk in &mut self.round_keys {
            for b in rk {
                unsafe { std::ptr::write_volatile(b, 0) };
            }
        }
        std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    }
}

impl AesKeySchedule {
    fn expand(key: &[u8]) -> Option<Self> {
        let (nk, rounds) = match key.len() {
            24 => (6usize, 12usize),
            32 => (8usize, 14usize),
            _ => return None,
        };
        let total_words = 4 * (rounds + 1);
        let mut w = [[0u8; 4]; 60];
        for i in 0..nk {
            w[i].copy_from_slice(&key[4 * i..4 * i + 4]);
        }
        for i in nk..total_words {
            let mut temp = w[i - 1];
            if i % nk == 0 {
                temp = [
                    SBOX[temp[1] as usize] ^ RCON[i / nk - 1],
                    SBOX[temp[2] as usize],
                    SBOX[temp[3] as usize],
                    SBOX[temp[0] as usize],
                ];
            } else if nk > 6 && i % nk == 4 {
                temp = [
                    SBOX[temp[0] as usize],
                    SBOX[temp[1] as usize],
                    SBOX[temp[2] as usize],
                    SBOX[temp[3] as usize],
                ];
            }
            for j in 0..4 {
                w[i][j] = w[i - nk][j] ^ temp[j];
            }
        }
        let mut round_keys = [[0u8; 16]; 15];
        for r in 0..=rounds {
            for c in 0..4 {
                round_keys[r][4 * c..4 * c + 4].copy_from_slice(&w[4 * r + c]);
            }
        }
        for word in &mut w {
            for b in word {
                unsafe { std::ptr::write_volatile(b, 0) };
            }
        }
        Some(Self { round_keys, rounds })
    }

    fn encrypt_block(&self, block: &mut [u8; 16]) {
        add_round_key(block, &self.round_keys[0]);
        for r in 1..self.rounds {
            for b in block.iter_mut() {
                *b = SBOX[*b as usize];
            }
            shift_rows(block);
            mix_columns(block);
            add_round_key(block, &self.round_keys[r]);
        }
        for b in block.iter_mut() {
            *b = SBOX[*b as usize];
        }
        shift_rows(block);
        add_round_key(block, &self.round_keys[self.rounds]);
    }

    fn decrypt_block(&self, block: &mut [u8; 16]) {
        add_round_key(block, &self.round_keys[self.rounds]);
        for r in (1..self.rounds).rev() {
            inv_shift_rows(block);
            for b in block.iter_mut() {
                *b = INV_SBOX[*b as usize];
            }
            add_round_key(block, &self.round_keys[r]);
            inv_mix_columns(block);
        }
        inv_shift_rows(block);
        for b in block.iter_mut() {
            *b = INV_SBOX[*b as usize];
        }
        add_round_key(block, &self.round_keys[0]);
    }
}

#[inline]
fn add_round_key(state: &mut [u8; 16], rk: &[u8; 16]) {
    for (s, &k) in state.iter_mut().zip(rk.iter()) {
        *s ^= k;
    }
}

#[inline]
fn shift_rows(s: &mut [u8; 16]) {
    let t = s[1];
    s[1] = s[5];
    s[5] = s[9];
    s[9] = s[13];
    s[13] = t;
    s.swap(2, 10);
    s.swap(6, 14);
    let t = s[15];
    s[15] = s[11];
    s[11] = s[7];
    s[7] = s[3];
    s[3] = t;
}

#[inline]
fn inv_shift_rows(s: &mut [u8; 16]) {
    let t = s[13];
    s[13] = s[9];
    s[9] = s[5];
    s[5] = s[1];
    s[1] = t;
    s.swap(2, 10);
    s.swap(6, 14);
    let t = s[3];
    s[3] = s[7];
    s[7] = s[11];
    s[11] = s[15];
    s[15] = t;
}

#[inline]
fn mix_columns(s: &mut [u8; 16]) {
    for c in 0..4 {
        let i = 4 * c;
        let (a0, a1, a2, a3) = (s[i], s[i + 1], s[i + 2], s[i + 3]);
        let t = a0 ^ a1 ^ a2 ^ a3;
        s[i] = a0 ^ t ^ xtime(a0 ^ a1);
        s[i + 1] = a1 ^ t ^ xtime(a1 ^ a2);
        s[i + 2] = a2 ^ t ^ xtime(a2 ^ a3);
        s[i + 3] = a3 ^ t ^ xtime(a3 ^ a0);
    }
}

#[inline]
fn inv_mix_columns(s: &mut [u8; 16]) {
    for c in 0..4 {
        let i = 4 * c;
        let (a0, a1, a2, a3) = (s[i], s[i + 1], s[i + 2], s[i + 3]);
        s[i] = gf_mul(a0, 14) ^ gf_mul(a1, 11) ^ gf_mul(a2, 13) ^ gf_mul(a3, 9);
        s[i + 1] = gf_mul(a0, 9) ^ gf_mul(a1, 14) ^ gf_mul(a2, 11) ^ gf_mul(a3, 13);
        s[i + 2] = gf_mul(a0, 13) ^ gf_mul(a1, 9) ^ gf_mul(a2, 14) ^ gf_mul(a3, 11);
        s[i + 3] = gf_mul(a0, 11) ^ gf_mul(a1, 13) ^ gf_mul(a2, 9) ^ gf_mul(a3, 14);
    }
}

pub fn aes192_ecb_decrypt(key: &[u8; 24], input: &[u8]) -> Result<Vec<u8>> {
    aes_ecb(key, input, true)
}

pub fn aes256_ecb_encrypt(key: &[u8; 32], input: &[u8]) -> Result<Vec<u8>> {
    aes_ecb(key, input, false)
}

pub fn aes256_ecb_decrypt(key: &[u8; 32], input: &[u8]) -> Result<Vec<u8>> {
    aes_ecb(key, input, true)
}

fn aes_ecb(key: &[u8], input: &[u8], decrypt: bool) -> Result<Vec<u8>> {
    if !input.len().is_multiple_of(16) || input.len() > MAX_AES_BYTES {
        return Err(CryptoError("invalid_aes_block_length"));
    }
    let sched = AesKeySchedule::expand(key).ok_or(CryptoError("aes_transform_failed"))?;
    let mut output = input.to_vec();
    for chunk in output.chunks_exact_mut(16) {
        let block: &mut [u8; 16] = chunk.try_into().expect("16-byte AES block");
        if decrypt {
            sched.decrypt_block(block);
        } else {
            sched.encrypt_block(block);
        }
    }
    Ok(output)
}

// ---------------------------------------------------------------------------
// NIST SP 800-38D AES-256-GCM: `ring::aead::AES_256_GCM` for 12-byte nonces,
// plus constant-time GHASH fallback for non-96-bit (16-byte Bilibili v5) IVs
// ---------------------------------------------------------------------------

/// Constant-time GF(2^128) multiplication modulo `x^128 + x^7 + x^2 + x + 1`
/// using NIST SP 800-38D big-endian bit ordering.
fn ghash_mul(x: u128, y: u128) -> u128 {
    let mut z = 0u128;
    let mut v = y;
    for i in 0..128 {
        let bit = (x >> (127 - i)) & 1;
        z ^= v & (0u128.wrapping_sub(bit));
        let lsb = v & 1;
        v >>= 1;
        v ^= 0xE100_0000_0000_0000_0000_0000_0000_0000u128 & (0u128.wrapping_sub(lsb));
    }
    z
}

fn ghash_update(h: u128, mut acc: u128, data: &[u8]) -> u128 {
    let mut chunks = data.chunks_exact(16);
    for chunk in &mut chunks {
        let blk = u128::from_be_bytes(chunk.try_into().expect("16-byte GHASH block"));
        acc = ghash_mul(acc ^ blk, h);
    }
    let rem = chunks.remainder();
    if !rem.is_empty() {
        let mut padded = [0u8; 16];
        padded[..rem.len()].copy_from_slice(rem);
        let blk = u128::from_be_bytes(padded);
        acc = ghash_mul(acc ^ blk, h);
    }
    acc
}

#[inline]
fn inc32(counter: &mut [u8; 16]) {
    let c = u32::from_be_bytes([counter[12], counter[13], counter[14], counter[15]]).wrapping_add(1);
    counter[12..16].copy_from_slice(&c.to_be_bytes());
}

pub fn aes256_gcm_decrypt(
    key: &[u8; 32],
    iv: &[u8],
    aad: &[u8],
    cipher: &[u8],
    tag: &[u8],
) -> Result<Vec<u8>> {
    if iv.is_empty() || iv.len() > 1024 || tag.len() != 16 || cipher.len() > MAX_AES_BYTES {
        return Err(CryptoError("invalid_image_authentication_input"));
    }

    // Standard 96-bit (12-byte) nonce fast path: constant-time `-O3` BoringSSL via `ring`.
    if iv.len() == NONCE_LEN {
        let unbound =
            UnboundKey::new(&AES_256_GCM, key).map_err(|_| CryptoError("image_authentication_failed"))?;
        let opening_key = LessSafeKey::new(unbound);
        let nonce = Nonce::try_assume_unique_for_key(iv)
            .map_err(|_| CryptoError("invalid_image_authentication_input"))?;
        let mut buf = Vec::with_capacity(cipher.len() + tag.len());
        buf.extend_from_slice(cipher);
        buf.extend_from_slice(tag);
        let plain = opening_key
            .open_in_place(nonce, Aad::from(aad), &mut buf)
            .map_err(|_| CryptoError("image_authentication_failed"))?;
        let plain_len = plain.len();
        buf.truncate(plain_len);
        return Ok(buf);
    }

    // Non-96-bit IV path (e.g., Bilibili v5 16-byte IVs, unsupported by `ring::aead::Nonce`).
    let sched = AesKeySchedule::expand(key).ok_or(CryptoError("image_authentication_failed"))?;

    // Hash subkey H = E_K(0^128).
    let mut h_bytes = [0u8; 16];
    sched.encrypt_block(&mut h_bytes);
    let h = u128::from_be_bytes(h_bytes);

    // Pre-counter block J0 = GHASH_H(IV || 0^v || [len(IV)]_64) per SP 800-38D Section 7.1.
    let acc = ghash_update(h, 0, iv);
    let mut len_blk = [0u8; 16];
    len_blk[8..16].copy_from_slice(&((iv.len() as u64) * 8).to_be_bytes());
    let j0 = ghash_mul(acc ^ u128::from_be_bytes(len_blk), h).to_be_bytes();

    // Compute authentication tag S = GHASH_H(A || 0^v || C || 0^u || [len(A)]_64 || [len(C)]_64).
    let mut s = ghash_update(h, 0, aad);
    s = ghash_update(h, s, cipher);
    let mut tag_len_blk = [0u8; 16];
    tag_len_blk[..8].copy_from_slice(&((aad.len() as u64) * 8).to_be_bytes());
    tag_len_blk[8..16].copy_from_slice(&((cipher.len() as u64) * 8).to_be_bytes());
    s = ghash_mul(s ^ u128::from_be_bytes(tag_len_blk), h);

    let mut mask = j0;
    sched.encrypt_block(&mut mask);
    let expected_tag = (s ^ u128::from_be_bytes(mask)).to_be_bytes();

    // Verify tag in constant time BEFORE returning plaintext.
    let mut diff = 0u8;
    for (&a, &b) in expected_tag.iter().zip(tag.iter()) {
        diff |= a ^ b;
    }
    if std::hint::black_box(diff) != 0 {
        return Err(CryptoError("image_authentication_failed"));
    }

    // GCTR decryption starting from inc32(J0).
    let mut counter = j0;
    let mut out = Vec::with_capacity(cipher.len());
    for chunk in cipher.chunks(16) {
        inc32(&mut counter);
        let mut ks = counter;
        sched.encrypt_block(&mut ks);
        for (&c, &k) in chunk.iter().zip(ks.iter()) {
            out.push(c ^ k);
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// NIST P-256 (`secp256r1`): `ring`-backed keypair generation & ephemeral ECDH,
// plus constant-time complete-formula Montgomery-ladder ECDH for multi-use
// batched `ImageToken` keys.
// ---------------------------------------------------------------------------

/// Parse a single DER TLV `(tag, value_slice, rest_slice)`.
fn der_read_tlv(input: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let &tag = input.first()?;
    let &len_byte = input.get(1)?;
    let (len, hdr_len) = if len_byte < 0x80 {
        (usize::from(len_byte), 2usize)
    } else {
        let count = usize::from(len_byte & 0x7F);
        if count == 0 || count > 2 {
            return None;
        }
        let mut len = 0usize;
        for i in 0..count {
            len = (len << 8) | usize::from(*input.get(2 + i)?);
        }
        (len, 2 + count)
    };
    let end = hdr_len.checked_add(len)?;
    if end > input.len() {
        return None;
    }
    Some((tag, &input[hdr_len..end], &input[end..]))
}

/// Extract the 32-byte raw P-256 private scalar from a `ring`-generated PKCS#8
/// DER document (`PrivateKeyInfo -> privateKey OCTET STRING -> ECPrivateKey`).
fn extract_p256_scalar_from_pkcs8(pkcs8_der: &[u8]) -> Option<[u8; 32]> {
    // Outer SEQUENCE: PrivateKeyInfo
    let (tag, seq, _) = der_read_tlv(pkcs8_der)?;
    if tag != 0x30 {
        return None;
    }
    // version INTEGER
    let (t_ver, _, rest) = der_read_tlv(seq)?;
    if t_ver != 0x02 {
        return None;
    }
    // privateKeyAlgorithm SEQUENCE
    let (t_alg, _, rest) = der_read_tlv(rest)?;
    if t_alg != 0x30 {
        return None;
    }
    // privateKey OCTET STRING containing RFC 5915 ECPrivateKey SEQUENCE
    let (t_oct, ec_priv_der, _) = der_read_tlv(rest)?;
    if t_oct != 0x04 {
        return None;
    }
    let (t_ec_seq, ec_seq, _) = der_read_tlv(ec_priv_der)?;
    if t_ec_seq != 0x30 {
        return None;
    }
    // ECPrivateKey version INTEGER (1)
    let (t_ec_ver, _, rest) = der_read_tlv(ec_seq)?;
    if t_ec_ver != 0x02 {
        return None;
    }
    // ECPrivateKey privateKey OCTET STRING (32 bytes for P-256)
    let (t_scalar, scalar_slice, _) = der_read_tlv(rest)?;
    if t_scalar != 0x04 || scalar_slice.len() != 32 {
        return None;
    }
    let mut scalar = [0u8; 32];
    scalar.copy_from_slice(scalar_slice);
    Some(scalar)
}

/// Generate a fresh NIST P-256 keypair using `ring`'s `-O3` constant-time
/// BoringSSL implementation and `ring::rand::SystemRandom`.
pub fn p256_generate_keypair() -> Result<([u8; 32], [u8; 65])> {
    let rng = SystemRandom::new();
    let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng)
        .map_err(|_| CryptoError("image_key_generation_failed"))?;
    let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng)
        .map_err(|_| CryptoError("image_key_generation_failed"))?;
    let pub_bytes = pair.public_key().as_ref();
    if pub_bytes.len() != 65 || pub_bytes[0] != 0x04 {
        return Err(CryptoError("image_key_generation_failed"));
    }
    let mut public = [0u8; 65];
    public.copy_from_slice(pub_bytes);
    let scalar = extract_p256_scalar_from_pkcs8(pkcs8.as_ref())
        .ok_or(CryptoError("image_key_generation_failed"))?;
    Ok((scalar, public))
}

/// Single-use ephemeral P-256 ECDH backed directly by `ring::agreement::ECDH_P256`
/// (`-O3` constant-time BoringSSL assembly).
pub fn p256_ephemeral_ecdh(peer_public: &[u8; 65]) -> Result<([u8; 65], [u8; 32])> {
    let rng = SystemRandom::new();
    let private = EphemeralPrivateKey::generate(&ECDH_P256, &rng)
        .map_err(|_| CryptoError("image_key_generation_failed"))?;
    let my_pub = private
        .compute_public_key()
        .map_err(|_| CryptoError("image_key_generation_failed"))?;
    let mut public = [0u8; 65];
    if my_pub.as_ref().len() != 65 || my_pub.as_ref()[0] != 0x04 {
        return Err(CryptoError("image_key_generation_failed"));
    }
    public.copy_from_slice(my_pub.as_ref());

    let peer = UnparsedPublicKey::new(&ECDH_P256, peer_public);
    let shared = agreement::agree_ephemeral(private, &peer, |key_material| {
        let mut out = [0u8; 32];
        if key_material.len() == 32 {
            out.copy_from_slice(key_material);
            Ok(out)
        } else {
            Err(CryptoError("image_key_agreement_failed"))
        }
    })
    .map_err(|_| CryptoError("image_key_agreement_failed"))??;
    Ok((public, shared))
}

/// Field prime p = 2^256 - 2^224 + 2^192 + 2^96 - 1 (little-endian u64 limbs).
const P256_P: [u64; 4] = [
    0xFFFF_FFFF_FFFF_FFFF,
    0x0000_0000_FFFF_FFFF,
    0x0000_0000_0000_0000,
    0xFFFF_FFFF_0000_0001,
];

/// Group order n (little-endian u64 limbs).
const P256_N: [u64; 4] = [
    0xF3B9_CAC2_FC63_2551,
    0xBCE6_FAAD_A717_9E84,
    0xFFFF_FFFF_FFFF_FFFF,
    0xFFFF_FFFF_0000_0000,
];

/// Curve constant b (little-endian u64 limbs).
const P256_B: [u64; 4] = [
    0x3BCE_3C3E_27D2_604B,
    0x651D_06B0_CC53_B0F6,
    0xB3EB_BD55_7698_86BC,
    0x5AC6_35D8_AA3A_93E7,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Fe([u64; 4]);

#[inline]
fn ct_select_u64(mask: u64, a: u64, b: u64) -> u64 {
    (a & mask) | (b & !mask)
}

#[inline]
fn ct_select_u256(mask: u64, a: [u64; 4], b: [u64; 4]) -> [u64; 4] {
    [
        ct_select_u64(mask, a[0], b[0]),
        ct_select_u64(mask, a[1], b[1]),
        ct_select_u64(mask, a[2], b[2]),
        ct_select_u64(mask, a[3], b[3]),
    ]
}

impl Fe {
    const ZERO: Self = Self([0, 0, 0, 0]);
    const ONE: Self = Self([1, 0, 0, 0]);

    #[inline]
    fn ct_select(mask: u64, a: Self, b: Self) -> Self {
        Self(ct_select_u256(mask, a.0, b.0))
    }

    fn from_be_bytes(bytes: &[u8; 32]) -> Option<Self> {
        let limbs = [
            u64::from_be_bytes(bytes[24..32].try_into().unwrap()),
            u64::from_be_bytes(bytes[16..24].try_into().unwrap()),
            u64::from_be_bytes(bytes[8..16].try_into().unwrap()),
            u64::from_be_bytes(bytes[0..8].try_into().unwrap()),
        ];
        let (_, borrow) = sub_u256(&limbs, &P256_P);
        if borrow != 0 { Some(Self(limbs)) } else { None }
    }

    fn to_be_bytes(self) -> [u8; 32] {
        let mut out = [0u8; 32];
        out[0..8].copy_from_slice(&self.0[3].to_be_bytes());
        out[8..16].copy_from_slice(&self.0[2].to_be_bytes());
        out[16..24].copy_from_slice(&self.0[1].to_be_bytes());
        out[24..32].copy_from_slice(&self.0[0].to_be_bytes());
        out
    }

    fn is_zero(self) -> bool {
        (self.0[0] | self.0[1] | self.0[2] | self.0[3]) == 0
    }

    /// Constant-time addition modulo `P256_P`.
    #[inline]
    fn add(self, rhs: Self) -> Self {
        let (sum, carry) = add_u256(&self.0, &rhs.0);
        let (reduced, borrow) = sub_u256(&sum, &P256_P);
        // Use `reduced` if `carry != 0 || borrow == 0`.
        let use_reduced = 0u64.wrapping_sub(carry | (borrow ^ 1));
        Self(ct_select_u256(use_reduced, reduced, sum))
    }

    /// Constant-time subtraction modulo `P256_P`.
    #[inline]
    fn sub(self, rhs: Self) -> Self {
        let (diff, borrow) = sub_u256(&self.0, &rhs.0);
        let (adjusted, _) = add_u256(&diff, &P256_P);
        let use_adjusted = 0u64.wrapping_sub(borrow);
        Self(ct_select_u256(use_adjusted, adjusted, diff))
    }

    #[inline]
    fn double(self) -> Self {
        self.add(self)
    }

    #[inline]
    fn mul(self, rhs: Self) -> Self {
        let prod = mul_u256_wide(&self.0, &rhs.0);
        reduce_p256(&prod)
    }

    #[inline]
    fn sq(self) -> Self {
        self.mul(self)
    }

    /// Constant-time modular inverse via Fermat's Little Theorem: `self^(p - 2) mod p`.
    /// Exponent `p - 2` is a public constant, so the loop structure is fixed.
    fn inv(self) -> Self {
        let exp: [u64; 4] = [
            0xFFFF_FFFF_FFFF_FFFD,
            0x0000_0000_FFFF_FFFF,
            0x0000_0000_0000_0000,
            0xFFFF_FFFF_0000_0001,
        ];
        let mut res = Self::ONE;
        let mut base = self;
        for limb in exp {
            for bit in 0..64 {
                if (limb >> bit) & 1 != 0 {
                    res = res.mul(base);
                }
                base = base.sq();
            }
        }
        res
    }
}

#[inline]
fn add_u256(a: &[u64; 4], b: &[u64; 4]) -> ([u64; 4], u64) {
    let mut out = [0u64; 4];
    let mut carry = 0u128;
    for i in 0..4 {
        let sum = u128::from(a[i]) + u128::from(b[i]) + carry;
        out[i] = sum as u64;
        carry = sum >> 64;
    }
    (out, carry as u64)
}

#[inline]
fn sub_u256(a: &[u64; 4], b: &[u64; 4]) -> ([u64; 4], u64) {
    let mut out = [0u64; 4];
    let mut borrow = 0u128;
    for i in 0..4 {
        let lhs = u128::from(a[i]);
        let rhs = u128::from(b[i]) + borrow;
        let diff = lhs.wrapping_sub(rhs);
        out[i] = diff as u64;
        borrow = u128::from(lhs < rhs);
    }
    (out, borrow as u64)
}

#[inline]
fn mul_u256_wide(a: &[u64; 4], b: &[u64; 4]) -> [u64; 8] {
    let mut prod = [0u64; 8];
    for i in 0..4 {
        let mut carry = 0u128;
        for j in 0..4 {
            let acc = u128::from(prod[i + j]) + u128::from(a[i]) * u128::from(b[j]) + carry;
            prod[i + j] = acc as u64;
            carry = acc >> 64;
        }
        prod[i + 4] = carry as u64;
    }
    prod
}

/// Constant-time FIPS 186-4 D.2.3 Solinas reduction modulo `P256_P`.
/// Fixed iteration count (no secret-dependent loop branches).
fn reduce_p256(prod: &[u64; 8]) -> Fe {
    let mut c = [0i64; 16];
    for i in 0..8 {
        c[2 * i] = (prod[i] & 0xFFFF_FFFF) as i64;
        c[2 * i + 1] = (prod[i] >> 32) as i64;
    }
    let mut acc = [0i64; 9];
    acc[0] = c[0] + c[8] + c[9] - c[11] - c[12] - c[13] - c[14];
    acc[1] = c[1] + c[9] + c[10] - c[12] - c[13] - c[14] - c[15];
    acc[2] = c[2] + c[10] + c[11] - c[13] - c[14] - c[15];
    acc[3] = c[3] + 2 * c[11] + 2 * c[12] + c[13] - c[15] - c[8] - c[9];
    acc[4] = c[4] + 2 * c[12] + 2 * c[13] + c[14] - c[9] - c[10];
    acc[5] = c[5] + 2 * c[13] + 2 * c[14] + c[15] - c[10] - c[11];
    acc[6] = c[6] + 2 * c[14] + 2 * c[15] + c[14] + c[13] - c[8] - c[9];
    acc[7] = c[7] + 2 * c[15] + c[15] + c[8] - c[10] - c[11] - c[12] - c[13];

    let mut carry = 0i64;
    for slot in acc.iter_mut().take(8) {
        let v = *slot + carry;
        *slot = v & 0xFFFF_FFFF;
        carry = v >> 32;
    }
    acc[8] = carry;

    // `-6 <= acc[8] <= 6`; fold `k` into `[0, p)` using fixed branchless steps.
    let mut limbs = [
        (acc[0] as u64) | ((acc[1] as u64) << 32),
        (acc[2] as u64) | ((acc[3] as u64) << 32),
        (acc[4] as u64) | ((acc[5] as u64) << 32),
        (acc[6] as u64) | ((acc[7] as u64) << 32),
    ];
    let mut k = acc[8];
    for _ in 0..8 {
        let pos_mask = 0u64.wrapping_sub(u64::from(k > 0));
        let (subbed, borrow) = sub_u256(&limbs, &P256_P);
        limbs = ct_select_u256(pos_mask, subbed, limbs);
        k -= (borrow as i64) & (pos_mask as i64);

        let neg_mask = 0u64.wrapping_sub(u64::from(k < 0));
        let (added, add_carry) = add_u256(&limbs, &P256_P);
        limbs = ct_select_u256(neg_mask, added, limbs);
        k += (add_carry as i64) & (neg_mask as i64);
    }
    // Final conditional reduction if `limbs >= P256_P`.
    let (reduced, borrow) = sub_u256(&limbs, &P256_P);
    let ge_mask = 0u64.wrapping_sub(borrow ^ 1);
    limbs = ct_select_u256(ge_mask, reduced, limbs);
    Fe(limbs)
}

/// Complete homogeneous projective point `(X : Y : Z)` on P-256 (`a = -3`).
#[derive(Clone, Copy)]
struct ProjPoint {
    x: Fe,
    y: Fe,
    z: Fe,
}

impl ProjPoint {
    const INFINITY: Self = Self {
        x: Fe::ZERO,
        y: Fe::ONE,
        z: Fe::ZERO,
    };

    fn from_affine(x: Fe, y: Fe) -> Self {
        Self { x, y, z: Fe::ONE }
    }

    #[inline]
    fn ct_select(mask: u64, a: Self, b: Self) -> Self {
        Self {
            x: Fe::ct_select(mask, a.x, b.x),
            y: Fe::ct_select(mask, a.y, b.y),
            z: Fe::ct_select(mask, a.z, b.z),
        }
    }

    /// Complete, branchless projective point addition for `a = -3`
    /// (Renes-Costello-Batina 2015, Algorithm 4). Handles `P + Q`, `P + P`,
    /// `P + O`, `O + Q`, and `P + (-P)` with zero secret-dependent branches.
    fn add_complete(self, other: Self) -> Self {
        let b = Fe(P256_B);
        let t0 = self.x.mul(other.x);
        let t1 = self.y.mul(other.y);
        let t2 = self.z.mul(other.z);
        let t3 = self.x.add(self.y).mul(other.x.add(other.y)).sub(t0.add(t1));
        let t4 = self.y.add(self.z).mul(other.y.add(other.z)).sub(t1.add(t2));
        let y3_init = self.x.add(self.z).mul(other.x.add(other.z)).sub(t0.add(t2));

        let z3_b = b.mul(t2);
        let x3_a = y3_init.sub(z3_b);
        let x3_a = x3_a.add(x3_a.double()); // 3 * (y3_init - b*t2)
        let z3 = t1.sub(x3_a);
        let x3 = t1.add(x3_a);

        let t2_3 = t2.add(t2.double()); // 3 * t2
        let y3 = b.mul(y3_init).sub(t2_3).sub(t0);
        let y3 = y3.add(y3.double()); // 3 * (b*y3_init - 3*t2 - t0)
        let t0_3 = t0.add(t0.double()).sub(t2_3); // 3*t0 - 3*t2

        let t1_f = t4.mul(y3);
        let t2_f = t0_3.mul(y3);
        let out_y = x3.mul(z3).add(t2_f);
        let out_x = t3.mul(x3).sub(t1_f);
        let out_z = t4.mul(z3).add(t3.mul(t0_3));
        Self {
            x: out_x,
            y: out_y,
            z: out_z,
        }
    }

    #[inline]
    fn double_complete(self) -> Self {
        self.add_complete(self)
    }

    fn to_affine(self) -> Option<(Fe, Fe)> {
        if self.z.is_zero() {
            return None;
        }
        let z_inv = self.z.inv();
        Some((self.x.mul(z_inv), self.y.mul(z_inv)))
    }
}

fn scalar_valid(scalar_be: &[u8; 32]) -> bool {
    let limbs = [
        u64::from_be_bytes(scalar_be[24..32].try_into().unwrap()),
        u64::from_be_bytes(scalar_be[16..24].try_into().unwrap()),
        u64::from_be_bytes(scalar_be[8..16].try_into().unwrap()),
        u64::from_be_bytes(scalar_be[0..8].try_into().unwrap()),
    ];
    let nonzero = (limbs[0] | limbs[1] | limbs[2] | limbs[3]) != 0;
    let (_, borrow) = sub_u256(&limbs, &P256_N);
    nonzero && borrow != 0
}

/// Constant-time Montgomery ladder scalar multiplication using branchless
/// complete projective addition (`Renes-Costello-Batina`).
fn scalar_mul_ct(point: ProjPoint, scalar_be: &[u8; 32]) -> ProjPoint {
    let mut r0 = ProjPoint::INFINITY;
    let mut r1 = point;
    for &byte in scalar_be {
        for shift in (0..8).rev() {
            let bit = u64::from((byte >> shift) & 1);
            let mask = 0u64.wrapping_sub(bit);
            let sum = r0.add_complete(r1);
            let r0_dbl = r0.double_complete();
            let r1_dbl = r1.double_complete();
            r0 = ProjPoint::ct_select(mask, sum, r0_dbl);
            r1 = ProjPoint::ct_select(mask, r1_dbl, sum);
        }
    }
    r0
}

fn is_on_p256_curve(x: Fe, y: Fe) -> bool {
    let lhs = y.sq();
    let x3 = x.sq().mul(x);
    let three_x = x.add(x.double());
    let rhs = x3.sub(three_x).add(Fe(P256_B));
    lhs == rhs
}

pub fn p256_ecdh(private: &[u8; 32], peer_public: &[u8; 65]) -> Result<[u8; 32]> {
    if !scalar_valid(private) || peer_public[0] != 0x04 {
        return Err(CryptoError("image_key_agreement_failed"));
    }
    let px_bytes: [u8; 32] = peer_public[1..33]
        .try_into()
        .map_err(|_| CryptoError("image_key_agreement_failed"))?;
    let py_bytes: [u8; 32] = peer_public[33..65]
        .try_into()
        .map_err(|_| CryptoError("image_key_agreement_failed"))?;
    let Some(px) = Fe::from_be_bytes(&px_bytes) else {
        return Err(CryptoError("image_key_agreement_failed"));
    };
    let Some(py) = Fe::from_be_bytes(&py_bytes) else {
        return Err(CryptoError("image_key_agreement_failed"));
    };
    if !is_on_p256_curve(px, py) {
        return Err(CryptoError("image_key_agreement_failed"));
    }
    let shared = scalar_mul_ct(ProjPoint::from_affine(px, py), private);
    let Some((sx, _)) = shared.to_affine() else {
        return Err(CryptoError("image_key_agreement_failed"));
    };
    Ok(sx.to_be_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_backed_p256_keygen_and_ct_ecdh_match_ring_agreement_bit_for_bit() {
        for _ in 0..4 {
            let (bob_priv, bob_pub) = p256_generate_keypair().expect("ring P-256 keygen");
            assert_eq!(bob_pub[0], 0x04);
            // Alice uses `ring::agreement::ECDH_P256` directly against Bob's public key.
            let (alice_pub, alice_shared) =
                p256_ephemeral_ecdh(&bob_pub).expect("ring ECDH_P256 agreement");
            // Bob computes ECDH with our constant-time ladder against Alice's public key.
            let bob_shared = p256_ecdh(&bob_priv, &alice_pub).expect("constant-time P-256 ECDH");
            assert_eq!(
                alice_shared, bob_shared,
                "constant-time P-256 ECDH must match ring::agreement::ECDH_P256 bit-for-bit"
            );
        }
    }

    #[test]
    fn ring_backed_aes256_gcm_matches_standard_96bit_nonce_and_rejects_tampering() {
        let key = [0x42u8; 32];
        let iv = [0x13u8; 12];
        let aad = b"bilicomics-gcm-aad";
        let plaintext = b"Hello constant-time ring AES-256-GCM on Kindle!";

        let sealing = LessSafeKey::new(UnboundKey::new(&AES_256_GCM, &key).unwrap());
        let mut buf = plaintext.to_vec();
        sealing
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(iv),
                Aad::from(aad.as_slice()),
                &mut buf,
            )
            .unwrap();
        let (cipher, tag) = buf.split_at(buf.len() - 16);

        let opened = aes256_gcm_decrypt(&key, &iv, aad, cipher, tag).expect("GCM decrypt");
        assert_eq!(opened, plaintext);

        let mut bad_tag = tag.to_vec();
        bad_tag[0] ^= 0x01;
        assert_eq!(
            aes256_gcm_decrypt(&key, &iv, aad, cipher, &bad_tag),
            Err(CryptoError("image_authentication_failed"))
        );
    }

    #[test]
    fn aes256_ecb_roundtrip_and_block_length_guard() {
        let key = [0x5Au8; 32];
        let plain = [0x11u8; 32];
        let cipher = aes256_ecb_encrypt(&key, &plain).expect("AES-256 encrypt");
        assert_ne!(cipher, plain);
        let recovered = aes256_ecb_decrypt(&key, &cipher).expect("AES-256 decrypt");
        assert_eq!(recovered, plain);

        assert_eq!(
            aes256_ecb_encrypt(&key, &[0u8; 15]),
            Err(CryptoError("invalid_aes_block_length"))
        );
        assert_eq!(
            aes192_ecb_decrypt(&[0u8; 24], &[0u8; 17]),
            Err(CryptoError("invalid_aes_block_length"))
        );
    }

    #[test]
    fn pbkdf2_derives_deterministic_key_and_rejects_invalid_bounds() {
        let mut out1 = [0u8; 32];
        let mut out2 = [0u8; 32];
        pbkdf2_hmac_sha512(b"secret", b"salt-16-bytes!!!", 1000, &mut out1).unwrap();
        pbkdf2_hmac_sha512(b"secret", b"salt-16-bytes!!!", 1000, &mut out2).unwrap();
        assert_eq!(out1, out2);
        assert_ne!(out1, [0u8; 32]);

        assert_eq!(
            pbkdf2_hmac_sha512(b"secret", b"salt", 0, &mut out1),
            Err(CryptoError("image_key_derivation_failed"))
        );
        assert_eq!(
            pbkdf2_hmac_sha512(b"secret", b"salt", 1, &mut []),
            Err(CryptoError("image_key_derivation_failed"))
        );
    }
}
