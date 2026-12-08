//! Pure-Rust + `ring` cryptographic primitives replacing vendored C Mbed TLS:
//! - PBKDF2-HMAC-SHA512 (`ring::pbkdf2`)
//! - CSPRNG (`ring::rand::SystemRandom`)
//! - Constant-time tag verification (`ring::constant_time`)
//! - FIPS 197 AES-192 / AES-256 block cipher
//! - NIST SP 800-38D AES-256-GCM supporting arbitrary IV lengths (including 16-byte Bilibili v5 IVs)
//! - NIST P-256 (`secp256r1`) key generation & ECDH key agreement

use std::num::NonZeroU32;

use ring::constant_time::verify_slices_are_equal;
use ring::pbkdf2::{PBKDF2_HMAC_SHA512, derive as pbkdf2_derive};
use ring::rand::{SecureRandom, SystemRandom};

use super::{Result, SourceError};

const MAX_AES_BYTES: usize = 16 * 1024 * 1024;
const MAX_PBKDF2_WORK: u32 = 1_000_000;

// ---------------------------------------------------------------------------
// PBKDF2-HMAC-SHA512 (backed by `ring`)
// ---------------------------------------------------------------------------

pub(super) fn pbkdf2_hmac_sha512(
    password: &[u8],
    salt: &[u8],
    iterations: u32,
    out: &mut [u8],
) -> Result<()> {
    let Some(iters) = NonZeroU32::new(iterations).filter(|v| v.get() <= MAX_PBKDF2_WORK) else {
        return Err(SourceError::protocol("image_key_derivation_failed"));
    };
    if out.is_empty() || out.len() > 1024 {
        return Err(SourceError::protocol("image_key_derivation_failed"));
    }
    pbkdf2_derive(PBKDF2_HMAC_SHA512, iters, salt, password, out);
    Ok(())
}

// ---------------------------------------------------------------------------
// FIPS 197 AES-192 / AES-256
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
    // Row 1: shift left 1
    let t = s[1];
    s[1] = s[5];
    s[5] = s[9];
    s[9] = s[13];
    s[13] = t;
    // Row 2: shift left 2
    s.swap(2, 10);
    s.swap(6, 14);
    // Row 3: shift left 3 (= right 1)
    let t = s[15];
    s[15] = s[11];
    s[11] = s[7];
    s[7] = s[3];
    s[3] = t;
}

#[inline]
fn inv_shift_rows(s: &mut [u8; 16]) {
    // Row 1: shift right 1
    let t = s[13];
    s[13] = s[9];
    s[9] = s[5];
    s[5] = s[1];
    s[1] = t;
    // Row 2: shift right 2
    s.swap(2, 10);
    s.swap(6, 14);
    // Row 3: shift right 3 (= left 1)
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

pub(super) fn aes192_ecb_decrypt(key: &[u8; 24], input: &[u8]) -> Result<Vec<u8>> {
    aes_ecb(key, input, true)
}

pub(super) fn aes256_ecb_encrypt(key: &[u8; 32], input: &[u8]) -> Result<Vec<u8>> {
    aes_ecb(key, input, false)
}

pub(super) fn aes256_ecb_decrypt(key: &[u8; 32], input: &[u8]) -> Result<Vec<u8>> {
    aes_ecb(key, input, true)
}

fn aes_ecb(key: &[u8], input: &[u8], decrypt: bool) -> Result<Vec<u8>> {
    if input.len() % 16 != 0 || input.len() > MAX_AES_BYTES {
        return Err(SourceError::protocol("invalid_aes_block_length"));
    }
    let sched =
        AesKeySchedule::expand(key).ok_or_else(|| SourceError::protocol("aes_transform_failed"))?;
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
// NIST SP 800-38D AES-256-GCM (arbitrary IV length, including 16-byte IV)
// ---------------------------------------------------------------------------

/// Multiply two 128-bit elements in GF(2^128) modulo `x^128 + x^7 + x^2 + x + 1`
/// using the NIST SP 800-38D big-endian bit ordering.
fn ghash_mul(x: u128, y: u128) -> u128 {
    let mut z = 0u128;
    let mut v = y;
    for i in 0..128 {
        let bit = (x >> (127 - i)) & 1;
        z ^= v & (0u128.wrapping_sub(bit));
        let lsb = v & 1;
        v >>= 1;
        v ^= (0xE100_0000_0000_0000_0000_0000_0000_0000u128) & (0u128.wrapping_sub(lsb));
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

pub(super) fn aes256_gcm_decrypt(
    key: &[u8; 32],
    iv: &[u8],
    aad: &[u8],
    cipher: &[u8],
    tag: &[u8],
) -> Result<Vec<u8>> {
    if iv.is_empty() || iv.len() > 1024 || tag.len() != 16 || cipher.len() > MAX_AES_BYTES {
        return Err(SourceError::protocol("invalid_image_authentication_input"));
    }
    let sched = AesKeySchedule::expand(key)
        .ok_or_else(|| SourceError::protocol("image_authentication_failed"))?;

    // Hash subkey H = E_K(0^128).
    let mut h_bytes = [0u8; 16];
    sched.encrypt_block(&mut h_bytes);
    let h = u128::from_be_bytes(h_bytes);

    // Pre-counter block J0 (SP 800-38D Section 7.1).
    let j0: [u8; 16] = if iv.len() == 12 {
        let mut blk = [0u8; 16];
        blk[..12].copy_from_slice(iv);
        blk[15] = 1;
        blk
    } else {
        let acc = ghash_update(h, 0, iv);
        let mut len_blk = [0u8; 16];
        len_blk[8..16].copy_from_slice(&((iv.len() as u64) * 8).to_be_bytes());
        let acc = ghash_mul(acc ^ u128::from_be_bytes(len_blk), h);
        acc.to_be_bytes()
    };

    // Compute authentication tag S = GHASH_H(A || 0^v || C || 0^u || [len(A)]_64 || [len(C)]_64).
    let mut s = ghash_update(h, 0, aad);
    s = ghash_update(h, s, cipher);
    let mut len_blk = [0u8; 16];
    len_blk[..8].copy_from_slice(&((aad.len() as u64) * 8).to_be_bytes());
    len_blk[8..16].copy_from_slice(&((cipher.len() as u64) * 8).to_be_bytes());
    s = ghash_mul(s ^ u128::from_be_bytes(len_blk), h);

    let mut mask = j0;
    sched.encrypt_block(&mut mask);
    let expected_tag = (s ^ u128::from_be_bytes(mask)).to_be_bytes();

    // Verify tag in constant time BEFORE returning plaintext.
    if verify_slices_are_equal(&expected_tag, tag).is_err() {
        return Err(SourceError::protocol("image_authentication_failed"));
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
// NIST P-256 (`secp256r1`) key generation & ECDH
// ---------------------------------------------------------------------------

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

/// Base point G = (Gx, Gy) (little-endian u64 limbs).
const P256_GX: [u64; 4] = [
    0xF4A1_3945_D898_C296,
    0x7703_7D81_2DEB_33A0,
    0xF8BC_E6E5_63A4_40F2,
    0x6B17_D1F2_E12C_4247,
];
const P256_GY: [u64; 4] = [
    0xCBB6_4068_37BF_51F5,
    0x2BCE_3357_6B31_5ECE,
    0x8EE7_EB4A_7C0F_9E16,
    0x4FE3_42E2_FE1A_7F9B,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Fe([u64; 4]);

impl Fe {
    const ZERO: Self = Self([0, 0, 0, 0]);
    const ONE: Self = Self([1, 0, 0, 0]);

    fn from_be_bytes(bytes: &[u8; 32]) -> Option<Self> {
        let limbs = [
            u64::from_be_bytes(bytes[24..32].try_into().unwrap()),
            u64::from_be_bytes(bytes[16..24].try_into().unwrap()),
            u64::from_be_bytes(bytes[8..16].try_into().unwrap()),
            u64::from_be_bytes(bytes[0..8].try_into().unwrap()),
        ];
        if cmp_u256(&limbs, &P256_P) < 0 {
            Some(Self(limbs))
        } else {
            None
        }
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

    fn add(self, rhs: Self) -> Self {
        let (sum, carry) = add_u256(&self.0, &rhs.0);
        if carry != 0 || cmp_u256(&sum, &P256_P) >= 0 {
            let (reduced, _) = sub_u256(&sum, &P256_P);
            Self(reduced)
        } else {
            Self(sum)
        }
    }

    fn sub(self, rhs: Self) -> Self {
        let (diff, borrow) = sub_u256(&self.0, &rhs.0);
        if borrow != 0 {
            let (adjusted, _) = add_u256(&diff, &P256_P);
            Self(adjusted)
        } else {
            Self(diff)
        }
    }

    fn double(self) -> Self {
        self.add(self)
    }

    fn mul(self, rhs: Self) -> Self {
        let prod = mul_u256_wide(&self.0, &rhs.0);
        reduce_p256(&prod)
    }

    fn sq(self) -> Self {
        self.mul(self)
    }

    /// Modular inverse via Fermat's Little Theorem: `self^(p - 2) mod p`.
    fn inv(self) -> Self {
        // p - 2 = FFFFFFFF00000001000000000000000000000000FFFFFFFFFFFFFFFFFFFFFFFD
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

fn cmp_u256(a: &[u64; 4], b: &[u64; 4]) -> i32 {
    for i in (0..4).rev() {
        if a[i] < b[i] {
            return -1;
        }
        if a[i] > b[i] {
            return 1;
        }
    }
    0
}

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

/// FIPS 186-4 D.2.3 Solinas reduction modulo p = 2^256 - 2^224 + 2^192 + 2^96 - 1.
fn reduce_p256(prod: &[u64; 8]) -> Fe {
    let mut c = [0i64; 16];
    for i in 0..8 {
        c[2 * i] = (prod[i] & 0xFFFF_FFFF) as i64;
        c[2 * i + 1] = (prod[i] >> 32) as i64;
    }
    // t = s1 + 2*s2 + 2*s3 + s4 + s5 - s6 - s7 - s8 - s9 (all in 32-bit signed limbs).
    let mut acc = [0i64; 9];
    // s1 = (c7, c6, c5, c4, c3, c2, c1, c0)
    // s2 = (c15, c14, c13, c12, c11, 0, 0, 0)
    // s3 = (0, c15, c14, c13, c12, 0, 0, 0)
    // s4 = (c15, c14, 0, 0, 0, c10, c9, c8)
    // s5 = (c8, c13, c15, c14, c13, c11, c10, c9)
    // s6 = (c10, c8, 0, 0, 0, c13, c12, c11)
    // s7 = (c11, c9, 0, 0, c15, c14, c13, c12)
    // s8 = (c12, 0, c10, c9, c8, c15, c14, c13)
    // s9 = (c13, 0, c11, c10, c9, 0, c15, c14)
    acc[0] = c[0] + c[8] + c[9] - c[11] - c[12] - c[13] - c[14];
    acc[1] = c[1] + c[9] + c[10] - c[12] - c[13] - c[14] - c[15];
    acc[2] = c[2] + c[10] + c[11] - c[13] - c[14] - c[15];
    acc[3] = c[3] + 2 * c[11] + 2 * c[12] + c[13] - c[15] - c[8] - c[9];
    acc[4] = c[4] + 2 * c[12] + 2 * c[13] + c[14] - c[9] - c[10];
    acc[5] = c[5] + 2 * c[13] + 2 * c[14] + c[15] - c[10] - c[11];
    acc[6] = c[6] + 2 * c[14] + 2 * c[15] + c[14] + c[13] - c[8] - c[9];
    acc[7] = c[7] + 2 * c[15] + c[15] + c[8] - c[10] - c[11] - c[12] - c[13];

    // Propagate signed carries across 32-bit limbs.
    let mut carry = 0i64;
    for slot in acc.iter_mut().take(8) {
        let v = *slot + carry;
        *slot = v & 0xFFFF_FFFF;
        carry = v >> 32;
    }
    acc[8] = carry;

    // Now value = limbs[0..8] + acc[8] * 2^256, where -6 <= acc[8] <= 6.
    // Reduce `acc[8] * 2^256 ≡ acc[8] * (2^224 - 2^192 - 2^96 + 1) (mod p)`.
    let mut limbs = [
        (acc[0] as u64) | ((acc[1] as u64) << 32),
        (acc[2] as u64) | ((acc[3] as u64) << 32),
        (acc[4] as u64) | ((acc[5] as u64) << 32),
        (acc[6] as u64) | ((acc[7] as u64) << 32),
    ];
    let mut k = acc[8];
    while k > 0 {
        let (next, borrow) = sub_u256(&limbs, &P256_P);
        limbs = next;
        k -= borrow as i64;
    }
    while k < 0 {
        let (next, carry) = add_u256(&limbs, &P256_P);
        limbs = next;
        k += carry as i64;
    }
    while cmp_u256(&limbs, &P256_P) >= 0 {
        let (next, _) = sub_u256(&limbs, &P256_P);
        limbs = next;
    }
    Fe(limbs)
}

#[derive(Clone, Copy)]
struct JacobianPoint {
    x: Fe,
    y: Fe,
    z: Fe,
}

impl JacobianPoint {
    const INFINITY: Self = Self {
        x: Fe::ZERO,
        y: Fe::ONE,
        z: Fe::ZERO,
    };

    fn from_affine(x: Fe, y: Fe) -> Self {
        Self { x, y, z: Fe::ONE }
    }

    fn is_infinity(self) -> bool {
        self.z.is_zero()
    }

    /// Jacobian point doubling for `a = -3` (EFD `dbl-2001-b`).
    fn double(self) -> Self {
        if self.is_infinity() || self.y.is_zero() {
            return Self::INFINITY;
        }
        let delta = self.z.sq();
        let gamma = self.y.sq();
        let beta = self.x.mul(gamma);
        let alpha = self.x.sub(delta).mul(self.x.add(delta));
        let alpha = alpha.add(alpha.double()); // 3 * (X - Z^2) * (X + Z^2)
        let x3 = alpha.sq().sub(beta.double().double().double()); // alpha^2 - 8*beta
        let z3 = self.y.add(self.z).sq().sub(gamma).sub(delta);
        let y3 = alpha
            .mul(beta.double().double().sub(x3))
            .sub(gamma.sq().double().double().double());
        Self {
            x: x3,
            y: y3,
            z: z3,
        }
    }

    /// Jacobian point addition (`add-2007-bl`).
    fn add(self, other: Self) -> Self {
        if self.is_infinity() {
            return other;
        }
        if other.is_infinity() {
            return self;
        }
        let z1z1 = self.z.sq();
        let z2z2 = other.z.sq();
        let u1 = self.x.mul(z2z2);
        let u2 = other.x.mul(z1z1);
        let s1 = self.y.mul(other.z).mul(z2z2);
        let s2 = other.y.mul(self.z).mul(z1z1);
        if u1 == u2 {
            if s1 == s2 {
                return self.double();
            } else {
                return Self::INFINITY;
            }
        }
        let h = u2.sub(u1);
        let i = h.double().sq();
        let j = h.mul(i);
        let r = s2.sub(s1).double();
        let v = u1.mul(i);
        let x3 = r.sq().sub(j).sub(v.double());
        let y3 = r.mul(v.sub(x3)).sub(s1.mul(j).double());
        let z3 = self.z.add(other.z).sq().sub(z1z1).sub(z2z2).mul(h);
        Self {
            x: x3,
            y: y3,
            z: z3,
        }
    }

    fn to_affine(self) -> Option<(Fe, Fe)> {
        if self.is_infinity() {
            return None;
        }
        let z_inv = self.z.inv();
        let z_inv2 = z_inv.sq();
        let z_inv3 = z_inv2.mul(z_inv);
        Some((self.x.mul(z_inv2), self.y.mul(z_inv3)))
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
    nonzero && cmp_u256(&limbs, &P256_N) < 0
}

fn scalar_mul(point: JacobianPoint, scalar_be: &[u8; 32]) -> JacobianPoint {
    let mut acc = JacobianPoint::INFINITY;
    for &byte in scalar_be {
        for shift in (0..8).rev() {
            acc = acc.double();
            if ((byte >> shift) & 1) != 0 {
                acc = acc.add(point);
            }
        }
    }
    acc
}

fn is_on_p256_curve(x: Fe, y: Fe) -> bool {
    // Check y^2 == x^3 - 3x + b (mod p).
    let lhs = y.sq();
    let x3 = x.sq().mul(x);
    let three_x = x.add(x.double());
    let rhs = x3.sub(three_x).add(Fe(P256_B));
    lhs == rhs
}

pub(super) fn p256_generate_keypair() -> Result<([u8; 32], [u8; 65])> {
    let rng = SystemRandom::new();
    let mut scalar = [0u8; 32];
    for _ in 0..64 {
        rng.fill(&mut scalar)
            .map_err(|_| SourceError::capability("image_key_generation_failed"))?;
        if !scalar_valid(&scalar) {
            continue;
        }
        let base = JacobianPoint::from_affine(Fe(P256_GX), Fe(P256_GY));
        let Some((px, py)) = scalar_mul(base, &scalar).to_affine() else {
            continue;
        };
        let mut public = [0u8; 65];
        public[0] = 0x04;
        public[1..33].copy_from_slice(&px.to_be_bytes());
        public[33..65].copy_from_slice(&py.to_be_bytes());
        return Ok((scalar, public));
    }
    for b in &mut scalar {
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    Err(SourceError::capability("image_key_generation_failed"))
}

pub(super) fn p256_ecdh(private: &[u8; 32], peer_public: &[u8; 65]) -> Result<[u8; 32]> {
    if !scalar_valid(private) || peer_public[0] != 0x04 {
        return Err(SourceError::protocol("image_key_agreement_failed"));
    }
    let px_bytes: [u8; 32] = peer_public[1..33]
        .try_into()
        .map_err(|_| SourceError::protocol("image_key_agreement_failed"))?;
    let py_bytes: [u8; 32] = peer_public[33..65]
        .try_into()
        .map_err(|_| SourceError::protocol("image_key_agreement_failed"))?;
    let Some(px) = Fe::from_be_bytes(&px_bytes) else {
        return Err(SourceError::protocol("image_key_agreement_failed"));
    };
    let Some(py) = Fe::from_be_bytes(&py_bytes) else {
        return Err(SourceError::protocol("image_key_agreement_failed"));
    };
    if !is_on_p256_curve(px, py) {
        return Err(SourceError::protocol("image_key_agreement_failed"));
    }
    let shared = scalar_mul(JacobianPoint::from_affine(px, py), private);
    let Some((sx, _)) = shared.to_affine() else {
        return Err(SourceError::protocol("image_key_agreement_failed"));
    };
    Ok(sx.to_be_bytes())
}
