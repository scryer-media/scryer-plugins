//! JSON for Scryer plugins through `sonic-rs`: typed, one pass, borrowing,
//! bounded. Mirrors the host's codec so plugins and host decode alike.
//!
//! Decode straight into the type the plugin uses. `T` may borrow (`&'a str`,
//! `Cow<'a, str>` with `#[serde(borrow)]`) from the input; borrow whenever the
//! result does not outlive the body. An answer that has the shape the plugin
//! wants is decoded once: never decode it into a `Value` to read a few fields,
//! never `from_value`. A long list whose elements are used one after the other
//! is read through [`lazy`], which holds one element at a time.
//!
//! An answer that fails that decode may be read again to say why: for its own
//! status or error member, or the way it was read before when that accepts
//! more ([`from_slice_last_wins`], and members of a [`loose_object!`] whose
//! refused value is replaced further on). Such a second read happens only on
//! the failure path.
//!
//! Every decode applies [`Limits`]: the input size is checked before parsing,
//! and nesting depth is bounded during the same pass. [`from_slice`] and
//! [`from_str`] apply [`Limits::DEFAULT`].
//!
//! Input order:
//! 1. size against [`Limits::max_bytes`];
//! 2. for byte input, one UTF-8 check over the whole input. In input that is
//!    not valid UTF-8, a stray byte in a skipped field is ignored and one in
//!    a string the target type decodes becomes U+FFFD;
//! 3. the decode, with the depth guard;
//! 4. trailing characters after the value are [`JsonErrorKind::Syntax`].
//!
//! A [`JsonError`] prints no input. An error that also describes the answer
//! uses [`describe_answer`] or an [`Answer`], which name its status, content
//! type and length only.
//!
//! Encoding ([`to_vec`], [`to_string`]) serializes from the caller's type
//! directly. A long string reserves about its own length.

mod answer;
mod bytes;
mod depth;
mod encode;
mod error;
pub mod lazy;
pub mod legacy;
pub mod loose;
pub mod shape;

use serde::de::{DeserializeOwned, IgnoredAny};
use serde::{Deserialize, Serialize};

pub use crate::loose_object;
pub use answer::{Answer, AnswerSummary, content_type, describe_answer, describe_body};
pub(crate) use bytes::{byte_array_len, push_byte_array};
pub use error::{JsonError, JsonErrorKind};

use depth::{Depth, Guarded, Lists};

/// Bounds applied to one JSON decode.
///
/// Both are ceilings, not reservations: nothing is allocated up front from
/// them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Largest accepted input in bytes, checked before any parsing.
    pub max_bytes: usize,
    /// Deepest accepted nesting of arrays and objects, counting the outermost
    /// container as level 1. Values above [`MAX_DEPTH`] are treated as
    /// [`MAX_DEPTH`].
    pub max_depth: usize,
}

/// The deepest nesting any decode accepts: 127 levels, the most `serde_json`
/// accepted, so every document plugins decoded before still decodes.
pub const MAX_DEPTH: usize = 127;

impl Limits {
    /// The bounds [`from_slice`] and [`from_str`] apply: 64 MiB and 127
    /// levels.
    ///
    /// The size bound sits at half the host's memory cap for an indexer
    /// instance: a larger body could not be decoded within the cap anyway.
    pub const DEFAULT: Self = Self {
        max_bytes: 64 * 1024 * 1024,
        max_depth: MAX_DEPTH,
    };
}

impl Default for Limits {
    fn default() -> Self {
        Self::DEFAULT
    }
}

fn check_size(len: usize, limits: Limits) -> Result<(), JsonError> {
    let max = limits.max_bytes.min(u32::MAX as usize);
    if len > max {
        return Err(JsonError::too_large(len, max));
    }
    Ok(())
}

fn depth_limit(limits: Limits) -> usize {
    limits.max_depth.min(MAX_DEPTH)
}

/// Decode `T` from JSON bytes with [`Limits::DEFAULT`].
pub fn from_slice<'a, T: Deserialize<'a>>(bytes: &'a [u8]) -> Result<T, JsonError> {
    from_slice_bounded(bytes, Limits::DEFAULT)
}

/// Decode `T` from JSON text with [`Limits::DEFAULT`].
pub fn from_str<'a, T: Deserialize<'a>>(text: &'a str) -> Result<T, JsonError> {
    from_str_bounded(text, Limits::DEFAULT)
}

/// [`from_slice`] for an answer that may repeat a member: the last value
/// counts, as it does in a `serde_json::Value`.
///
/// A derived struct refuses a repeated member. Only when it refuses the answer
/// is the answer read through a `serde_json::Value`; an answer neither reads
/// reports the first error, which has a position.
pub fn from_slice_last_wins<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, JsonError> {
    let limits = Limits::DEFAULT;
    from_slice(bytes).or_else(|error| match error.kind() {
        JsonErrorKind::Data => from_slice::<serde_json::Value>(bytes)
            .ok()
            // Read back as text, so that `T` needs one decoder only.
            .and_then(|value| to_string(&value).ok())
            .and_then(|text| decode(sonic_rs::Deserializer::from_str(&text), limits).ok())
            .ok_or(error),
        JsonErrorKind::Syntax
        | JsonErrorKind::UnexpectedEnd
        | JsonErrorKind::TooLarge
        | JsonErrorKind::TooDeep
        | JsonErrorKind::InvalidUtf8
        | JsonErrorKind::Io => Err(error),
    })
}

/// Decode `T` from JSON bytes within `limits`.
pub fn from_slice_bounded<'a, T: Deserialize<'a>>(
    bytes: &'a [u8],
    limits: Limits,
) -> Result<T, JsonError> {
    from_bytes(bytes, limits, Lists::Refused)
}

fn from_bytes<'a, T: Deserialize<'a>>(
    bytes: &'a [u8],
    limits: Limits,
    lists: Lists<'a>,
) -> Result<T, JsonError> {
    check_size(bytes.len(), limits)?;
    match std::str::from_utf8(bytes) {
        Ok(text) => decode_text(text, limits, 0, lists),
        Err(_) => decode_with(
            sonic_rs::Deserializer::from_slice(bytes).utf8_lossy(),
            &Depth::new(depth_limit(limits)).within(0, lists),
        )
        .map_err(|error| cause_beside_stray_bytes(bytes, limits, error)),
    }
}

/// Decode `T` from JSON text within `limits`.
pub fn from_str_bounded<'a, T: Deserialize<'a>>(
    text: &'a str,
    limits: Limits,
) -> Result<T, JsonError> {
    check_size(text.len(), limits)?;
    decode_text(text, limits, 0, Lists::Refused)
}

// Every decode of a `T` below goes through the same deserializer type, so a
// component holds the decoder of each type once.

type Parser<'a> = sonic_rs::Deserializer<sonic_rs::Read<'a>>;

/// Decodes `text`, which has `level` containers of its document around it.
fn decode_text<'a, T: Deserialize<'a>>(
    text: &'a str,
    limits: Limits,
    level: usize,
    lists: Lists<'a>,
) -> Result<T, JsonError> {
    let depth = Depth::new(depth_limit(limits)).within(level, lists);
    decode_with(sonic_rs::Deserializer::from_str(text), &depth).or_else(|error| {
        // The refused value may be one its member replaces further on.
        if error.kind() == JsonErrorKind::Data && depth.reached_loose_member() {
            let depth = Depth::new(depth_limit(limits))
                .within(level, lists)
                .delimiting_members(text);
            decode_with(sonic_rs::Deserializer::from_str(text), &depth).map_err(|_| error)
        } else {
            Err(error)
        }
    })
}

/// Past a stray byte `sonic-rs` calls every refusal invalid UTF-8, a value of
/// the wrong shape included. Only reading the answer again without a type tells
/// the two apart. Positions in the repaired text are not the answer's, so none
/// is given.
fn cause_beside_stray_bytes(bytes: &[u8], limits: Limits, error: JsonError) -> JsonError {
    if error.kind() != JsonErrorKind::Syntax {
        return error;
    }
    match decode_text::<IgnoredAny>(&String::from_utf8_lossy(bytes), limits, 0, Lists::Refused) {
        Ok(IgnoredAny) => JsonError::bare(JsonErrorKind::Data),
        Err(error) => JsonError::bare(error.kind()),
    }
}

fn decode<'a, T: Deserialize<'a>>(parser: Parser<'a>, limits: Limits) -> Result<T, JsonError> {
    decode_with(parser, &Depth::new(depth_limit(limits)))
}

fn decode_with<'a, T: Deserialize<'a>>(
    mut parser: Parser<'a>,
    depth: &Depth<'a>,
) -> Result<T, JsonError> {
    let value = match T::deserialize(Guarded::new(&mut parser, depth)) {
        Ok(value) if depth.exceeded() => {
            drop(value);
            return Err(JsonError::too_deep(depth.limit(), None, None));
        }
        Ok(value) => value,
        Err(error) if depth.exceeded() => {
            let line = (error.line() != 0).then_some(error.line());
            let column = line.and((error.column() != 0).then_some(error.column()));
            return Err(JsonError::too_deep(depth.limit(), line, column));
        }
        Err(error) => return Err(JsonError::from_sonic(error)),
    };
    parser.end().map_err(JsonError::from_sonic)?;
    Ok(value)
}

/// Serialize `value` to JSON bytes.
pub fn to_vec<T: Serialize + ?Sized>(value: &T) -> Result<Vec<u8>, JsonError> {
    encode::to_vec(value).map_err(JsonError::from_sonic)
}

/// Serialize `value` to a JSON string.
pub fn to_string<T: Serialize + ?Sized>(value: &T) -> Result<String, JsonError> {
    let encoded = to_vec(value)?;
    // SAFETY: `encode::to_vec` writes with `sonic-rs`, whose own `to_string`
    // relies on it writing valid UTF-8, and `encode` hands it `&str` pieces cut
    // on character boundaries and adds ASCII quotes.
    Ok(unsafe { String::from_utf8_unchecked(encoded) })
}

#[cfg(test)]
mod tests;
