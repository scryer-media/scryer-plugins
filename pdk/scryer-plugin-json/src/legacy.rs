//! `serde_json` decoding, for the documented exceptions only.
//!
//! Everything else uses the `sonic-rs` functions in the crate root. Use this
//! path only:
//!
//! 1. **Bytes that are not valid UTF-8.** [`crate::from_slice`] sends them
//!    here itself: `serde_json` checks only the strings it decodes, so a
//!    stray byte in a skipped field decodes as it did before.
//! 2. **An API that requires `serde_json` itself**, for example the SDK's
//!    types that hold a `serde_json::Value`, or a value the host compares
//!    byte for byte.
//!
//! Mark each call site with the reason on the same line.
//!
//! Same signatures, limits and error type as the crate root. Differences:
//! invalid UTF-8 inside a decoded string is reported as
//! [`JsonErrorKind::Syntax`](crate::JsonErrorKind::Syntax), and a document
//! nested past 127 levels is refused by `serde_json` itself, reported as
//! [`JsonErrorKind::Syntax`](crate::JsonErrorKind::Syntax).

use serde::Deserialize;

use crate::depth::{Depth, Guarded};
use crate::{JsonError, Limits, check_size, depth_limit};

/// Decode `T` from JSON bytes with `serde_json` and [`Limits::DEFAULT`].
pub fn from_slice<'a, T: Deserialize<'a>>(bytes: &'a [u8]) -> Result<T, JsonError> {
    from_slice_bounded(bytes, Limits::DEFAULT)
}

/// Decode `T` from JSON text with `serde_json` and [`Limits::DEFAULT`].
pub fn from_str<'a, T: Deserialize<'a>>(text: &'a str) -> Result<T, JsonError> {
    from_str_bounded(text, Limits::DEFAULT)
}

/// Decode `T` from JSON bytes with `serde_json` within `limits`.
pub fn from_slice_bounded<'a, T: Deserialize<'a>>(
    bytes: &'a [u8],
    limits: Limits,
) -> Result<T, JsonError> {
    check_size(bytes.len(), limits)?;
    decode(serde_json::Deserializer::from_slice(bytes), limits)
}

/// Decode `T` from JSON text with `serde_json` within `limits`.
pub fn from_str_bounded<'a, T: Deserialize<'a>>(
    text: &'a str,
    limits: Limits,
) -> Result<T, JsonError> {
    check_size(text.len(), limits)?;
    decode(serde_json::Deserializer::from_str(text), limits)
}

fn decode<'a, R: serde_json::de::Read<'a>, T: Deserialize<'a>>(
    mut de: serde_json::Deserializer<R>,
    limits: Limits,
) -> Result<T, JsonError> {
    let depth = Depth::new(depth_limit(limits));
    let value = match T::deserialize(Guarded::new(&mut de, &depth)) {
        Ok(value) => value,
        Err(error) if depth.exceeded() => {
            let line = (error.line() != 0).then_some(error.line());
            let column = line.and((error.column() != 0).then_some(error.column()));
            return Err(JsonError::too_deep(depth.limit(), line, column));
        }
        Err(error) => return Err(JsonError::from_serde_json(error)),
    };
    de.end().map_err(JsonError::from_serde_json)?;
    Ok(value)
}
