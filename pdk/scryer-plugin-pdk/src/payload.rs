//! The torrent or NZB of one add, wherever it is held.
//!
//! On `scryer:download-client@1.0.0` the file arrives as base64 inside the add
//! request. On 1.1.0 it stays on the host: the client describes the request
//! body it wants sent and names the place the file goes. [`Payload`] covers
//! both, so a client is written once:
//!
//! ```
//! use scryer_plugin_pdk::{
//!     FnResult, HttpRequest,
//!     payload::{Payload, PayloadBody},
//!     sdk::PluginDownloadClientAddRequest,
//! };
//!
//! fn upload(request: &mut PluginDownloadClientAddRequest) -> FnResult<bool> {
//!     let Some(payload) = Payload::take(request)? else {
//!         return Ok(false);
//!     };
//!     let body = PayloadBody::new()
//!         .bytes("--b\r\nContent-Disposition: form-data; name=\"file\"\r\n\r\n")
//!         .payload()
//!         .bytes("\r\n--b--\r\n");
//!     let post = HttpRequest::new("https://client.invalid/add")
//!         .with_method("POST")
//!         .with_header("Content-Type", "multipart/form-data; boundary=b");
//!     body.send(&post, Some(&payload))?.error_for_status()?;
//!     Ok(true)
//! }
//! ```
//!
//! Which of the two applies is decided when the client runs, from the request
//! and from the hook that
//! [`scryer_download_client_v1_1_component_main!`](crate::scryer_download_client_v1_1_component_main)
//! installs. A component built for the 1.0 world names no 1.1 import.

use std::cell::Cell;
use std::fmt;
use std::ops::Range;
use std::sync::{PoisonError, RwLock};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

use crate::runtime::HostError;
use crate::sdk::{DownloadInputKind, PluginDownloadClientAddRequest};
use crate::{
    FnResult, HttpRequest, HttpResponse, JsonError, PluginHttpRequest, PluginHttpResponse,
};

/// The most bytes one [`Payload::read`] returns.
pub const MAX_READ_BYTES: usize = 1024 * 1024;

/// The most bytes the URL, the method, the headers and the client's own parts
/// of one request take together. The payload does not count towards it.
pub const MAX_PARTS_BYTES: usize = 17 * 1024 * 1024;

/// The size of the pieces [`Payload::chunks`] yields.
const CHUNK_BYTES: usize = 256 * 1024;

/// The value [`PayloadBody::json`] replaces with the payload in base64.
pub const JSON_PLACEHOLDER: JsonPlaceholder = JsonPlaceholder;

/// The type of [`JSON_PLACEHOLDER`], for the field that takes the payload.
///
/// It is written as a string no other string of the same body equals, so text
/// a user chose is never taken for the payload.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct JsonPlaceholder;

thread_local! {
    /// Which string stands for the payload, and how often it was written.
    static PLACEHOLDER: Cell<(u32, usize)> = const { Cell::new((0, 0)) };
}

impl serde::Serialize for JsonPlaceholder {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let (round, written) = PLACEHOLDER.get();
        PLACEHOLDER.set((round, written + 1));
        serializer.serialize_str(&placeholder_text(round))
    }
}

fn placeholder_text(round: u32) -> String {
    format!("scryer:payload-base64:{round}")
}

/// Why a payload could not be read or sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PayloadError {
    /// The body names the payload, and this command has none.
    NoPayload,
    /// The body names the payload more than once.
    RepeatedPayload,
    /// The client's own parts exceed [`MAX_PARTS_BYTES`].
    PartsTooLarge,
    /// The add request carries a payload that is not base64.
    InvalidEncoding,
    /// The host returned less of the payload than it announced.
    Incomplete,
    /// The request was not sent, or no response came back.
    Transport(HostError),
}

impl fmt::Display for PayloadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NoPayload => "the request body names a payload this command does not have",
            Self::RepeatedPayload => "the request body names the payload more than once",
            Self::PartsTooLarge => "the request is too large besides the payload",
            Self::InvalidEncoding => "the payload is not valid base64",
            Self::Incomplete => "the host returned an incomplete payload",
            Self::Transport(error) => return error.fmt(f),
        })
    }
}

impl std::error::Error for PayloadError {}

/// One piece of a request body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BodyPart {
    /// Bytes the client supplies.
    Bytes(Vec<u8>),
    /// The payload as it is.
    Payload,
    /// The payload in base64: the standard alphabet, padded, no line breaks.
    PayloadBase64,
}

/// A request body with a place for the payload. The parts are sent in order
/// with nothing between them, and the body can be sent again.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PayloadBody {
    parts: Vec<BodyPart>,
}

impl PayloadBody {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Bytes around the payload: a multipart boundary, a form field, markup.
    #[must_use]
    pub fn bytes(mut self, bytes: impl Into<Vec<u8>>) -> Self {
        let bytes = bytes.into();
        if !bytes.is_empty() {
            self.parts.push(BodyPart::Bytes(bytes));
        }
        self
    }

    /// The payload as it is.
    #[must_use]
    pub fn payload(mut self) -> Self {
        self.parts.push(BodyPart::Payload);
        self
    }

    /// The payload in base64.
    #[must_use]
    pub fn payload_base64(mut self) -> Self {
        self.parts.push(BodyPart::PayloadBase64);
        self
    }

    /// `value` as JSON, with the payload in base64 wherever it holds
    /// [`JSON_PLACEHOLDER`].
    pub fn json<T: serde::Serialize>(self, value: &T) -> Result<Self, JsonError> {
        let (pieces, rest) = around_placeholders(value)?;
        Ok(pieces
            .into_iter()
            .fold(self, |body, piece| body.bytes(piece).payload_base64())
            .bytes(rest))
    }

    #[must_use]
    pub fn parts(&self) -> &[BodyPart] {
        &self.parts
    }

    /// Send `request` with this body, taking the bytes from `payload`.
    /// `Content-Length` is the host's to set.
    ///
    /// Both are borrowed, so the request can be sent again. A failure is a
    /// [`PayloadError`] for the body, and otherwise what
    /// [`http::request`](crate::http::request) reports, or a [`HostError`] on
    /// contract 1.1.
    pub fn send(&self, request: &HttpRequest, payload: Option<&Payload>) -> FnResult<HttpResponse> {
        let head = crate::host_api::http::head(request);
        let own_bytes = check_parts(&head, &self.parts, payload.is_some())?;
        let (encoded, decoded_len) = match payload.map(|payload| (&payload.source, payload.length))
        {
            Some((Source::Host(host), _)) => {
                return match (host.http)(&head, &self.parts) {
                    Ok(response) => Ok(response.into()),
                    Err(PayloadError::Transport(error)) => Err(error.into()),
                    Err(error) => Err(error.into()),
                };
            }
            Some((Source::Guest(encoded), length)) => (encoded.as_str(), length as usize),
            None => ("", 0),
        };
        let length = self.parts.iter().fold(own_bytes, |total, part| {
            total
                + match part {
                    BodyPart::Bytes(_) => 0,
                    BodyPart::Payload => decoded_len,
                    BodyPart::PayloadBase64 => encoded.len(),
                }
        });
        let response = crate::host::http_with_written_body(head, length, |out| {
            for part in &self.parts {
                match part {
                    BodyPart::Bytes(bytes) => out.extend_from_slice(bytes),
                    BodyPart::PayloadBase64 => out.extend_from_slice(encoded.as_bytes()),
                    BodyPart::Payload => {
                        let start = out.len();
                        out.resize(start + decoded_len, 0);
                        STANDARD
                            .decode_slice(encoded, &mut out[start..])
                            .map_err(|_| PayloadError::InvalidEncoding)?;
                    }
                }
            }
            Ok(())
        })?;
        Ok(response.into())
    }
}

/// The payload imports of `scryer:download-client@1.1.0`.
///
/// Plain `fn` pointers over the plugin's own generated bindings, for the
/// reason [`crate::host`] gives: a component that installs none of these
/// carries no import of them.
#[derive(Clone, Copy)]
pub struct PayloadHost {
    /// The length of the payload of this command, or none.
    pub info: fn() -> Option<u64>,
    /// Up to `length` bytes from `offset`; empty at the end.
    pub read: fn(offset: u64, length: u32) -> Vec<u8>,
    /// Send one request with the body `parts` describe.
    pub http: fn(&PluginHttpRequest, &[BodyPart]) -> Result<PluginHttpResponse, PayloadError>,
}

static PAYLOAD_HOST: RwLock<Option<PayloadHost>> = RwLock::new(None);

/// Install the 1.1 payload imports. The entry macro does this.
pub fn install_payload_host(host: PayloadHost) {
    *PAYLOAD_HOST.write().unwrap_or_else(PoisonError::into_inner) = Some(host);
}

/// The torrent or NZB of one add.
pub struct Payload {
    source: Source,
    length: u64,
}

enum Source {
    /// Contract 1.1: the host has the bytes.
    Host(PayloadHost),
    /// Contract 1.0: checked base64, as the add request carried it.
    Guest(String),
}

/// Never the bytes: a torrent of a private tracker holds the user's passkey.
impl fmt::Debug for Payload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Payload")
            .field("held_by_host", &self.held_by_host())
            .field("length", &self.length)
            .finish()
    }
}

impl Payload {
    /// The payload of `request`, or none when it adds a link or a magnet.
    ///
    /// On contract 1.0 the base64 is moved out of the request, not copied, so
    /// call this before anything else that reads the field.
    pub fn take(
        request: &mut PluginDownloadClientAddRequest,
    ) -> Result<Option<Self>, PayloadError> {
        let source = &mut request.source;
        let fields = match source.kind {
            DownloadInputKind::Nzb => [
                &mut source.nzb_bytes_base64,
                &mut source.torrent_bytes_base64,
            ],
            _ => [
                &mut source.torrent_bytes_base64,
                &mut source.nzb_bytes_base64,
            ],
        };
        for field in fields {
            if field.as_deref().is_some_and(|value| !value.is_empty()) {
                return field.take().map(Self::from_base64).transpose();
            }
        }
        Ok(Self::host_held())
    }

    /// The payload the host holds for this command, if it holds one.
    #[must_use]
    pub fn host_held() -> Option<Self> {
        let host = (*PAYLOAD_HOST.read().unwrap_or_else(PoisonError::into_inner))?;
        let length = (host.info)()?;
        Some(Self {
            source: Source::Host(host),
            length,
        })
    }

    /// A payload the client itself holds: padded base64 of the standard
    /// alphabet. All of it is checked here.
    pub fn from_base64(encoded: String) -> Result<Self, PayloadError> {
        let length = base64_length(encoded.as_bytes())?;
        Ok(Self {
            source: Source::Guest(encoded),
            length,
        })
    }

    /// Whether the bytes are on the host rather than in this component.
    #[must_use]
    pub fn held_by_host(&self) -> bool {
        matches!(self.source, Source::Host(_))
    }

    /// The size in bytes, before any encoding.
    #[must_use]
    pub fn len(&self) -> u64 {
        self.length
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.length == 0
    }

    /// `length` bytes from `offset`, and at most [`MAX_READ_BYTES`]. Fewer come
    /// back only where the content ends, however little the host returns at once.
    pub fn read(&self, offset: u64, length: usize) -> Result<Vec<u8>, PayloadError> {
        let mut bytes = self.read_some(offset, length)?;
        let rest = usize::try_from(self.length.saturating_sub(offset)).unwrap_or(MAX_READ_BYTES);
        let wanted = length.min(MAX_READ_BYTES).min(rest);
        while bytes.len() < wanted {
            let more = self.read_some(offset + bytes.len() as u64, wanted - bytes.len())?;
            bytes.extend_from_slice(&more);
        }
        Ok(bytes)
    }

    /// What one read of the host returns: at least one byte, or none at the end.
    fn read_some(&self, offset: u64, length: usize) -> Result<Vec<u8>, PayloadError> {
        let rest = self.length.saturating_sub(offset);
        let wanted = length
            .min(MAX_READ_BYTES)
            .min(usize::try_from(rest).unwrap_or(MAX_READ_BYTES));
        if wanted == 0 {
            return Ok(Vec::new());
        }
        match &self.source {
            Source::Host(host) => {
                let bytes = (host.read)(offset, wanted as u32);
                if bytes.is_empty() || bytes.len() > wanted {
                    return Err(PayloadError::Incomplete);
                }
                Ok(bytes)
            }
            Source::Guest(encoded) => {
                let offset = usize::try_from(offset).map_err(|_| PayloadError::Incomplete)?;
                let end = offset + wanted;
                let groups = encoded
                    .as_bytes()
                    .get(offset / 3 * 4..end.div_ceil(3) * 4)
                    .ok_or(PayloadError::InvalidEncoding)?;
                let mut bytes = STANDARD
                    .decode(groups)
                    .map_err(|_| PayloadError::InvalidEncoding)?;
                bytes.drain(..offset % 3);
                bytes.truncate(wanted);
                Ok(bytes)
            }
        }
    }

    /// The whole payload, a piece at a time, for hashing it or writing it to a
    /// file without holding it.
    pub fn chunks(&self) -> Chunks<'_> {
        self.chunks_in(0..self.length)
    }

    /// The bytes of `range`, a piece at a time. The range is cut at the end of
    /// the payload.
    pub fn chunks_in(&self, range: Range<u64>) -> Chunks<'_> {
        Chunks {
            payload: self,
            next: range.start,
            end: range.end.min(self.length),
        }
    }

    /// Where the value at `path` lies when the payload is a bencoded
    /// dictionary, or none when it is not one, is cut short, or lacks the key.
    ///
    /// The v1 info hash of a torrent is SHA-1 over the
    /// [`chunks_in`](Self::chunks_in) of `bencoded_value(&["info"])`. Long
    /// strings are skipped, not read.
    pub fn bencoded_value(&self, path: &[&str]) -> Result<Option<Range<u64>>, PayloadError> {
        let mut reader = Bencode {
            payload: self,
            at: 0,
            window: Vec::new(),
            window_at: 0,
        };
        let mut found = None;
        for key in path {
            found = reader.find(key.as_bytes())?;
            match &found {
                Some(value) => reader.at = value.start,
                None => return Ok(None),
            }
        }
        Ok(found)
    }
}

/// The JSON before each [`JSON_PLACEHOLDER`] of `value` and the JSON after the
/// last one. The quotes around a placeholder stay with the JSON.
pub(crate) fn around_placeholders<T: serde::Serialize + ?Sized>(
    value: &T,
) -> Result<(Vec<Vec<u8>>, Vec<u8>), JsonError> {
    let mut round = 0;
    loop {
        PLACEHOLDER.set((round, 0));
        let encoded = crate::json::to_vec(value);
        let (_, written) = PLACEHOLDER.replace((0, 0));
        let (pieces, rest) = split_at_text(encoded?, &placeholder_text(round));
        if pieces.len() == written {
            return Ok((pieces, rest));
        }
        // The value holds that very text besides its placeholders.
        round += 1;
    }
}

/// `encoded` cut at each string that is exactly `text`.
fn split_at_text(encoded: Vec<u8>, text: &str) -> (Vec<Vec<u8>>, Vec<u8>) {
    let quoted = format!("\"{text}\"");
    let mut pieces = Vec::new();
    let mut rest = encoded.as_slice();
    // A quote inside a JSON string is escaped, so the quoted text is always a
    // whole string.
    while let Some(at) = rest
        .windows(quoted.len())
        .position(|window| window == quoted.as_bytes())
    {
        let (before, after) = rest.split_at(at + 1);
        pieces.push(before.to_vec());
        rest = &after[text.len()..];
    }
    (pieces, rest.to_vec())
}

/// The rules the 1.1 host applies, so that a body is accepted or refused alike
/// on both contracts. Returns the size of the client's own parts.
fn check_parts(
    head: &PluginHttpRequest,
    parts: &[BodyPart],
    has_payload: bool,
) -> Result<usize, PayloadError> {
    let own_bytes = parts.iter().fold(0_usize, |total, part| match part {
        BodyPart::Bytes(bytes) => total.saturating_add(bytes.len()),
        BodyPart::Payload | BodyPart::PayloadBase64 => total,
    });
    let head_bytes = head
        .headers
        .iter()
        .map(|(name, value)| name.len() + value.len())
        .sum::<usize>()
        + head.url.len()
        + head.method.as_deref().map_or(0, str::len);
    if own_bytes.saturating_add(head_bytes) > MAX_PARTS_BYTES {
        return Err(PayloadError::PartsTooLarge);
    }
    let named = parts
        .iter()
        .filter(|part| !matches!(part, BodyPart::Bytes(_)))
        .count();
    if named > 1 {
        return Err(PayloadError::RepeatedPayload);
    }
    if named == 1 && !has_payload {
        return Err(PayloadError::NoPayload);
    }
    Ok(own_bytes)
}

/// The decoded length of `encoded`, once all of it has been checked.
fn base64_length(encoded: &[u8]) -> Result<u64, PayloadError> {
    // Whole groups of four, so that every piece decodes on its own.
    const PIECE: usize = 4 * 1024;
    if !encoded.len().is_multiple_of(4) {
        return Err(PayloadError::InvalidEncoding);
    }
    let mut decoded = [0_u8; PIECE / 4 * 3];
    let mut length = 0_u64;
    let mut pieces = encoded.chunks(PIECE).peekable();
    while let Some(piece) = pieces.next() {
        let written = STANDARD
            .decode_slice(piece, &mut decoded)
            .map_err(|_| PayloadError::InvalidEncoding)?;
        // Padding ends the text, so only the last piece may have any.
        if pieces.peek().is_some() && written != decoded.len() {
            return Err(PayloadError::InvalidEncoding);
        }
        length += written as u64;
    }
    Ok(length)
}

/// The iterator of [`Payload::chunks`]. It ends after the first error.
pub struct Chunks<'a> {
    payload: &'a Payload,
    next: u64,
    end: u64,
}

impl Iterator for Chunks<'_> {
    type Item = Result<Vec<u8>, PayloadError>;

    fn next(&mut self) -> Option<Self::Item> {
        let rest = self.end.saturating_sub(self.next);
        if rest == 0 {
            return None;
        }
        let wanted = usize::try_from(rest)
            .unwrap_or(CHUNK_BYTES)
            .min(CHUNK_BYTES);
        let chunk = self.payload.read_some(self.next, wanted);
        match &chunk {
            Ok(bytes) => self.next += bytes.len() as u64,
            Err(_) => self.next = self.end,
        }
        Some(chunk)
    }
}

/// A forward reader over a bencoded payload that holds one small window of it.
struct Bencode<'a> {
    payload: &'a Payload,
    at: u64,
    window: Vec<u8>,
    window_at: u64,
}

/// Longer than any length or integer a torrent holds.
const MAX_DIGITS: usize = 32;
const WINDOW_BYTES: usize = 16 * 1024;

impl Bencode<'_> {
    /// The value of `key` in the dictionary the reader is at.
    fn find(&mut self, key: &[u8]) -> Result<Option<Range<u64>>, PayloadError> {
        if self.byte()? != Some(b'd') {
            return Ok(None);
        }
        loop {
            let length = match self.byte()? {
                Some(digit @ b'0'..=b'9') => self.string_length(digit)?,
                _ => None,
            };
            let Some(length) = length else {
                return Ok(None);
            };
            let matches = if length == key.len() as u64 {
                let mut matches = true;
                for expected in key {
                    matches &= self.byte()? == Some(*expected);
                }
                matches
            } else {
                self.at += length;
                false
            };
            let start = self.at;
            if !self.skip_value()? {
                return Ok(None);
            }
            if matches {
                return Ok(Some(start..self.at));
            }
        }
    }

    fn byte(&mut self) -> Result<Option<u8>, PayloadError> {
        let held = self.window_at..self.window_at + self.window.len() as u64;
        if !held.contains(&self.at) {
            self.window = self.payload.read_some(self.at, WINDOW_BYTES)?;
            self.window_at = self.at;
        }
        let byte = self
            .window
            .get((self.at - self.window_at) as usize)
            .copied();
        if byte.is_some() {
            self.at += 1;
        }
        Ok(byte)
    }

    /// The length of the string whose first digit was read, with the reader
    /// left at its first byte; none if the string does not fit.
    fn string_length(&mut self, first: u8) -> Result<Option<u64>, PayloadError> {
        let mut length = u64::from(first - b'0');
        for _ in 0..MAX_DIGITS {
            match self.byte()? {
                Some(b':') => {
                    let rest = self.payload.len().saturating_sub(self.at);
                    return Ok((length <= rest).then_some(length));
                }
                Some(digit @ b'0'..=b'9') => {
                    length = length
                        .saturating_mul(10)
                        .saturating_add(u64::from(digit - b'0'));
                }
                _ => return Ok(None),
            }
        }
        Ok(None)
    }

    /// Step over one value. False when there is no whole value here.
    fn skip_value(&mut self) -> Result<bool, PayloadError> {
        let mut depth = 0_u64;
        loop {
            match self.byte()? {
                Some(b'd' | b'l') => depth += 1,
                Some(b'e') if depth > 0 => depth -= 1,
                Some(b'i') => {
                    let mut digits = 0;
                    loop {
                        match self.byte()? {
                            Some(b'e') if digits > 0 => break,
                            Some(b'0'..=b'9' | b'-') if digits < MAX_DIGITS => digits += 1,
                            _ => return Ok(false),
                        }
                    }
                }
                Some(digit @ b'0'..=b'9') => match self.string_length(digit)? {
                    Some(length) => self.at += length,
                    None => return Ok(false),
                },
                _ => return Ok(false),
            }
            if depth == 0 {
                return Ok(true);
            }
        }
    }
}

#[cfg(test)]
mod tests;
