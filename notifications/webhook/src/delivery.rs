//! What became of a request, as a typed error.
//!
//! An error says the status, the media type and the length of an answer. It
//! never carries the answer's body, and a URL in it has its secrets removed.

use scryer_plugin_pdk::error::{plugin_error_from, redact_secrets};
use scryer_plugin_pdk::{
    Error, HttpResponse, PluginError, PluginErrorCode, codes, json, plugin_error,
};

use crate::body::{BodyError, MAX_RENDERED_BYTES};
use crate::signing::ClockBeforeEpoch;

/// The longest debug text of a transport failure, in bytes.
const MAX_DEBUG_BYTES: usize = 512;
/// The longest delay believed: a week.
const MAX_RETRY_AFTER_SECONDS: i64 = 7 * 24 * 60 * 60;

/// How the endpoint turned a notification down.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Refusal {
    Unauthorized,
    NotFound,
    Gone,
    TimedOut,
    RateLimited,
    ServerError,
    Rejected,
    /// An answer below 400 that is not an accepted one.
    NotAccepted,
}

impl Refusal {
    fn of(status: u16) -> Self {
        match status {
            401 | 403 => Self::Unauthorized,
            404 => Self::NotFound,
            408 => Self::TimedOut,
            410 => Self::Gone,
            429 => Self::RateLimited,
            500.. => Self::ServerError,
            400..=499 => Self::Rejected,
            0..=399 => Self::NotAccepted,
        }
    }

    fn code(self) -> PluginErrorCode {
        match self {
            Self::Unauthorized => PluginErrorCode::AuthFailed,
            Self::NotFound | Self::Gone => PluginErrorCode::from(codes::ENDPOINT_NOT_FOUND),
            Self::TimedOut => PluginErrorCode::Temporary,
            Self::RateLimited => PluginErrorCode::RateLimited,
            Self::ServerError => PluginErrorCode::UpstreamUnavailable,
            Self::Rejected | Self::NotAccepted => PluginErrorCode::Permanent,
        }
    }

    fn sentence(self) -> &'static str {
        match self {
            Self::Unauthorized => "the webhook endpoint rejected the request as unauthorized",
            Self::NotFound => "the configured webhook URL does not exist",
            Self::Gone => "the configured webhook URL is no longer in use",
            Self::TimedOut => "the webhook endpoint gave up waiting for the request",
            Self::RateLimited => "the webhook endpoint is rate limiting requests",
            Self::ServerError => "the webhook endpoint answered with a server error",
            Self::Rejected => "the webhook endpoint refused the notification",
            Self::NotAccepted => "the webhook endpoint answered with a status that is not accepted",
        }
    }

    /// Whether a `Retry-After` beside this refusal says when to come back.
    fn may_name_a_delay(self) -> bool {
        match self {
            Self::RateLimited | Self::ServerError => true,
            Self::Unauthorized
            | Self::NotFound
            | Self::Gone
            | Self::TimedOut
            | Self::Rejected
            | Self::NotAccepted => false,
        }
    }
}

/// The error for an answer that does not count as delivered.
pub fn refused(response: &HttpResponse) -> PluginError {
    let headers = response.headers();
    let retry_after = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("retry-after"))
        .map(|(_, value)| value.as_str());
    refusal_error(
        response.status_code(),
        retry_after,
        json::content_type(headers),
        response.body_bytes().len(),
    )
}

fn refusal_error(
    status: u16,
    retry_after: Option<&str>,
    content_type: Option<&str>,
    body_bytes: usize,
) -> PluginError {
    let refusal = Refusal::of(status);
    let mut builder = plugin_error(
        refusal.code(),
        format!("{} (HTTP {status})", refusal.sentence()),
    )
    .debug(json::describe_answer(status, content_type, body_bytes));
    if refusal.may_name_a_delay()
        && let Some(seconds) = retry_after_seconds(retry_after)
    {
        builder = builder.retry_after_seconds(seconds);
    }
    builder.build()
}

/// A `Retry-After` in delta-seconds, rounded up to at least one second. A date
/// is not read.
fn retry_after_seconds(value: Option<&str>) -> Option<i64> {
    value
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
        .map(|seconds| (seconds.ceil() as i64).clamp(1, MAX_RETRY_AFTER_SECONDS))
}

/// The error for a request that got no HTTP answer.
pub fn unanswered(error: &Error) -> PluginError {
    let mut error = plugin_error_from(error);
    error.public_message = bounded(redact_secrets(&error.public_message));
    error.debug_message = error
        .debug_message
        .map(|debug| bounded(redact_secrets(&debug)));
    error
}

/// The error for a notification whose body could not be written.
pub fn unwritable(error: BodyError) -> PluginError {
    match error {
        BodyError::TooLarge => plugin_error(
            PluginErrorCode::Permanent,
            format!("the webhook body would be larger than {MAX_RENDERED_BYTES} bytes"),
        )
        .build(),
        BodyError::Json(error) => plugin_error(
            PluginErrorCode::Permanent,
            "the webhook payload could not be built",
        )
        .debug(error)
        .build(),
    }
}

/// The error for a request that could not be dated, and so not signed.
pub fn undated(_: ClockBeforeEpoch) -> PluginError {
    plugin_error(
        PluginErrorCode::Temporary,
        "the request could not be signed because the system clock is set before 1970",
    )
    .build()
}

fn bounded(mut text: String) -> String {
    text.truncate(text.floor_char_boundary(MAX_DEBUG_BYTES));
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use scryer_plugin_pdk::runtime::HostError;

    #[test]
    fn each_status_has_its_error_and_says_only_status_type_and_length() {
        for (status, code, sentence) in [
            (
                302,
                PluginErrorCode::Permanent,
                "the webhook endpoint answered with a status that is not accepted (HTTP 302)",
            ),
            (
                400,
                PluginErrorCode::Permanent,
                "the webhook endpoint refused the notification (HTTP 400)",
            ),
            (
                401,
                PluginErrorCode::AuthFailed,
                "the webhook endpoint rejected the request as unauthorized (HTTP 401)",
            ),
            (
                403,
                PluginErrorCode::AuthFailed,
                "the webhook endpoint rejected the request as unauthorized (HTTP 403)",
            ),
            (
                404,
                PluginErrorCode::from(codes::ENDPOINT_NOT_FOUND),
                "the configured webhook URL does not exist (HTTP 404)",
            ),
            (
                408,
                PluginErrorCode::Temporary,
                "the webhook endpoint gave up waiting for the request (HTTP 408)",
            ),
            (
                410,
                PluginErrorCode::from(codes::ENDPOINT_NOT_FOUND),
                "the configured webhook URL is no longer in use (HTTP 410)",
            ),
            (
                429,
                PluginErrorCode::RateLimited,
                "the webhook endpoint is rate limiting requests (HTTP 429)",
            ),
            (
                503,
                PluginErrorCode::UpstreamUnavailable,
                "the webhook endpoint answered with a server error (HTTP 503)",
            ),
        ] {
            let error = refusal_error(status, None, Some("text/html; charset=utf-8"), 512);
            assert_eq!(error.code, code, "{status}");
            assert_eq!(error.public_message, sentence);
            assert_eq!(
                error.debug_message,
                Some(format!("HTTP {status}, content type text/html, 512 bytes"))
            );
            assert_eq!(error.retry_after_seconds, None);
        }
    }

    #[test]
    fn a_delay_is_carried_where_it_means_one() {
        for (status, header, seconds) in [
            (429, Some(" 12 "), Some(12)),
            (429, Some("0"), Some(1)),
            (429, Some("1.2"), Some(2)),
            (429, Some("1e300"), Some(MAX_RETRY_AFTER_SECONDS)),
            (429, Some("-1"), None),
            (429, Some("Wed, 21 Oct 2026 07:28:00 GMT"), None),
            (429, None, None),
            (503, Some("30"), Some(30)),
            (400, Some("30"), None),
        ] {
            assert_eq!(
                refusal_error(status, header, None, 0).retry_after_seconds,
                seconds,
                "{status} {header:?}"
            );
        }
    }

    #[test]
    fn a_request_without_an_answer_keeps_its_cause_and_no_url_secret() {
        for (cause, code) in [
            (HostError::Timeout, PluginErrorCode::Temporary),
            (HostError::Transport, PluginErrorCode::UpstreamUnavailable),
        ] {
            let error = Error::new(cause).context(format!(
                "https://user:synthetic-pass@a.invalid/x?key=synthetic-key {}",
                "é".repeat(MAX_DEBUG_BYTES)
            ));
            let error = unanswered(&error);
            assert_eq!(error.code, code);
            let shown = format!("{error:?}");
            assert!(!shown.contains("synthetic-pass"), "{shown}");
            assert!(!shown.contains("synthetic-key"), "{shown}");
            assert!(
                error
                    .debug_message
                    .is_some_and(|debug| debug.len() <= MAX_DEBUG_BYTES)
            );
        }
    }
}
