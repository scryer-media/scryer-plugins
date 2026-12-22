use std::error::Error as StdError;
use std::fmt;

/// Why a JSON decode or encode failed. Closed: match it exhaustively.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum JsonErrorKind {
    /// The input is not syntactically valid JSON, including trailing
    /// characters after the value.
    Syntax,
    /// The input ended before the value was complete.
    UnexpectedEnd,
    /// Valid JSON that does not fit the target type: wrong type, missing or
    /// duplicate field, unknown variant, number out of range.
    Data,
    /// The input is larger than [`Limits::max_bytes`](crate::json::Limits::max_bytes).
    /// Checked before parsing.
    TooLarge,
    /// Arrays and objects nest deeper than
    /// [`Limits::max_depth`](crate::json::Limits::max_depth).
    TooDeep,
    /// The input is not valid UTF-8. Plugin decodes do not return it: byte
    /// input that is not UTF-8 goes to the legacy decoder, which reports a
    /// bad byte inside a decoded string as [`Self::Syntax`].
    InvalidUtf8,
    /// Reading or writing the underlying stream failed.
    Io,
}

impl JsonErrorKind {
    fn describe(self) -> &'static str {
        match self {
            Self::Syntax => "invalid JSON syntax",
            Self::UnexpectedEnd => "JSON input ended early",
            Self::Data => "JSON does not match the expected shape",
            Self::TooLarge => "JSON input is larger than the limit",
            Self::TooDeep => "JSON nests deeper than the limit",
            Self::InvalidUtf8 => "JSON input is not valid UTF-8",
            Self::Io => "JSON stream I/O failed",
        }
    }
}

/// A failed JSON decode or encode.
///
/// Branch on [`kind`](Self::kind). Position and limit facts have their own
/// accessors; `Display` is for logs and people only.
///
/// An answer can hold a session token or a key, so nothing here holds or
/// prints any part of the input: `Display` and `Debug` give the cause, the
/// position and what the type expected, and [`source`](StdError::source) is
/// always `None` because the parsers' own errors quote the input.
pub struct JsonError {
    kind: JsonErrorKind,
    line: Option<usize>,
    column: Option<usize>,
    offset: Option<usize>,
    limit: Option<usize>,
    actual: Option<usize>,
    /// What the parser said, without any part of the input.
    detail: Option<String>,
}

impl JsonError {
    fn bare(kind: JsonErrorKind) -> Self {
        Self {
            kind,
            line: None,
            column: None,
            offset: None,
            limit: None,
            actual: None,
            detail: None,
        }
    }

    /// The cause. Closed enum; match it exhaustively.
    pub fn kind(&self) -> JsonErrorKind {
        self.kind
    }

    /// One-based line of the error, when the parser reported one.
    pub fn line(&self) -> Option<usize> {
        self.line
    }

    /// One-based column of the error, when the parser reported one.
    pub fn column(&self) -> Option<usize> {
        self.column
    }

    /// Byte offset of the error from the start of the input, when known.
    pub fn offset(&self) -> Option<usize> {
        self.offset
    }

    /// The bound that was exceeded, for [`JsonErrorKind::TooLarge`]
    /// (bytes) and [`JsonErrorKind::TooDeep`] (levels).
    pub fn limit(&self) -> Option<usize> {
        self.limit
    }

    /// The input size in bytes, for [`JsonErrorKind::TooLarge`].
    pub fn actual(&self) -> Option<usize> {
        self.actual
    }

    pub(crate) fn too_large(actual: usize, limit: usize) -> Self {
        Self {
            limit: Some(limit),
            actual: Some(actual),
            ..Self::bare(JsonErrorKind::TooLarge)
        }
    }

    pub(crate) fn too_deep(limit: usize, line: Option<usize>, column: Option<usize>) -> Self {
        Self {
            limit: Some(limit),
            line,
            column,
            ..Self::bare(JsonErrorKind::TooDeep)
        }
    }

    /// The one conversion from a `sonic-rs` error.
    pub(crate) fn from_sonic(error: sonic_rs::Error) -> Self {
        let kind = match error.classify() {
            sonic_rs::error::Category::Syntax => JsonErrorKind::Syntax,
            sonic_rs::error::Category::Eof => JsonErrorKind::UnexpectedEnd,
            sonic_rs::error::Category::Io => JsonErrorKind::Io,
            sonic_rs::error::Category::TypeUnmatched | sonic_rs::error::Category::NotFound => {
                JsonErrorKind::Data
            }
            // `Category` is `#[non_exhaustive]`. A category added upstream is
            // reported as a data error until it is mapped here.
            _ => JsonErrorKind::Data,
        };
        let line = non_zero(error.line());
        let column = if line.is_some() {
            non_zero(error.column())
        } else {
            None
        };
        Self {
            line,
            column,
            offset: line.map(|_| error.offset()),
            detail: safe_detail(kind, &error.to_string()),
            ..Self::bare(kind)
        }
    }

    /// The one conversion from a `serde_json` error.
    pub(crate) fn from_serde_json(error: serde_json::Error) -> Self {
        let kind = match error.classify() {
            serde_json::error::Category::Syntax => JsonErrorKind::Syntax,
            serde_json::error::Category::Eof => JsonErrorKind::UnexpectedEnd,
            serde_json::error::Category::Data => JsonErrorKind::Data,
            serde_json::error::Category::Io => JsonErrorKind::Io,
        };
        let line = non_zero(error.line());
        let column = if line.is_some() {
            non_zero(error.column())
        } else {
            None
        };
        Self {
            line,
            column,
            detail: safe_detail(kind, &error.to_string()),
            ..Self::bare(kind)
        }
    }
}

/// The part of a parser's error text that holds nothing of the input.
///
/// Syntax and end-of-input causes are fixed texts; `sonic-rs` follows them
/// with an excerpt of the input from the second line on, which is dropped.
/// Data errors are worded by `serde`, whose texts quote the offending value,
/// and by plugins' own decoders, which may: only what the Rust type
/// contributes is kept from the forms known here, and any other text is
/// dropped.
fn safe_detail(kind: JsonErrorKind, text: &str) -> Option<String> {
    match kind {
        JsonErrorKind::Syntax | JsonErrorKind::UnexpectedEnd => text
            .lines()
            .next()
            .map(|line| without_position(line).to_owned()),
        JsonErrorKind::Data => safe_data_detail(text),
        JsonErrorKind::TooLarge
        | JsonErrorKind::TooDeep
        | JsonErrorKind::InvalidUtf8
        | JsonErrorKind::Io => None,
    }
    .filter(|detail| !detail.is_empty())
}

fn safe_data_detail(text: &str) -> Option<String> {
    for label in ["invalid type: ", "invalid value: "] {
        if let Some(rest) = text.strip_prefix(label) {
            let (found, expected) = skip_unexpected(rest)?;
            return Some(format!("{label}{found}, expected {}", type_text(expected)));
        }
    }
    if let Some(rest) = text.strip_prefix("invalid length ") {
        let (_, expected) = rest.split_once(", expected ")?;
        return Some(format!("invalid length, expected {}", type_text(expected)));
    }
    // The name comes from the Rust type.
    for label in ["missing field `", "duplicate field `"] {
        if let Some(rest) = text.strip_prefix(label) {
            let (name, _) = rest.split_once('`')?;
            return Some(format!("{label}{name}`"));
        }
    }
    // The name comes from the input.
    for label in ["unknown variant", "unknown field"] {
        if text.starts_with(label) {
            return Some(label.to_owned());
        }
    }
    None
}

/// Splits what `serde` says it found into its kind, without the value, and the
/// text after `, expected `.
fn skip_unexpected(text: &str) -> Option<(&'static str, &str)> {
    const FOLLOWED_BY: &str = ", expected ";
    // A string is quoted and escaped as Rust source.
    if let Some(quoted) = text.strip_prefix("string \"") {
        let mut escaped = false;
        let end = quoted.find(|character| {
            let closes = character == '"' && !escaped;
            escaped = character == '\\' && !escaped;
            closes
        })?;
        let expected = quoted.get(end + 1..)?.strip_prefix(FOLLOWED_BY)?;
        return Some(("string", expected));
    }
    for (found, opening) in [
        ("boolean", "boolean `"),
        ("integer", "integer `"),
        ("floating point", "floating point `"),
    ] {
        if let Some(value) = text.strip_prefix(opening) {
            let (_, rest) = value.split_once('`')?;
            return Some((found, rest.strip_prefix(FOLLOWED_BY)?));
        }
    }
    ["null", "map", "sequence", "unit value", "Option value"]
        .into_iter()
        .find_map(|found| {
            let expected = text.strip_prefix(found)?.strip_prefix(FOLLOWED_BY)?;
            Some((found, expected))
        })
}

/// The expectation a type wrote, without the position the parser adds.
fn type_text(text: &str) -> &str {
    without_position(text.lines().next().unwrap_or_default())
}

/// `text` without the ` at line L column C` a parser appends; the error
/// prints its own.
fn without_position(text: &str) -> &str {
    text.split_once(" at line ").map_or(text, |(text, _)| text)
}

fn non_zero(value: usize) -> Option<usize> {
    (value != 0).then_some(value)
}

impl fmt::Display for JsonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.kind.describe())?;
        match self.kind {
            JsonErrorKind::TooLarge => {
                if let (Some(actual), Some(limit)) = (self.actual, self.limit) {
                    write!(f, " ({actual} bytes, limit {limit})")?;
                }
            }
            JsonErrorKind::TooDeep => {
                if let Some(limit) = self.limit {
                    write!(f, " (limit {limit} levels)")?;
                }
            }
            JsonErrorKind::Syntax
            | JsonErrorKind::UnexpectedEnd
            | JsonErrorKind::Data
            | JsonErrorKind::InvalidUtf8
            | JsonErrorKind::Io => {}
        }
        match (self.line, self.column, self.offset) {
            (Some(line), Some(column), _) => write!(f, " at line {line} column {column}")?,
            (_, _, Some(offset)) => write!(f, " at byte {offset}")?,
            _ => {}
        }
        if let Some(detail) = &self.detail {
            write!(f, ": {detail}")?;
        }
        Ok(())
    }
}

impl fmt::Debug for JsonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JsonError")
            .field("kind", &self.kind)
            .field("line", &self.line)
            .field("column", &self.column)
            .field("offset", &self.offset)
            .field("limit", &self.limit)
            .field("actual", &self.actual)
            .field("detail", &self.detail)
            .finish()
    }
}

impl StdError for JsonError {}

/// For a value already decoded by `serde_json`, whose own errors quote it.
impl From<serde_json::Error> for JsonError {
    fn from(error: serde_json::Error) -> Self {
        Self::from_serde_json(error)
    }
}
