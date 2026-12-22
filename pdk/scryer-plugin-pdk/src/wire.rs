//! JSON that crosses between Scryer and a plugin.
//!
//! Every entry path decodes and encodes through these functions, and they go
//! through the one codec, [`scryer_plugin_json`]: typed, one pass, bounded,
//! with errors that never repeat the payload.
//!
//! Payloads are decoded through the codec's [`legacy`] path. They are SDK
//! types, some of which hold a `serde_json::Value`, and every plugin compiles
//! the decoder of every command. The default path would compile a second
//! decoder beside that one, which more than doubles some plugins.

use scryer_plugin_json::{JsonError, Limits, MAX_DEPTH, legacy};
use serde::Serialize;
use serde::de::DeserializeOwned;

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
    scryer_plugin_json::to_vec(value)
}

pub(crate) fn encode_text<T: Serialize + ?Sized>(value: &T) -> Result<String, JsonError> {
    scryer_plugin_json::to_string(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use scryer_plugin_json::JsonErrorKind;

    #[test]
    fn a_payload_larger_than_the_codecs_default_is_read() {
        let content = Limits::DEFAULT.max_bytes + 1;
        let mut encoded = Vec::with_capacity(content + 2);
        encoded.push(b'"');
        encoded.resize(content + 1, b'A');
        encoded.push(b'"');
        assert_eq!(decode::<String>(encoded).unwrap().len(), content);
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
