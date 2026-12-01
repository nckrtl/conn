//! Base64 (RFC 4648): standard with padding, as in `data:` URLs and image blocks, and base64url
//! without padding, as in signed URL tokens.

use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD, URL_SAFE, URL_SAFE_NO_PAD},
};

/// Standard base64 with `=` padding.
pub fn encode(bytes: &[u8]) -> String {
    STANDARD.encode(bytes)
}

/// Base64url without padding.
pub fn url_encode(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

/// Standard base64 with padding; `None` when the length is not a multiple of 4 or a character
/// is outside the alphabet.
pub fn decode(text: &str) -> Option<Vec<u8>> {
    STANDARD.decode(text).ok()
}

/// Base64url, with or without padding; `None` for a character outside the alphabet or an
/// impossible length.
pub fn url_decode(text: &str) -> Option<Vec<u8>> {
    URL_SAFE_NO_PAD
        .decode(text)
        .or_else(|_| URL_SAFE.decode(text))
        .ok()
}

#[cfg(test)]
mod tests {
    use super::{decode, encode, url_decode, url_encode};

    #[test]
    fn standard_matches_rfc_4648() {
        for (plain, coded) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(encode(plain.as_bytes()), coded, "encode {plain:?}");
            assert_eq!(
                decode(coded),
                Some(plain.as_bytes().to_vec()),
                "decode {coded:?}"
            );
        }
        assert_eq!(encode(&[0xfb, 0xff]), "+/8=");
        assert_eq!(decode("aGk="), Some(b"hi".to_vec()));
        assert_eq!(decode("aGk"), None, "unpadded");
        assert_eq!(decode("a-k="), None, "url-safe symbol");
    }

    #[test]
    fn url_safe_round_trips_without_padding() {
        for len in 0..10u8 {
            let bytes: Vec<u8> = (0..len)
                .map(|i| i.wrapping_mul(37).wrapping_add(250))
                .collect();
            let coded = url_encode(&bytes);
            assert!(!coded.contains('='), "no padding in {coded}");
            assert_eq!(url_decode(&coded), Some(bytes));
        }
        assert_eq!(url_encode(&[0xfb, 0xff]), "-_8");
        assert_eq!(
            url_decode("-_8="),
            Some(vec![0xfb, 0xff]),
            "padding is accepted"
        );
        assert_eq!(url_decode("+/8"), None, "standard symbols");
        assert_eq!(url_decode("a"), None, "impossible length");
    }
}
