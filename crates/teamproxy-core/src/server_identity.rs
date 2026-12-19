//! Challenge-response proof that a local server holds the config's `proxy.apiKey` before a client
//! sends that key to it (#126/#127).
//!
//! The client sends a fresh random nonce to the unauthenticated loopback-only
//! `GET /teamproxy/identity?nonce=<hex>`; the server answers `{lifecycleId, proof}` with
//! `proof = HMAC-SHA256(proxy.apiKey, "teamproxy-identity-v1\n" + nonce + "\n" + lifecycleId +
//! "\n" + port)`. The key never travels, and a new nonce per check makes a recorded answer
//! useless. Binding the port stops a squatter on one port from relaying the challenge to the real
//! server on another.

use rand::RngCore;
use subtle::ConstantTimeEq;

use crate::byok::hmac_sha256;

/// Unauthenticated loopback-only control path answering the challenge.
pub const IDENTITY_PATH: &str = "/teamproxy/identity";

/// `.server.json` `identityProof` value of a server that answers [`IDENTITY_PATH`].
pub const IDENTITY_PROOF_VERSION: u8 = 1;

const DOMAIN: &str = "teamproxy-identity-v1";
const NONCE_BYTES: usize = 32;
/// Accepted nonce length range in hex characters (16..=64 random bytes).
const NONCE_HEX_MIN: usize = 32;
const NONCE_HEX_MAX: usize = 128;

/// A fresh random challenge (64 lowercase hex characters).
pub fn new_identity_nonce() -> String {
    let mut bytes = [0u8; NONCE_BYTES];
    rand::rng().fill_bytes(&mut bytes);
    hex::encode(bytes)
}

/// A nonce the server accepts: 32..=128 ASCII hex characters.
pub fn is_valid_identity_nonce(nonce: &str) -> bool {
    (NONCE_HEX_MIN..=NONCE_HEX_MAX).contains(&nonce.len())
        && nonce.bytes().all(|b| b.is_ascii_hexdigit())
}

fn proof_bytes(api_key: &str, nonce: &str, lifecycle_id: &str, port: u16) -> [u8; 32] {
    let msg = format!("{DOMAIN}\n{nonce}\n{lifecycle_id}\n{port}");
    hmac_sha256(api_key.as_bytes(), msg.as_bytes())
}

/// The server's answer to `nonce` (lowercase hex HMAC-SHA256).
pub fn identity_proof(api_key: &str, nonce: &str, lifecycle_id: &str, port: u16) -> String {
    hex::encode(proof_bytes(api_key, nonce, lifecycle_id, port))
}

/// Constant-time comparison of an expected proof with a presented hex proof. A presented value
/// that is not 32 bytes of hex never matches.
pub fn identity_proof_ct_eq(expected: &[u8; 32], given_hex: &str) -> subtle::Choice {
    let mut given = [0u8; 32];
    let decoded = given_hex.len() == 64 && hex::decode_to_slice(given_hex, &mut given).is_ok();
    expected.ct_eq(&given) & subtle::Choice::from(u8::from(decoded))
}

/// Whether `proof` proves possession of `api_key` for this challenge. An empty key proves
/// nothing (anyone could compute it), so it never verifies.
pub fn verify_identity_proof(
    api_key: &str,
    nonce: &str,
    lifecycle_id: &str,
    port: u16,
    proof: &str,
) -> bool {
    if api_key.is_empty() {
        return false;
    }
    bool::from(identity_proof_ct_eq(
        &proof_bytes(api_key, nonce, lifecycle_id, port),
        proof,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_proof_roundtrip_and_rejects_wrong_key_nonce_or_lifecycle() {
        let nonce = new_identity_nonce();
        assert!(is_valid_identity_nonce(&nonce));
        assert_ne!(nonce, new_identity_nonce(), "every challenge is fresh");
        let proof = identity_proof("k-1", &nonce, "life-1", 3456);
        assert_eq!(proof.len(), 64);
        assert!(verify_identity_proof("k-1", &nonce, "life-1", 3456, &proof));
        assert!(
            !verify_identity_proof("k-2", &nonce, "life-1", 3456, &proof),
            "wrong key"
        );
        assert!(
            !verify_identity_proof("k-1", &new_identity_nonce(), "life-1", 3456, &proof),
            "wrong nonce"
        );
        assert!(
            !verify_identity_proof("k-1", &nonce, "life-2", 3456, &proof),
            "wrong lifecycle"
        );
        assert!(
            !verify_identity_proof("k-1", &nonce, "life-1", 3457, &proof),
            "wrong port"
        );
        assert!(!verify_identity_proof(
            "",
            &nonce,
            "life-1",
            3456,
            &identity_proof("", &nonce, "life-1", 3456)
        ));
        assert!(verify_identity_proof(
            "k-1",
            &nonce,
            "life-1",
            3456,
            &proof.to_uppercase()
        ));
        // The domain prefix is part of the message (a bare HMAC of the nonce is not a proof).
        let bare = hex::encode(hmac_sha256(b"k-1", nonce.as_bytes()));
        assert!(!verify_identity_proof("k-1", &nonce, "life-1", 3456, &bare));
        for bad in [
            "",
            "abc",
            "zz",
            &"0".repeat(31),
            &"g".repeat(64),
            &"a".repeat(129),
        ] {
            assert!(!is_valid_identity_nonce(bad), "{bad}");
        }
    }

    #[test]
    fn identity_proof_comparison_is_constant_time_api() {
        let expected = proof_bytes("k", "00".repeat(16).as_str(), "l", 1);
        let good = hex::encode(expected);
        // The comparison returns `subtle::Choice`, never an early-exit `bool`.
        let c: subtle::Choice = identity_proof_ct_eq(&expected, &good);
        assert!(bool::from(c));
        let mut flipped = expected;
        flipped[31] ^= 1;
        assert!(!bool::from(identity_proof_ct_eq(
            &expected,
            &hex::encode(flipped)
        )));
        for bad in [
            "",
            &good[..62],
            &format!("{good}00"),
            &"x".repeat(64),
            &"0".repeat(64),
        ] {
            assert!(!bool::from(identity_proof_ct_eq(&expected, bad)), "{bad}");
        }
    }
}
