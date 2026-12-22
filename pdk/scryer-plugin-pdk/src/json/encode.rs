//! Encoding that reserves for the text it writes, not for the worst case.
//!
//! `sonic-rs` reserves six bytes for every byte of a string before it writes
//! it, the size it would have if every byte needed a `\u` escape. For a
//! 40 MiB torrent or NZB in base64 that is 240 MiB, and guest memory never
//! shrinks. [`PiecewiseStrings`] writes a long string in pieces, so that the
//! worst case is reserved for one piece at a time.

use std::io;

use serde::Serialize;
use sonic_rs::format::{CompactFormatter, Formatter};
use sonic_rs::writer::WriteExt;

/// The longest piece of a string written at once, in bytes.
const PIECE: usize = 4096;

/// What `sonic-rs` reserves to write one piece.
const PIECE_RESERVE: usize = PIECE * 6 + 35;

pub(super) fn to_vec<T: Serialize + ?Sized>(value: &T) -> sonic_rs::Result<Vec<u8>> {
    let mut encoded = Vec::with_capacity(128);
    value.serialize(&mut sonic_rs::Serializer::with_formatter(
        &mut encoded,
        PiecewiseStrings,
    ))?;
    Ok(encoded)
}

/// Compact JSON, the bytes [`CompactFormatter`] writes.
#[derive(Clone, Copy)]
struct PiecewiseStrings;

impl Formatter for PiecewiseStrings {
    fn write_string_fast<W>(
        &mut self,
        writer: &mut W,
        value: &str,
        need_quote: bool,
    ) -> io::Result<()>
    where
        W: ?Sized + WriteExt,
    {
        if value.len() <= PIECE {
            return CompactFormatter.write_string_fast(writer, value, need_quote);
        }
        // Room for the text as it is, its quotes and the last piece, so that a
        // text without escapes is written without growing the buffer again.
        writer.reserve_with(value.len() + 2 + PIECE_RESERVE)?;
        if need_quote {
            writer.write_all(b"\"")?;
        }
        let mut rest = value;
        while !rest.is_empty() {
            let (piece, after) = rest.split_at(rest.floor_char_boundary(PIECE));
            CompactFormatter.write_string_fast(writer, piece, false)?;
            rest = after;
        }
        if need_quote {
            writer.write_all(b"\"")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_string_reserves_its_own_length() {
        let text = "A".repeat(8 * 1024 * 1024);
        let encoded = to_vec(&text).unwrap();
        assert_eq!(encoded.len(), text.len() + 2);
        assert!(encoded.capacity() <= text.len() + 128 + 2 + PIECE_RESERVE);
        assert!(encoded[1..=text.len()].iter().all(|byte| *byte == b'A'));
        assert_eq!((encoded[0], encoded[text.len() + 1]), (b'"', b'"'));
    }

    /// Escapes and characters of every width, on and across piece boundaries.
    #[test]
    fn pieces_join_into_the_whole_string() {
        for lead in 0..8 {
            let mut text = "x".repeat(PIECE - 4 + lead);
            let mut written = format!("\"{text}");
            for _ in 0..PIECE {
                text.push_str("é😀\"\\\n\u{1}");
                written.push_str("é😀\\\"\\\\\\n\\u0001");
            }
            written.push('"');
            assert_eq!(String::from_utf8(to_vec(&text).unwrap()).unwrap(), written);
        }
    }

    #[test]
    fn a_long_key_and_a_displayed_value_are_quoted_once() {
        let long = "k".repeat(PIECE * 2);
        let map = std::collections::BTreeMap::from([(long.as_str(), long.as_str())]);
        assert_eq!(
            String::from_utf8(to_vec(&map).unwrap()).unwrap(),
            format!("{{\"{long}\":\"{long}\"}}")
        );

        struct Shown<'a>(&'a str);
        impl Serialize for Shown<'_> {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.collect_str(self.0)
            }
        }
        assert_eq!(
            String::from_utf8(to_vec(&Shown(&long)).unwrap()).unwrap(),
            format!("\"{long}\"")
        );
    }
}
