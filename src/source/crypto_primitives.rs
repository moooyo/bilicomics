//! Thin `SourceError` adapter delegating cryptographic primitives to the
//! internal `bili-crypto` crate compiled at `opt-level = 3`.

use bili_crypto::CryptoError;

use super::{Result, SourceError};

#[inline]
fn map_protocol(err: CryptoError) -> SourceError {
    SourceError::protocol(err.code())
}

#[inline]
fn map_capability(err: CryptoError) -> SourceError {
    SourceError::capability(err.code())
}

pub(super) fn pbkdf2_hmac_sha512(
    password: &[u8],
    salt: &[u8],
    iterations: u32,
    out: &mut [u8],
) -> Result<()> {
    bili_crypto::pbkdf2_hmac_sha512(password, salt, iterations, out).map_err(map_protocol)
}

pub(super) fn aes192_ecb_decrypt(key: &[u8; 24], input: &[u8]) -> Result<Vec<u8>> {
    bili_crypto::aes192_ecb_decrypt(key, input).map_err(map_protocol)
}

pub(super) fn aes256_ecb_encrypt(key: &[u8; 32], input: &[u8]) -> Result<Vec<u8>> {
    bili_crypto::aes256_ecb_encrypt(key, input).map_err(map_protocol)
}

pub(super) fn aes256_ecb_decrypt(key: &[u8; 32], input: &[u8]) -> Result<Vec<u8>> {
    bili_crypto::aes256_ecb_decrypt(key, input).map_err(map_protocol)
}

pub(super) fn aes256_gcm_decrypt(
    key: &[u8; 32],
    iv: &[u8],
    aad: &[u8],
    cipher: &[u8],
    tag: &[u8],
) -> Result<Vec<u8>> {
    bili_crypto::aes256_gcm_decrypt(key, iv, aad, cipher, tag).map_err(map_protocol)
}

pub(super) fn p256_generate_keypair() -> Result<([u8; 32], [u8; 65])> {
    bili_crypto::p256_generate_keypair().map_err(map_capability)
}

#[allow(dead_code)]
pub(super) fn p256_ephemeral_ecdh(peer_public: &[u8; 65]) -> Result<([u8; 65], [u8; 32])> {
    bili_crypto::p256_ephemeral_ecdh(peer_public).map_err(|err| {
        if err.code() == "image_key_generation_failed" {
            SourceError::capability(err.code())
        } else {
            SourceError::protocol(err.code())
        }
    })
}

pub(super) fn p256_ecdh(private: &[u8; 32], peer_public: &[u8; 65]) -> Result<[u8; 32]> {
    bili_crypto::p256_ecdh(private, peer_public).map_err(map_protocol)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::ErrorKind;

    #[test]
    fn wrapper_maps_bili_crypto_errors_and_roundtrips_p256_ecdh() {
        let (priv_key, pub_key) = p256_generate_keypair().expect("P-256 keypair");
        let (peer_pub, peer_shared) = p256_ephemeral_ecdh(&pub_key).expect("ephemeral ECDH");
        let shared = p256_ecdh(&priv_key, &peer_pub).expect("constant-time ECDH");
        assert_eq!(shared, peer_shared);

        let err = aes256_ecb_decrypt(&[0u8; 32], &[0u8; 3]).unwrap_err();
        assert_eq!(err.kind, ErrorKind::Protocol);
        assert_eq!(err.code, "invalid_aes_block_length");
    }
}
