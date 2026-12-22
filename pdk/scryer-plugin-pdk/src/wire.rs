//! JSON that crosses between Scryer and a plugin.
//!
//! Every entry path decodes and encodes through these functions, and they go
//! through the one codec, [`crate::json`]: typed, one pass, bounded,
//! with errors that never repeat the payload.
//!
//! Payloads use the codec's [`legacy`] path. They are SDK types, some of which
//! hold a `serde_json::Value`, and every plugin links the code for every
//! command. The default path costs more code per type, and compiles its
//! fallback decoder beside its own.

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::json::{JsonError, Limits, MAX_DEPTH, legacy};

/// Bounds on a payload Scryer hands a plugin, or one half of a plugin hands
/// the other.
///
/// Larger than the codec's default because an NZB or torrent travels inside an
/// add request as base64, a third larger than the file. A ceiling, not a
/// reservation: the bytes are already in the guest when this is checked.
const PAYLOAD_LIMITS: Limits = Limits {
    max_bytes: 512 * 1024 * 1024,
    max_depth: MAX_DEPTH,
};

/// Decode a payload and release its bytes, so that a handler does not run
/// with the encoded request still held.
pub(crate) fn decode<T: DeserializeOwned>(encoded: Vec<u8>) -> Result<T, JsonError> {
    legacy::from_slice_bounded(&encoded, PAYLOAD_LIMITS) // SDK types
}

/// [`decode`] for a payload that is already text.
pub(crate) fn decode_text<T: DeserializeOwned>(encoded: String) -> Result<T, JsonError> {
    legacy::from_str_bounded(&encoded, PAYLOAD_LIMITS) // SDK types
}

pub(crate) fn encode<T: Serialize + ?Sized>(value: &T) -> Result<Vec<u8>, JsonError> {
    legacy::to_vec(value) // SDK types
}

pub(crate) fn encode_text<T: Serialize + ?Sized>(value: &T) -> Result<String, JsonError> {
    legacy::to_string(value) // SDK types
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json::JsonErrorKind;

    #[test]
    fn a_payload_larger_than_the_codecs_default_is_read() {
        let content = Limits::DEFAULT.max_bytes + 1;
        let mut encoded = Vec::with_capacity(content + 2);
        encoded.push(b'"');
        encoded.resize(content + 1, b'A');
        encoded.push(b'"');
        assert_eq!(decode::<String>(encoded).unwrap().len(), content);
    }

    /// The codec's two encoders write the same bytes, the ones hosts read.
    #[test]
    fn numbers_and_text_keep_their_bytes() {
        let floats = [
            0.1,
            3.0,
            -0.0,
            1.5e300,
            1e-7,
            2.5e-5,
            1e15,
            1e16,
            1e21,
            f64::NAN,
        ];
        let written = "[0.1,3.0,-0.0,1.5e+300,1e-7,0.000025,1000000000000000.0,1e+16,1e+21,null]";
        assert_eq!(encode_text(&floats).unwrap(), written);
        assert_eq!(crate::json::to_string(&floats).unwrap(), written);

        let text = "a\"b\\c\n\t\u{1}\u{7f}\u{2028}\u{e9}/<>&\r\u{8}\u{c}";
        let written = "\"a\\\"b\\\\c\\n\\t\\u0001\u{7f}\u{2028}\u{e9}/<>&\\r\\b\\f\"";
        assert_eq!(encode(text).unwrap(), written.as_bytes());
        assert_eq!(crate::json::to_vec(text).unwrap(), written.as_bytes());
    }

    #[test]
    fn nesting_is_bounded() {
        let nested = |levels: usize| format!("{}{}", "[".repeat(levels), "]".repeat(levels));
        assert!(decode_text::<serde_json::Value>(nested(127)).is_ok());
        assert_eq!(
            decode_text::<serde_json::Value>(nested(128))
                .unwrap_err()
                .kind(),
            JsonErrorKind::Syntax
        );
    }
}
