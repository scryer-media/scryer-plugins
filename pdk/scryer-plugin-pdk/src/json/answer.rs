//! What an error may say about an answer: its status, content type and
//! length, never its content.

use std::collections::BTreeMap;

use crate::json::JsonError;

/// The longest media type named; registered ones are far shorter.
const MAX_MEDIA_TYPE_CHARS: usize = 64;

/// What an error may say about one HTTP answer. It takes the body's length and
/// not the body, so describing an answer costs the same whatever its size.
#[derive(Clone, Copy)]
pub struct AnswerSummary<'a> {
    pub status: u16,
    content_type: Option<&'a str>,
    bytes: usize,
}

impl<'a> AnswerSummary<'a> {
    pub fn new(status: u16, content_type: Option<&'a str>, bytes: usize) -> Self {
        Self {
            status,
            content_type,
            bytes,
        }
    }

    /// See [`describe_answer`].
    pub fn describe(&self) -> String {
        describe_answer(self.status, self.content_type, self.bytes)
    }
}

/// One HTTP answer kept as text, for a caller that goes on to read the text.
/// To report an answer without reading it, use [`AnswerSummary`].
#[derive(Clone)]
pub struct Answer {
    pub status: u16,
    /// The body, for decoding and for decisions. No error, debug text or log
    /// line repeats any of it.
    pub text: String,
    content_type: Option<String>,
    bytes: usize,
}

impl Answer {
    /// Takes `body` over without copying it when it is UTF-8. Otherwise the
    /// bytes that are not are replaced.
    pub fn new(status: u16, headers: &BTreeMap<String, String>, body: Vec<u8>) -> Self {
        let bytes = body.len();
        Self {
            status,
            text: String::from_utf8(body)
                .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned()),
            content_type: content_type(headers).map(str::to_owned),
            bytes,
        }
    }

    /// What an error may say about this answer.
    pub fn summary(&self) -> AnswerSummary<'_> {
        AnswerSummary::new(self.status, self.content_type.as_deref(), self.bytes)
    }

    /// See [`describe_answer`].
    pub fn describe(&self) -> String {
        self.summary().describe()
    }

    /// The answer described, with why it could not be decoded.
    pub fn unreadable(&self, error: &JsonError) -> String {
        format!("{error} ({})", self.describe())
    }
}

/// The `Content-Type` of an answer, whatever the case of the header's name.
pub fn content_type(headers: &BTreeMap<String, String>) -> Option<&str> {
    headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
        .map(|(_, value)| value.as_str())
}

/// An answer by its status, `Content-Type` header and body length, for an
/// error, debug text or log line: `HTTP 502, content type text/html, 512
/// bytes`.
pub fn describe_answer(status: u16, content_type: Option<&str>, bytes: usize) -> String {
    format!("HTTP {status}, {}", describe_body(content_type, bytes))
}

/// The part of [`describe_answer`] about the body, for a message that states
/// the status itself: `content type text/html, 512 bytes`.
///
/// Only the media type is named, without its parameters, and only when it
/// reads as one: a header is as much the server's text as the body is.
pub fn describe_body(content_type: Option<&str>, bytes: usize) -> String {
    match content_type.map(media_type) {
        Some(Some(media_type)) => format!("content type {media_type}, {bytes} bytes"),
        Some(None) => format!("unreadable content type, {bytes} bytes"),
        None => format!("no content type, {bytes} bytes"),
    }
}

fn media_type(header: &str) -> Option<&str> {
    let media_type = header.split(';').next().unwrap_or_default().trim();
    let (kind, subtype) = media_type.split_once('/')?;
    let is_token = |part: &str| {
        !part.is_empty()
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "!#$&-^_.+".contains(c))
    };
    (media_type.len() <= MAX_MEDIA_TYPE_CHARS && is_token(kind) && is_token(subtype))
        .then_some(media_type)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_content_type_header_is_found_in_any_case() {
        for name in ["content-type", "Content-Type", "CONTENT-TYPE"] {
            let headers = BTreeMap::from([
                ("Accept".to_string(), "text/plain".to_string()),
                (name.to_string(), "text/html".to_string()),
            ]);
            assert_eq!(content_type(&headers), Some("text/html"), "{name}");
        }
        assert_eq!(content_type(&BTreeMap::new()), None);
    }

    #[test]
    fn an_answer_is_described_by_status_type_and_length_alone() {
        assert_eq!(
            describe_answer(502, Some("text/html; charset=utf-8"), 23),
            "HTTP 502, content type text/html, 23 bytes"
        );
        assert_eq!(
            describe_answer(400, Some(" application/problem+json "), 2),
            "HTTP 400, content type application/problem+json, 2 bytes"
        );
        assert_eq!(
            describe_answer(204, None, 0),
            "HTTP 204, no content type, 0 bytes"
        );
        assert_eq!(
            describe_body(Some("text/html; charset=utf-8"), 23),
            "content type text/html, 23 bytes"
        );
    }

    #[test]
    fn a_header_that_is_no_media_type_is_not_repeated() {
        for value in [
            "",
            "synthetic-secret",
            "text/",
            "text/html synthetic-secret",
            "text/<b>",
            &format!("text/{}", "a".repeat(MAX_MEDIA_TYPE_CHARS)),
        ] {
            assert_eq!(
                describe_answer(200, Some(value), 3),
                "HTTP 200, unreadable content type, 3 bytes",
                "{value}"
            );
        }
    }

    #[test]
    fn a_text_answer_takes_the_body_over() {
        let body = b"{\"id\":1}".to_vec();
        let buffer = body.as_ptr();
        let answer = Answer::new(200, &BTreeMap::new(), body);
        assert_eq!(answer.text, "{\"id\":1}");
        assert_eq!(answer.text.as_ptr(), buffer);
        assert_eq!(
            answer.summary().describe(),
            "HTTP 200, no content type, 8 bytes"
        );
    }

    #[test]
    fn an_unreadable_answer_names_the_cause_and_not_the_content() {
        let headers =
            BTreeMap::from([("Content-Type".to_string(), "application/json".to_string())]);
        let answer = Answer::new(200, &headers, b"{\"id\":\"synthetic-secret\"}\xff".to_vec());
        assert_eq!(answer.text, "{\"id\":\"synthetic-secret\"}\u{fffd}");
        let error = crate::json::from_str::<BTreeMap<String, u32>>("{\"id\":\"synthetic-secret\"}")
            .unwrap_err();
        let text = answer.unreadable(&error);
        assert!(!text.contains("synthetic-secret"), "{text}");
        assert_eq!(
            text,
            format!("{error} (HTTP 200, content type application/json, 26 bytes)")
        );
    }
}
