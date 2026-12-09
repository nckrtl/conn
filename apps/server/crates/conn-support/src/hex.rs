//! Lowercase hex.

/// `bytes` as lowercase hex, two digits per byte.
pub fn hex(bytes: &[u8]) -> String {
    hex::encode(bytes)
}

/// `bytes` random bytes from the OS random source as lowercase hex.
///
/// # Panics
///
/// When the OS random source fails, which leaves no safe way to make tokens or ids.
pub fn random_hex(bytes: usize) -> String {
    let mut raw = vec![0u8; bytes];
    if !raw.is_empty() {
        getrandom::fill(&mut raw).expect("the OS random source is available");
    }
    hex(&raw)
}

#[cfg(test)]
mod tests {
    use super::{hex, random_hex};

    #[test]
    fn lowercase_two_digits_per_byte() {
        assert_eq!(hex(&[]), "");
        assert_eq!(hex(&[0, 1, 0x0f, 0x10, 0xab, 0xff]), "00010f10abff");
        let all: Vec<u8> = (0..=255).collect();
        let want: String = all.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex(&all), want, "the same as format!(\"{{b:02x}}\")");
    }

    #[test]
    fn random_hex_has_expected_length_and_charset() {
        assert_eq!(random_hex(0), "", "zero bytes gives empty hex");
        let token = random_hex(16);
        assert_eq!(token.len(), 32, "16 random bytes = 32 hex chars");
        assert!(
            token
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "lowercase hex only: {token}"
        );
        assert_ne!(token, random_hex(16), "random values should differ");
    }
}
