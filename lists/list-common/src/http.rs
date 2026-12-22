//! The one HTTP seam list plugins go through.
//!
//! Production code sends through [`HostHttp`], a single host-policy-checked
//! attempt. While a list is fetched the answer stays on the host and is read
//! in pieces; the other operations have no held payloads and get the answer
//! whole. Unit tests swap in the recorded double from the `testing` feature,
//! so handler logic runs natively against synthetic responses.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::io::{self, BufRead};

use scryer_plugin_pdk::HttpRequest;
use scryer_plugin_pdk::held::{self, HeldBody, HeldError, HeldHttpError, HeldPayload};
use scryer_plugin_pdk::json::Limits;
use scryer_plugin_pdk::runtime::{self, HostError};
use scryer_plugin_sdk::command::PluginListCommand;
use scryer_plugin_sdk::host::{PluginHttpRequest, PluginHttpResponse};
use scryer_plugin_sdk::{PluginError, PluginErrorCode};

use crate::error::{
    invalid_config, invalid_response, permanent, plugin_error, quota_exceeded, unavailable,
    with_debug,
};

/// The most of an answer that is ever in the plugin's memory at once: the
/// largest document the JSON decoder accepts.
const MAX_BODY_BYTES: usize = Limits::DEFAULT.max_bytes;

const TOO_LARGE: &str = "the provider response is too large";

/// An answer whose body may still be on the host.
#[derive(Debug)]
pub struct ListResponse {
    pub status: u16,
    pub headers: BTreeMap<String, String>,
    pub body: ListBody,
}

impl From<PluginHttpResponse> for ListResponse {
    fn from(response: PluginHttpResponse) -> Self {
        Self {
            status: response.status,
            headers: response.headers,
            body: ListBody::Bytes(response.body),
        }
    }
}

/// The body of a [`ListResponse`].
pub enum ListBody {
    /// On the host, read from there as it is needed.
    Held(HeldPayload),
    /// In the plugin's memory.
    Bytes(Vec<u8>),
}

/// The size and never the bytes, which hold a member's list.
impl fmt::Debug for ListBody {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Held(payload) => f.debug_tuple("Held").field(payload).finish(),
            Self::Bytes(bytes) => f.debug_tuple("Bytes").field(&bytes.len()).finish(),
        }
    }
}

impl ListBody {
    /// The whole body, for a decoder that needs it in one piece.
    pub fn read_all(&self) -> Result<Cow<'_, [u8]>, PluginError> {
        match self {
            Self::Held(payload) => payload
                .read_all(MAX_BODY_BYTES)
                .map(Cow::Owned)
                .map_err(body_error),
            Self::Bytes(bytes) => Ok(Cow::Borrowed(bytes)),
        }
    }

    /// The body as a stream that holds one piece of it at a time.
    pub fn reader(&self) -> Box<dyn BufRead + '_> {
        match self {
            Self::Held(payload) => Box::new(payload.reader()),
            Self::Bytes(bytes) => Box::new(bytes.as_slice()),
        }
    }
}

/// The host held the answer but did not hand it over.
fn body_error(error: HeldError) -> PluginError {
    let mapped = match error {
        HeldError::TooLarge(_) => permanent(TOO_LARGE),
        HeldError::NotAvailable
        | HeldError::UnknownPayload
        | HeldError::ReadOnly
        | HeldError::TooMany
        | HeldError::Incomplete => permanent("the provider response could not be read"),
    };
    with_debug(mapped, error)
}

/// The same for a parser that read [`ListBody::reader`], whose failures carry
/// the [`HeldError`] inside.
pub(crate) fn stream_error(error: &io::Error) -> PluginError {
    match error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<HeldError>())
    {
        Some(held) => body_error(*held),
        None => with_debug(
            permanent("the provider response could not be read"),
            error.kind(),
        ),
    }
}

pub trait ListHttp {
    fn send(
        &self,
        request: PluginHttpRequest,
    ) -> impl Future<Output = Result<ListResponse, PluginError>>;
}

/// Sends through the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostHttp {
    /// The answer stays on the host.
    Held,
    /// The answer comes back whole.
    Whole,
}

impl HostHttp {
    /// How the operation at hand gets its answers. The host holds payloads
    /// only while it fetches a list.
    #[must_use]
    pub fn for_command(command: &PluginListCommand) -> Self {
        match command {
            PluginListCommand::Fetch(_) => Self::Held,
            PluginListCommand::Account(_) | PluginListCommand::Health(_) => Self::Whole,
        }
    }
}

impl ListHttp for HostHttp {
    async fn send(&self, request: PluginHttpRequest) -> Result<ListResponse, PluginError> {
        let host = host_of(&request.url).unwrap_or_default();
        match self {
            Self::Held => send_held(request)
                .await
                .map_err(|error| held_transport_error(error, &host)),
            Self::Whole => runtime::http(request)
                .await
                .map(ListResponse::from)
                .map_err(|error| transport_error(error, &host)),
        }
    }
}

async fn send_held(request: PluginHttpRequest) -> Result<ListResponse, HeldHttpError> {
    let mut head = HttpRequest::new(request.url);
    if let Some(method) = request.method {
        head = head.with_method(method);
    }
    head.headers = request.headers;
    let response = held::http(&head, HeldBody::new().bytes(request.body), None).await?;
    Ok(ListResponse {
        status: response.status,
        headers: response.headers.into_iter().collect(),
        body: ListBody::Held(response.body),
    })
}

/// Map a transport failure (no HTTP status at all) onto a plugin error.
pub fn transport_error(error: HostError, host: &str) -> PluginError {
    let mapped = match error {
        HostError::ForbiddenOrigin => {
            invalid_config(format!("Scryer does not allow this plugin to reach {host}"))
        }
        HostError::InvalidRequest => invalid_config("the list URL is not a valid request"),
        HostError::ResponseTooLarge => permanent(TOO_LARGE),
        HostError::Cancelled => plugin_error(
            scryer_plugin_sdk::PluginErrorCode::Temporary,
            "the request was cancelled",
        ),
        HostError::Timeout | HostError::Capacity | HostError::Transport => {
            unavailable(format!("could not reach {host}"))
        }
    };
    with_debug(mapped, format_args!("{host}: {error}"))
}

/// The same for a request whose answer was to stay on the host.
fn held_transport_error(error: HeldHttpError, host: &str) -> PluginError {
    let mapped = match error {
        HeldHttpError::ForbiddenOrigin => {
            return transport_error(HostError::ForbiddenOrigin, host);
        }
        HeldHttpError::InvalidRequest => return transport_error(HostError::InvalidRequest, host),
        HeldHttpError::ResponseTooLarge(_) => {
            return transport_error(HostError::ResponseTooLarge, host);
        }
        HeldHttpError::Cancelled => return transport_error(HostError::Cancelled, host),
        HeldHttpError::Payload(error) => return body_error(error),
        HeldHttpError::RepeatedPayload | HeldHttpError::RequestTooLarge { .. } => {
            permanent("the request for this list could not be sent")
        }
        HeldHttpError::QuotaRefused => {
            quota_exceeded("the request limit for this provider is reached", None)
        }
        HeldHttpError::RouteUnavailable | HeldHttpError::RedirectFailed => plugin_error(
            PluginErrorCode::Temporary,
            format!("the request to {host} could not be completed"),
        ),
        HeldHttpError::Timeout | HeldHttpError::Capacity | HeldHttpError::Transport => {
            unavailable(format!("could not reach {host}"))
        }
    };
    with_debug(mapped, format_args!("{host}: {error}"))
}

/// A GET request with the headers every list plugin sends.
pub fn get(url: impl Into<String>, user_agent: &str, accept: &str) -> PluginHttpRequest {
    let mut request = PluginHttpRequest {
        url: url.into(),
        method: Some("GET".to_string()),
        headers: Default::default(),
        body: Vec::new(),
    };
    request
        .headers
        .insert("User-Agent".to_string(), user_agent.to_string());
    request
        .headers
        .insert("Accept".to_string(), accept.to_string());
    request
}

/// Case-insensitive response header lookup.
pub fn header<'a>(response: &'a ListResponse, name: &str) -> Option<&'a str> {
    response
        .headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

/// The whole body as text, with invalid UTF-8 replaced.
pub fn body_text(response: &ListResponse) -> Result<String, PluginError> {
    Ok(String::from_utf8_lossy(&response.body.read_all()?).into_owned())
}

/// Decode a JSON body; a body that is not JSON is an unreadable answer
/// (`invalid_response`), which the host does not retry as transient.
pub fn json_body(response: &ListResponse) -> Result<serde_json::Value, PluginError> {
    json_bytes(&response.body.read_all()?)
}

/// [`json_body`] of a body already read.
pub fn json_bytes(body: &[u8]) -> Result<serde_json::Value, PluginError> {
    scryer_plugin_pdk::json::from_slice(body)
        .map_err(|error| invalid_response(format_args!("the response is not valid JSON: {error}")))
}

/// The lowercase host of an absolute http(s) URL.
pub fn host_of(url: &str) -> Option<String> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let authority = authority.rsplit('@').next()?;
    let host = if let Some(bracketed) = authority.strip_prefix('[') {
        bracketed.split(']').next()?
    } else {
        authority.split(':').next()?
    };
    (!host.is_empty()).then(|| host.to_ascii_lowercase())
}

/// Percent-encode one query or path component.
pub fn encode_component(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(byte as char)
            }
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_of_handles_ports_userinfo_and_ipv6() {
        assert_eq!(
            host_of("https://Feeds.Example.test/a?b").as_deref(),
            Some("feeds.example.test")
        );
        assert_eq!(
            host_of("http://user@lists.example.test:8080/x").as_deref(),
            Some("lists.example.test")
        );
        assert_eq!(host_of("http://[::1]:9000/feed").as_deref(), Some("::1"));
        assert_eq!(host_of("ftp://example.test/"), None);
        assert_eq!(host_of("https:///path"), None);
    }

    #[test]
    fn encode_component_escapes_reserved_bytes() {
        assert_eq!(encode_component("a b/c&d"), "a%20b%2Fc%26d");
        assert_eq!(encode_component("plain-1.2_~"), "plain-1.2_~");
    }

    #[test]
    fn forbidden_origin_names_the_host() {
        let error = transport_error(HostError::ForbiddenOrigin, "feeds.example.test");
        assert_eq!(
            error.code,
            scryer_plugin_sdk::PluginErrorCode::InvalidConfig
        );
        assert!(error.public_message.contains("feeds.example.test"));
        let timeout = transport_error(HostError::Timeout, "x");
        assert_eq!(
            timeout.code,
            scryer_plugin_sdk::PluginErrorCode::UpstreamUnavailable
        );
        assert!(
            timeout
                .debug_message
                .is_some_and(|debug| debug.starts_with("x: "))
        );
    }

    #[test]
    fn a_body_that_is_not_json_is_an_invalid_response() {
        let response = ListResponse {
            status: 200,
            headers: Default::default(),
            body: ListBody::Bytes(b"<html>".to_vec()),
        };
        let error = json_body(&response).unwrap_err();
        assert_eq!(
            error.code,
            scryer_plugin_sdk::PluginErrorCode::from(
                scryer_plugin_pdk::error::codes::INVALID_RESPONSE
            )
        );
        assert!(!error.public_message.contains("html"));
    }

    #[test]
    fn a_held_answer_fails_with_the_codes_of_a_whole_one() {
        for (held, whole) in [
            (HeldHttpError::ForbiddenOrigin, HostError::ForbiddenOrigin),
            (HeldHttpError::InvalidRequest, HostError::InvalidRequest),
            (
                HeldHttpError::ResponseTooLarge(1),
                HostError::ResponseTooLarge,
            ),
            (HeldHttpError::Cancelled, HostError::Cancelled),
            (HeldHttpError::Timeout, HostError::Timeout),
            (HeldHttpError::Capacity, HostError::Capacity),
            (HeldHttpError::Transport, HostError::Transport),
        ] {
            let held = held_transport_error(held, "x");
            let whole = transport_error(whole, "x");
            assert_eq!(held.code, whole.code);
            assert_eq!(held.public_message, whole.public_message);
        }
        assert_eq!(
            held_transport_error(HeldHttpError::QuotaRefused, "x").code,
            PluginErrorCode::from(scryer_plugin_pdk::error::codes::QUOTA_EXCEEDED)
        );
        for cause in [
            HeldHttpError::RouteUnavailable,
            HeldHttpError::RedirectFailed,
        ] {
            assert_eq!(
                held_transport_error(cause, "x").code,
                PluginErrorCode::Temporary
            );
        }
        let too_large = held_transport_error(HeldError::TooLarge(9).into(), "x");
        assert_eq!(too_large.public_message, TOO_LARGE);
        assert_eq!(
            stream_error(&HeldError::TooLarge(9).into()).public_message,
            TOO_LARGE
        );
    }
}
