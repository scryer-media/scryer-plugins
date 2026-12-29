//! The text encodings a delivery needs beside JSON.

const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const HEX: &[u8; 16] = b"0123456789ABCDEF";

/// `bytes` in base64: the standard alphabet, padded.
pub fn base64(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let byte = |index: usize| u32::from(chunk.get(index).copied().unwrap_or(0));
        let group = byte(0) << 16 | byte(1) << 8 | byte(2);
        for position in 0..4 {
            if position > chunk.len() {
                out.push('=');
            } else {
                let sextet = group >> (18 - 6 * position) & 0x3f;
                out.push(char::from(BASE64[sextet as usize]));
            }
        }
    }
    out
}

/// The bytes `text` holds in base64: the standard alphabet, with its padding
/// or without any. `None` for anything else, set bits after the last byte
/// included.
pub fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let digits = text.trim_end_matches('=');
    let padding = text.len() - digits.len();
    if padding > 2 || (padding > 0 && !text.len().is_multiple_of(4)) || digits.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(digits.len() / 4 * 3 + 2);
    let mut pending = 0_u32;
    let mut bits = 0;
    for digit in digits.bytes() {
        let sextet = BASE64.iter().position(|known| *known == digit)?;
        pending = pending << 6 | sextet as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((pending >> bits) as u8);
            pending &= (1 << bits) - 1;
        }
    }
    (pending == 0).then_some(out)
}

/// `text` as one name or value of an `application/x-www-form-urlencoded` body.
pub fn form_component(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        match byte {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'*' | b'-' | b'.' | b'_' => {
                out.push(char::from(byte));
            }
            b' ' => out.push('+'),
            _ => {
                out.push('%');
                out.push(char::from(HEX[usize::from(byte >> 4)]));
                out.push(char::from(HEX[usize::from(byte & 0x0f)]));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_the_published_vectors() {
        for (plain, encoded) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64(plain.as_bytes()), encoded);
        }
        assert_eq!(base64(&[0xfb, 0xff, 0xfe]), "+//+");
    }

    #[test]
    fn base64_is_decoded_with_or_without_padding_and_nothing_else_is() {
        for plain in ["", "f", "fo", "foo", "foob", "fooba", "foobar"] {
            let encoded = base64(plain.as_bytes());
            assert_eq!(base64_decode(&encoded).as_deref(), Some(plain.as_bytes()));
            assert_eq!(
                base64_decode(encoded.trim_end_matches('=')).as_deref(),
                Some(plain.as_bytes())
            );
        }
        let every_byte: Vec<u8> = (0..=255).collect();
        assert_eq!(base64_decode(&base64(&every_byte)), Some(every_byte));
        for text in [
            "Z", "Zg=", "Zg===", "Zm9v====", "Zm8==", "=", "Zm9vZ", "Zm 9v", "Zm9-", "Zm9_",
            "Zg==Zg==", "Zh==", "Zm9", "Zm9vé",
        ] {
            assert_eq!(base64_decode(text), None, "{text}");
        }
    }

    #[test]
    fn form_components_escape_everything_with_a_meaning() {
        assert_eq!(
            form_component("a b&c=d+e%é\n~*-._"),
            "a+b%26c%3Dd%2Be%25%C3%A9%0A%7E*-._"
        );
    }
}
