//! Hex-encoded double-submit CSRF token helpers.
//!
//! Verification uses AWS-LC's constant-time comparison so an attacker
//! cannot probe per-byte differences via timing.

use aws_lc_rs::constant_time;

pub fn encode(value: &[u8; 32]) -> String {
    hex::encode(value)
}

pub fn decode(encoded: &str) -> Option<[u8; 32]> {
    let bytes = hex::decode(encoded).ok()?;
    bytes.try_into().ok()
}

pub fn verify(encoded: &str, expected: &[u8; 32]) -> bool {
    decode(encoded)
        .map(|got| constant_time::verify_slices_are_equal(&got, expected).is_ok())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verify_accepts_only_the_exact_token() {
        let value = [0xABu8; 32];
        assert!(verify(&encode(&value), &value));
        let mut tampered = value;
        tampered[31] = 0;
        for bad in [
            encode(&tampered),
            "nothex!!".to_owned(),
            hex::encode([0xABu8; 31]),
            hex::encode([0xABu8; 33]),
        ] {
            assert!(!verify(&bad, &value), "{bad}");
        }
    }
}
