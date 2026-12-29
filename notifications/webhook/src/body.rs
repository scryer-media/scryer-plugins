//! The request body: the built-in one of each content type, or a template.
//!
//! A template is literal text with `{{name}}` placeholders and nothing else.
//! It is read and checked whole before anything is sent, and each value is
//! escaped for the place it lands in, so no value can change the shape of the
//! body around it.

use std::fmt;

use scryer_plugin_pdk::json::{self, JsonError};
use scryer_plugin_sdk::PluginNotificationRequest;
use serde::de::IgnoredAny;

use crate::config::ContentType;
use crate::encode::form_component;
use crate::placeholder::{Placeholder, Value};

/// The longest template, in bytes.
pub const MAX_TEMPLATE_BYTES: usize = 32 * 1024;
/// The most placeholders one template may hold.
pub const MAX_PLACEHOLDERS: usize = 256;
/// The largest body a template may render to, in bytes.
pub const MAX_RENDERED_BYTES: usize = 4 * 1024 * 1024;
/// The longest placeholder name an error quotes.
const MAX_QUOTED_NAME: usize = 40;

const OPEN: &str = "{{";
const CLOSE: &str = "}}";

/// The fields of a form body without a template, in the order sent. One the
/// notification does not carry is left out.
const FORM_FIELDS: [Placeholder; 8] = [
    Placeholder::EventType,
    Placeholder::EventId,
    Placeholder::OccurredAt,
    Placeholder::Severity,
    Placeholder::IsTest,
    Placeholder::SummaryTitle,
    Placeholder::SummaryMessage,
    Placeholder::Payload,
];

/// What is wrong with a template. Lines count from 1.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TemplateIssue {
    TooLong,
    TooManyPlaceholders,
    Unclosed {
        line: usize,
    },
    /// `name` is set only when it reads as a name.
    UnknownPlaceholder {
        line: usize,
        name: Option<String>,
    },
    /// Not JSON around its placeholders.
    NotJson,
    /// A line break or another control character inside a JSON string.
    ControlCharacter {
        line: usize,
    },
    /// A form template line that is not `name=value`.
    FormLine {
        line: usize,
    },
}

impl fmt::Display for TemplateIssue {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLong => write!(out, "is longer than {MAX_TEMPLATE_BYTES} bytes"),
            Self::TooManyPlaceholders => {
                write!(out, "has more than {MAX_PLACEHOLDERS} placeholders")
            }
            Self::Unclosed { line } => {
                write!(out, "opens a placeholder on line {line} that is not closed")
            }
            Self::UnknownPlaceholder {
                line,
                name: Some(name),
            } => write!(out, "names an unknown placeholder on line {line}: {name}"),
            Self::UnknownPlaceholder { line, name: None } => {
                write!(out, "names an unknown placeholder on line {line}")
            }
            Self::NotJson => write!(out, "is not valid JSON"),
            Self::ControlCharacter { line } => write!(
                out,
                "has a line break or control character inside a JSON string on line {line}"
            ),
            Self::FormLine { line } => write!(
                out,
                "must be one name=value per line for a form body; line {line} is not"
            ),
        }
    }
}

/// Why a body could not be built from a valid configuration.
#[derive(Debug)]
pub enum BodyError {
    TooLarge,
    Json(JsonError),
}

impl From<JsonError> for BodyError {
    fn from(error: JsonError) -> Self {
        Self::Json(error)
    }
}

/// Where a value lands, which decides how it is escaped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Place {
    /// Where JSON expects a value: written as a JSON value, `null` when absent.
    JsonValue,
    /// Inside a JSON string: escaped, empty when absent.
    JsonString,
    /// In a form value: percent-encoded, empty when absent.
    Form,
    /// In plain text: as it is, empty when absent.
    Text,
}

#[derive(Debug, PartialEq)]
enum Part {
    /// Text that is sent as it is.
    Literal(String),
    Slot(Placeholder, Place),
}

/// A checked template.
#[derive(Debug, PartialEq)]
pub struct Template(Vec<Part>);

impl Template {
    pub fn parse(text: &str, content_type: ContentType) -> Result<Self, TemplateIssue> {
        if text.len() > MAX_TEMPLATE_BYTES {
            return Err(TemplateIssue::TooLong);
        }
        if text.matches(OPEN).count() > MAX_PLACEHOLDERS {
            return Err(TemplateIssue::TooManyPlaceholders);
        }
        match content_type {
            ContentType::Json => json_parts(text),
            ContentType::Form => form_parts(text),
            ContentType::Text => Ok(pieces(text, 1)?
                .into_iter()
                .map(|piece| match piece {
                    Piece::Literal { text, .. } => Part::Literal(text.to_string()),
                    Piece::Slot(placeholder) => Part::Slot(placeholder, Place::Text),
                })
                .collect()),
        }
        .map(Self)
    }

    fn render(&self, request: &PluginNotificationRequest) -> Result<String, BodyError> {
        let mut body = String::new();
        for part in &self.0 {
            match part {
                Part::Literal(text) => push(&mut body, text)?,
                Part::Slot(placeholder, place) => {
                    push(&mut body, &escaped(placeholder.value(request)?, *place)?)?;
                }
            }
        }
        Ok(body)
    }
}

fn push(body: &mut String, text: &str) -> Result<(), BodyError> {
    if body.len() + text.len() > MAX_RENDERED_BYTES {
        return Err(BodyError::TooLarge);
    }
    body.push_str(text);
    Ok(())
}

fn escaped(value: Value<'_>, place: Place) -> Result<String, JsonError> {
    match place {
        Place::JsonValue => match value {
            Value::Text(text) => json::to_string(&text),
            Value::Absent => Ok("null".to_string()),
            Value::Integer(_) | Value::Bool(_) | Value::Json(_) => Ok(plain(value)),
        },
        Place::JsonString => {
            let mut quoted = json::to_string(&plain(value))?;
            // The quotes are the template's own.
            quoted.pop();
            quoted.remove(0);
            Ok(quoted)
        }
        Place::Form => Ok(form_component(&plain(value))),
        Place::Text => Ok(plain(value)),
    }
}

fn plain(value: Value<'_>) -> String {
    match value {
        Value::Text(text) => text.into_owned(),
        Value::Integer(number) => number.to_string(),
        Value::Bool(flag) => flag.to_string(),
        Value::Json(document) => document,
        Value::Absent => String::new(),
    }
}

enum Piece<'a> {
    Literal { text: &'a str, line: usize },
    Slot(Placeholder),
}

/// `text` split at its placeholders. `line` is the number of its first line.
fn pieces(text: &str, mut line: usize) -> Result<Vec<Piece<'_>>, TemplateIssue> {
    let mut found = Vec::new();
    let mut rest = text;
    while let Some((literal, after)) = rest.split_once(OPEN) {
        if !literal.is_empty() {
            found.push(Piece::Literal {
                text: literal,
                line,
            });
        }
        line += literal.matches('\n').count();
        let (name, after) = after
            .split_once(CLOSE)
            .ok_or(TemplateIssue::Unclosed { line })?;
        let placeholder = Placeholder::from_name(name.trim()).ok_or_else(|| {
            TemplateIssue::UnknownPlaceholder {
                line,
                name: quotable(name.trim()),
            }
        })?;
        found.push(Piece::Slot(placeholder));
        line += name.matches('\n').count();
        rest = after;
    }
    if !rest.is_empty() {
        found.push(Piece::Literal { text: rest, line });
    }
    Ok(found)
}

fn quotable(name: &str) -> Option<String> {
    let is_name = !name.is_empty()
        && name.len() <= MAX_QUOTED_NAME
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'));
    is_name.then(|| name.to_string())
}

/// Follows a JSON template to know whether a placeholder is inside a string.
#[derive(Clone, Copy, PartialEq, Eq)]
enum JsonState {
    Outside,
    InString,
    AfterBackslash,
    /// In a `\u` escape, with this many hex digits to come.
    UnicodeEscape(u8),
}

impl JsonState {
    /// The state after `character`, or `None` for an escape JSON does not have.
    /// The decoder passes over strings without checking their escapes, and an
    /// unfinished one would take in part of a value.
    fn after(self, character: char) -> Option<Self> {
        Some(match (self, character) {
            (Self::Outside, '"') => Self::InString,
            (Self::Outside, _) => Self::Outside,
            (Self::InString, '"') => Self::Outside,
            (Self::InString, '\\') => Self::AfterBackslash,
            (Self::InString, _) => Self::InString,
            (Self::AfterBackslash, 'u') => Self::UnicodeEscape(4),
            (Self::AfterBackslash, '"' | '\\' | '/' | 'b' | 'f' | 'n' | 'r' | 't') => {
                Self::InString
            }
            (Self::AfterBackslash, _) => return None,
            (Self::UnicodeEscape(left), _) if character.is_ascii_hexdigit() => match left {
                0 | 1 => Self::InString,
                more => Self::UnicodeEscape(more - 1),
            },
            (Self::UnicodeEscape(_), _) => return None,
        })
    }
}

fn json_parts(text: &str) -> Result<Vec<Part>, TemplateIssue> {
    let mut parts = Vec::new();
    let mut state = JsonState::Outside;
    // The template with a stand-in for each value. A value is always a whole
    // JSON value, or escaped text inside a string, so what is valid with the
    // stand-ins is valid with every value.
    let mut sample = String::with_capacity(text.len());
    for piece in pieces(text, 1)? {
        match piece {
            Piece::Literal { text, mut line } => {
                for character in text.chars() {
                    if state != JsonState::Outside && character.is_control() {
                        return Err(TemplateIssue::ControlCharacter { line });
                    }
                    state = state.after(character).ok_or(TemplateIssue::NotJson)?;
                    line += usize::from(character == '\n');
                }
                sample.push_str(text);
                parts.push(Part::Literal(text.to_string()));
            }
            Piece::Slot(placeholder) => {
                let (place, stand_in) = match state {
                    JsonState::Outside => (Place::JsonValue, "null"),
                    JsonState::InString => (Place::JsonString, ""),
                    // The escape would take in the value's first characters.
                    JsonState::AfterBackslash | JsonState::UnicodeEscape(_) => {
                        return Err(TemplateIssue::NotJson);
                    }
                };
                sample.push_str(stand_in);
                parts.push(Part::Slot(placeholder, place));
            }
        }
    }
    json::from_str::<IgnoredAny>(&sample).map_err(|_| TemplateIssue::NotJson)?;
    Ok(parts)
}

/// One `name=value` per line. The plugin encodes both sides and joins the
/// lines with `&`.
fn form_parts(text: &str) -> Result<Vec<Part>, TemplateIssue> {
    let mut parts = Vec::new();
    for (index, content) in text.lines().enumerate() {
        let line = index + 1;
        if content.trim().is_empty() {
            continue;
        }
        let (name, value) = content
            .split_once('=')
            .map(|(name, value)| (name.trim(), value))
            .filter(|(name, _)| !name.is_empty() && !name.contains(OPEN))
            .ok_or(TemplateIssue::FormLine { line })?;
        let separator = if parts.is_empty() { "" } else { "&" };
        parts.push(Part::Literal(format!(
            "{separator}{}=",
            form_component(name)
        )));
        for piece in pieces(value, line)? {
            parts.push(match piece {
                Piece::Literal { text, .. } => Part::Literal(form_component(text)),
                Piece::Slot(placeholder) => Part::Slot(placeholder, Place::Form),
            });
        }
    }
    Ok(parts)
}

/// The body to send for `request`.
pub fn build(
    request: &PluginNotificationRequest,
    content_type: ContentType,
    template: Option<&Template>,
) -> Result<String, BodyError> {
    if let Some(template) = template {
        return template.render(request);
    }
    match content_type {
        ContentType::Json => Ok(json::to_string(request)?),
        ContentType::Form => default_form(request),
        ContentType::Text => Ok(format!(
            "[{}] {}: {}",
            request.event_type.as_str(),
            request.summary_title,
            request.summary_message
        )),
    }
}

fn default_form(request: &PluginNotificationRequest) -> Result<String, BodyError> {
    let mut body = String::new();
    for field in FORM_FIELDS {
        let value = field.value(request)?;
        if value == Value::Absent {
            continue;
        }
        if !body.is_empty() {
            body.push('&');
        }
        body.push_str(field.name());
        body.push('=');
        body.push_str(&escaped(value, Place::Form)?);
    }
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use scryer_plugin_sdk::NotificationEventType;

    fn request(value: serde_json::Value) -> PluginNotificationRequest {
        serde_json::from_value(value).expect("a notification request")
    }

    fn sample() -> PluginNotificationRequest {
        request(serde_json::json!({
            "schema_version": 1,
            "event_type": "grab",
            "event_id": "evt-1",
            "summary_title": "Say \"hi\" \\ & more",
            "summary_message": "one\ntwo=é",
            "app": { "name": "Scryer", "version": "test" },
            "title": { "name": "Cinder Line", "facet": "tv", "year": 2008 }
        }))
    }

    fn render(text: &str, content_type: ContentType) -> String {
        let template = Template::parse(text, content_type).expect("a valid template");
        build(&sample(), content_type, Some(&template)).expect("a body")
    }

    fn refusal(text: &str, content_type: ContentType) -> TemplateIssue {
        Template::parse(text, content_type).expect_err("a refused template")
    }

    const EVENTS: [NotificationEventType; 31] = [
        NotificationEventType::Grab,
        NotificationEventType::Download,
        NotificationEventType::Upgrade,
        NotificationEventType::ImportComplete,
        NotificationEventType::ImportRejected,
        NotificationEventType::Rename,
        NotificationEventType::TitleAdded,
        NotificationEventType::TitleDeleted,
        NotificationEventType::FileDeleted,
        NotificationEventType::FileDeletedForUpgrade,
        NotificationEventType::FileRestored,
        NotificationEventType::PostProcessingCompleted,
        NotificationEventType::SubtitleDownloaded,
        NotificationEventType::SubtitleSearchFailed,
        NotificationEventType::MediaRequestSubmitted,
        NotificationEventType::MediaRequestApproved,
        NotificationEventType::MediaRequestRejected,
        NotificationEventType::MediaRequestCanceled,
        NotificationEventType::HealthIssue,
        NotificationEventType::HealthRestored,
        NotificationEventType::ApplicationUpdate,
        NotificationEventType::ManualInteractionRequired,
        NotificationEventType::TitleMoved,
        NotificationEventType::ListTitleAdded,
        NotificationEventType::ListRequestSubmitted,
        NotificationEventType::ListItemHeld,
        NotificationEventType::ListTitleLeft,
        NotificationEventType::ListSyncFailed,
        NotificationEventType::ListUnfollowed,
        NotificationEventType::LifecycleRuleNotified,
        NotificationEventType::Test,
    ];

    #[test]
    fn the_default_bodies_of_every_event_are_fixed_bytes() {
        for event in EVENTS {
            let mut request = request(serde_json::json!({
                "schema_version": 1,
                "event_type": "test",
                "event_id": "evt-1",
                "summary_title": "Title",
                "summary_message": "Message",
                "app": { "name": "Scryer", "version": "test" }
            }));
            request.event_type = event;
            let name = event.as_str();
            assert_eq!(
                build(&request, ContentType::Json, None).unwrap(),
                format!(
                    r#"{{"schema_version":1,"event_type":"{name}","event_id":"evt-1","is_test":false,"summary_title":"Title","summary_message":"Message","app":{{"name":"Scryer","version":"test"}}}}"#
                )
            );
            assert_eq!(
                build(&request, ContentType::Text, None).unwrap(),
                format!("[{name}] Title: Message")
            );
        }
    }

    #[test]
    fn the_default_json_keeps_its_member_order_and_escapes() {
        const TEXT: &str = "Caf\u{e9} \"Quote\" \\ a/b <i>&\t\u{1}\n\u{1f600}";
        let request = request(serde_json::json!({
            "schema_version": 1,
            "event_type": "test",
            "is_test": true,
            "summary_title": TEXT,
            "summary_message": TEXT,
            "app": { "name": "Scryer", "version": "test" }
        }));
        assert_eq!(
            build(&request, ContentType::Json, None).unwrap(),
            r#"{"schema_version":1,"event_type":"test","is_test":true,"summary_title":"Café \"Quote\" \\ a/b <i>&\t\u0001\n😀","summary_message":"Café \"Quote\" \\ a/b <i>&\t\u0001\n😀","app":{"name":"Scryer","version":"test"}}"#
        );
    }

    #[test]
    fn the_blocks_of_an_event_are_sent_in_their_order() {
        let request = request(serde_json::json!({
            "schema_version": 1,
            "event_type": "title_moved",
            "occurred_at": "2026-04-29T12:00:00Z",
            "severity": "warning",
            "summary_title": "Moved",
            "summary_message": "Moved.",
            "app": { "name": "Scryer", "version": "test" },
            "title": {
                "name": "Cinder Line", "facet": "tv", "year": 2008,
                "external_ids": { "tvdb_id": "1" }
            },
            "release": { "source_title": "Cinder.Line", "custom_scores": { "b": 2, "a": -1 } },
            "download": { "size_bytes": 5000000000i64 },
            "title_move": {
                "source_path": "/media/a/Cinder Line",
                "destination_path": "/media/b/Cinder Line",
                "completed_with_warnings": true
            }
        }));
        assert_eq!(
            build(&request, ContentType::Json, None).unwrap(),
            r#"{"schema_version":1,"event_type":"title_moved","occurred_at":"2026-04-29T12:00:00Z","severity":"warning","is_test":false,"summary_title":"Moved","summary_message":"Moved.","app":{"name":"Scryer","version":"test"},"title":{"name":"Cinder Line","facet":"tv","year":2008,"external_ids":{"tvdb_id":"1"}},"release":{"source_title":"Cinder.Line","custom_scores":{"a":-1,"b":2}},"download":{"size_bytes":5000000000},"title_move":{"source_path":"/media/a/Cinder Line","destination_path":"/media/b/Cinder Line","completed_with_warnings":true}}"#
        );
    }

    #[test]
    fn a_form_body_without_a_template_leaves_absent_fields_out() {
        let request = request(serde_json::json!({
            "schema_version": 1,
            "event_type": "test",
            "is_test": true,
            "summary_title": "A & B",
            "summary_message": "C",
            "app": { "name": "S", "version": "1" }
        }));
        assert_eq!(
            build(&request, ContentType::Form, None).unwrap(),
            "event_type=test&is_test=true&summary_title=A+%26+B&summary_message=C&payload=\
             %7B%22schema_version%22%3A1%2C%22event_type%22%3A%22test%22%2C%22is_test%22%3Atrue\
             %2C%22summary_title%22%3A%22A+%26+B%22%2C%22summary_message%22%3A%22C%22\
             %2C%22app%22%3A%7B%22name%22%3A%22S%22%2C%22version%22%3A%221%22%7D%7D"
        );
    }

    #[test]
    fn a_json_template_escapes_text_and_writes_whole_values() {
        assert_eq!(
            render(
                r#"{"t":"<{{summary_title}}>","m":{{ summary_message }},"y":{{title_year}},"test":{{is_test}},"none":{{health_code}},"empty":"{{health_code}}","year":"{{title_year}}"}"#,
                ContentType::Json
            ),
            r#"{"t":"<Say \"hi\" \\ & more>","m":"one\ntwo=é","y":2008,"test":false,"none":null,"empty":"","year":"2008"}"#
        );
    }

    #[test]
    fn the_payload_placeholder_is_the_default_body() {
        let default = build(&sample(), ContentType::Json, None).unwrap();
        assert_eq!(
            render(r#"{"event":{{payload}}}"#, ContentType::Json),
            format!(r#"{{"event":{default}}}"#)
        );
        let nested: serde_json::Value =
            serde_json::from_str(&render(r#"{"text":"{{payload}}"}"#, ContentType::Json)).unwrap();
        assert_eq!(nested["text"], default);
    }

    #[test]
    fn a_form_template_encodes_names_and_values() {
        assert_eq!(
            render(
                "title={{summary_title}}\r\n\n message text =[{{event_type}}] {{summary_message}}\nyear={{title_year}}",
                ContentType::Form
            ),
            "title=Say+%22hi%22+%5C+%26+more&message+text=%5Bgrab%5D+one%0Atwo%3D%C3%A9&year=2008"
        );
    }

    #[test]
    fn a_text_template_sends_values_as_they_are() {
        assert_eq!(
            render(
                "{{title_name}} ({{title_year}})\n{{summary_title}}{{health_code}}",
                ContentType::Text
            ),
            "Cinder Line (2008)\nSay \"hi\" \\ & more"
        );
    }

    #[test]
    fn unknown_and_unclosed_placeholders_are_refused_in_every_content_type() {
        for (content_type, before) in [
            (ContentType::Json, "{\n\"a\":\""),
            (ContentType::Form, "a=1\nb="),
            (ContentType::Text, "a\n"),
        ] {
            assert_eq!(
                refusal(&format!("{before}{{{{titel}}}}"), content_type),
                TemplateIssue::UnknownPlaceholder {
                    line: 2,
                    name: Some("titel".to_string())
                }
            );
            assert_eq!(
                refusal(&format!("{before}{{{{not a name}}}}"), content_type),
                TemplateIssue::UnknownPlaceholder {
                    line: 2,
                    name: None
                }
            );
            assert_eq!(
                refusal(&format!("{before}{{{{event_type"), content_type),
                TemplateIssue::Unclosed { line: 2 }
            );
        }
    }

    #[test]
    fn a_json_template_that_a_value_could_break_is_refused() {
        for text in [
            "",
            "{",
            r#"{"a":}"#,
            r#"{"a":1,}"#,
            r#"{"a":tru}"#,
            r#"{"a":1} x"#,
            r#"{"a":1{{title_year}}}"#,
            r#"{"a":{{title_year}}{{title_year}}}"#,
            r#"{ {{event_type}}:1}"#,
            r#"{"a":"\{{event_type}}"}"#,
            r#"{"a":"\u{{title_year}}0041"}"#,
            r#"{"a":"\u00{{title_year}}"}"#,
            r#"{"a":"\x"}"#,
        ] {
            assert_eq!(
                refusal(text, ContentType::Json),
                TemplateIssue::NotJson,
                "{text}"
            );
        }
        assert_eq!(
            refusal("{\"a\":\n\"x\ny\"}", ContentType::Json),
            TemplateIssue::ControlCharacter { line: 2 }
        );
    }

    #[test]
    fn a_json_template_keeps_its_own_escapes() {
        assert_eq!(
            render(
                r#"{"a":"\u00e9{{title_year}}\n\"{{event_type}}\\"}"#,
                ContentType::Json
            ),
            r#"{"a":"\u00e92008\n\"grab\\"}"#
        );
    }

    #[test]
    fn a_form_template_line_without_a_literal_name_is_refused() {
        for text in ["a=1\nnothing", "a=1\n=x", "a=1\n{{event_type}}=x"] {
            assert_eq!(
                refusal(text, ContentType::Form),
                TemplateIssue::FormLine { line: 2 }
            );
        }
    }

    #[test]
    fn templates_and_their_output_are_bounded() {
        assert_eq!(
            refusal(&"a".repeat(MAX_TEMPLATE_BYTES + 1), ContentType::Text),
            TemplateIssue::TooLong
        );
        assert_eq!(
            refusal(
                &"{{is_test}}".repeat(MAX_PLACEHOLDERS + 1),
                ContentType::Text
            ),
            TemplateIssue::TooManyPlaceholders
        );
        let mut request = sample();
        request.summary_message = "x".repeat(MAX_RENDERED_BYTES / 2);
        let template =
            Template::parse("{{summary_message}}{{summary_message}}", ContentType::Text).unwrap();
        assert_eq!(
            build(&request, ContentType::Text, Some(&template))
                .unwrap()
                .len(),
            MAX_RENDERED_BYTES
        );
        request.summary_message.push_str("xx");
        assert!(matches!(
            build(&request, ContentType::Text, Some(&template)),
            Err(BodyError::TooLarge)
        ));
    }

    #[test]
    fn the_readme_documents_every_placeholder_and_its_examples_work() {
        let readme = include_str!("../README.md");
        for placeholder in Placeholder::ALL {
            assert!(
                readme.contains(&format!("| `{}` |", placeholder.name())),
                "{}",
                placeholder.name()
            );
        }
        let examples: Vec<&str> = readme
            .split("```json\n")
            .skip(1)
            .filter_map(|after| after.split_once("\n```").map(|(example, _)| example))
            .collect();
        assert_eq!(examples.len(), 3);
        for example in examples {
            let body = render(example, ContentType::Json);
            serde_json::from_str::<serde_json::Value>(&body).expect("valid JSON");
        }
    }
}
