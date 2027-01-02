//! Authentication helpers for the tunnel handshake.
//!
//! v2 replaces the plaintext `HELLO.token` with an HMAC-SHA256 challenge:
//!
//! ```text
//! msg = "pierce-auth-v2\n{client_id}\n{role}\n{nonce}"
//! mac = hex(HMAC-SHA256(key = token_utf8, msg))
//! ```
//!
//! v1 (plaintext token) is still accepted when the server allows it; both the
//! token comparison and the MAC comparison are constant time.

use subtle::ConstantTimeEq;

pub const AUTH_HMAC_SHA256: &str = "hmac-sha256";
pub const AUTH_V2_PREFIX: &str = "pierce-auth-v2";

/// The exact message signed by the client.
pub fn hmac_message(client_id: &str, role: &str, nonce: &str) -> String {
    format!("{AUTH_V2_PREFIX}\n{client_id}\n{role}\n{nonce}")
}

fn hmac_key(token: &str) -> ring::hmac::Key {
    ring::hmac::Key::new(ring::hmac::HMAC_SHA256, token.as_bytes())
}

/// Lowercase hex HMAC-SHA256 of `message`, keyed by the UTF-8 token.
pub fn hmac_sha256_hex(token: &str, message: &str) -> String {
    let tag = ring::hmac::sign(&hmac_key(token), message.as_bytes());
    hex(tag.as_ref())
}

/// Fresh 32-hex connection nonce from the system CSPRNG.
pub fn new_nonce() -> String {
    use ring::rand::SecureRandom;
    let mut bytes = [0u8; 16];
    ring::rand::SystemRandom::new()
        .fill(&mut bytes)
        .expect("system RNG must be available for auth nonces");
    hex(&bytes)
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// Constant-time verification of a hex MAC against a freshly signed message.
pub fn verify_hmac_hex(token: &str, message: &str, mac_hex: &str) -> bool {
    let Some(provided) = decode_hex(mac_hex) else {
        return false;
    };
    if provided.len() != 32 {
        return false;
    }
    let tag = ring::hmac::sign(&hmac_key(token), message.as_bytes());
    tag.as_ref().ct_eq(provided.as_slice()).into()
}

/// Constant-time string equality (different lengths compare unequal).
pub fn ct_eq_str(a: &str, b: &str) -> bool {
    a.as_bytes().ct_eq(b.as_bytes()).into()
}

/// v1 plaintext-token check, gated by `ServerConfig.allow_plain_token`.
pub fn verify_plain_token(allow_plain_token: bool, stored: &str, provided: &str) -> bool {
    allow_plain_token && ct_eq_str(stored, provided)
}

fn decode_hex(s: &str) -> Option<Vec<u8>> {
    let bytes = s.as_bytes();
    if bytes.len() % 2 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        let hi = (pair[0] as char).to_digit(16)?;
        let lo = (pair[1] as char).to_digit(16)?;
        out.push(((hi << 4) | lo) as u8);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_layout_is_exact() {
        assert_eq!(
            hmac_message("home", "control", "0011aabb"),
            "pierce-auth-v2\nhome\ncontrol\n0011aabb"
        );
        assert_eq!(hmac_message("a", "work", "n"), "pierce-auth-v2\na\nwork\nn");
    }

    #[test]
    fn hmac_matches_rfc4231_case_2() {
        // key="Jefe", data="what do ya want for nothing?"
        assert_eq!(
            hmac_sha256_hex("Jefe", "what do ya want for nothing?"),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn verifies_correct_mac_and_rejects_wrong_token_or_nonce() {
        let msg = hmac_message("home", "control", "deadbeef");
        let mac = hmac_sha256_hex("s3cret", &msg);
        assert!(verify_hmac_hex("s3cret", &msg, &mac));
        assert!(!verify_hmac_hex("other", &msg, &mac));
        assert!(!verify_hmac_hex(
            "s3cret",
            &hmac_message("home", "control", "cafebabe"),
            &mac
        ));
        assert!(!verify_hmac_hex(
            "s3cret",
            &hmac_message("home", "work", "deadbeef"),
            &mac
        ));
        assert!(!verify_hmac_hex("s3cret", &msg, "zz"));
        assert!(!verify_hmac_hex("s3cret", &msg, "00"));
    }

    #[test]
    fn replayed_mac_does_not_verify_against_a_new_nonce() {
        let nonce = "11112222333344445555666677778888";
        let next = "9999aaaabbbbccccddddeeeeffff0000";
        let mac = hmac_sha256_hex("tok", &hmac_message("home", "work", nonce));
        assert!(verify_hmac_hex(
            "tok",
            &hmac_message("home", "work", nonce),
            &mac
        ));
        // A replayed MAC is bound to its nonce; a fresh challenge rejects it.
        assert!(!verify_hmac_hex(
            "tok",
            &hmac_message("home", "work", next),
            &mac
        ));
    }

    #[test]
    fn token_comparison_is_constant_time_equivalent() {
        assert!(ct_eq_str("abc", "abc"));
        assert!(!ct_eq_str("abc", "abd"));
        assert!(!ct_eq_str("abc", "abcd"));
        assert!(!ct_eq_str("abc", ""));
        assert!(ct_eq_str("", ""));
    }

    #[test]
    fn plain_token_switch_rejects_a_correct_token_when_disabled() {
        assert!(verify_plain_token(true, "tok", "tok"));
        assert!(!verify_plain_token(true, "tok", "nope"));
        assert!(!verify_plain_token(false, "tok", "tok"));
    }

    #[test]
    fn nonces_are_32_hex_and_fresh() {
        let a = new_nonce();
        let b = new_nonce();
        assert_eq!(a.len(), 32);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }
}
