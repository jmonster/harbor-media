//! Ed25519 signatures: BEP 44 mutable items and Polycentric events.

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};

/// Verifies `signature` by `public_key` over `message`.
pub fn verify(public_key: &[u8; 32], message: &[u8], signature: &[u8; 64]) -> bool {
    let Ok(key) = VerifyingKey::from_bytes(public_key) else { return false };
    key.verify_strict(message, &Signature::from_bytes(signature)).is_ok()
}

/// Signs `message` with a 32-byte Ed25519 seed.
pub fn sign(seed: &[u8; 32], message: &[u8]) -> [u8; 64] {
    SigningKey::from_bytes(seed).sign(message).to_bytes()
}

/// The public key of a 32-byte Ed25519 seed.
pub fn public_key(seed: &[u8; 32]) -> [u8; 32] {
    SigningKey::from_bytes(seed).verifying_key().to_bytes()
}

/// The bytes a BEP 44 mutable item's signature covers:
/// `4:salt<len>:<salt>3:seqi<seq>e1:v<bencoded value>` (salt omitted when empty).
pub fn bep44_message(salt: &[u8], seq: i64, value: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(salt.len() + value.len() + 32);
    if !salt.is_empty() {
        out.extend_from_slice(b"4:salt");
        out.extend_from_slice(salt.len().to_string().as_bytes());
        out.push(b':');
        out.extend_from_slice(salt);
    }
    out.extend_from_slice(b"3:seqi");
    out.extend_from_slice(seq.to_string().as_bytes());
    out.extend_from_slice(b"e1:v");
    out.extend_from_slice(value);
    out
}

/// Verifies a BEP 44 mutable item.
pub fn verify_bep44(public_key: &[u8; 32], salt: &[u8], seq: i64, value: &[u8], signature: &[u8; 64]) -> bool {
    verify(public_key, &bep44_message(salt, seq, value), signature)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// BEP 44's test vector 1 (mutable, no salt), then a salted round trip.
    #[test]
    fn bep44_vector() {
        let public: [u8; 32] = hex("77ff84905a91936367c01360803104f92432fcd904a43511876df5cdf3e7e548");
        let signature: [u8; 64] = hex(
            "305ac8aeb6c9c151fa120f120ea2cfb923564e11552d06a5d856091e5e853cff1260d3f39e4999684aa92eb73ffd136e6f4f3ecbfda0ce53a1608ecd7ae21f01",
        );
        assert_eq!(bep44_message(b"", 1, b"12:Hello World!"), b"3:seqi1e1:v12:Hello World!");
        assert!(verify_bep44(&public, b"", 1, b"12:Hello World!", &signature));
        assert!(!verify_bep44(&public, b"", 2, b"12:Hello World!", &signature));
        let seed = [9u8; 32];
        let message = bep44_message(b"harbor-media", 4, b"le");
        assert!(verify_bep44(&public_key(&seed), b"harbor-media", 4, b"le", &sign(&seed, &message)));
    }

    fn hex<const N: usize>(s: &str) -> [u8; N] {
        let mut out = [0u8; N];
        for (i, byte) in out.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap();
        }
        out
    }
}
