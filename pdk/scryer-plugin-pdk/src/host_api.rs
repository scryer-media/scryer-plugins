//! The guest-facing convenience API over Scryer's host services.
//!
//! `HttpRequest`, `HttpResponse`, `Error`, `FnResult`, and the [`config`],
//! [`var`] and [`http`] modules are what a plugin body actually calls; each one
//! routes through [`crate::host`], which is the only door to the host that
//! exists. Every name here is re-exported from the crate root, so plugins say
//! `scryer_plugin_pdk::{config, http, var, HttpRequest}` and never name this
//! module.
//!
//! The shapes are deliberately narrow and deliberately stable. They were
//! settled when the first-party plugins were ported and they have not moved
//! since: `config::get` returns `Result<Option<String>>` so a caller can tell a
//! host failure from an unset optional setting, `var` is a typed JSON helper
//! over plugin state, and `http::request` takes a built request plus an
//! optional body. Changing any of these signatures is a breaking change for
//! every plugin in the fleet.

use std::collections::BTreeMap;

pub use anyhow::Error;

use crate::PluginHttpRequest;
use crate::host;

pub type FnResult<T> = Result<T, Error>;

#[derive(Debug, Clone)]
pub struct HttpRequest {
    url: String,
    method: Option<String>,
    pub headers: BTreeMap<String, String>,
}

impl HttpRequest {
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            method: None,
            headers: BTreeMap::new(),
        }
    }

    pub fn with_method(mut self, method: impl Into<String>) -> Self {
        self.method = Some(method.into());
        self
    }

    pub fn with_header(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.insert(key.into(), value.into());
        self
    }
}

#[derive(Debug, Clone)]
pub struct HttpResponse {
    status: u16,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

impl HttpResponse {
    pub fn status_code(&self) -> u16 {
        self.status
    }

    /// A copy of the body. Prefer [`Self::body_bytes`] to read it and
    /// [`Self::into_body`] to keep it; neither copies.
    pub fn body(&self) -> Vec<u8> {
        self.body.clone()
    }

    /// The body, borrowed.
    pub fn body_bytes(&self) -> &[u8] {
        &self.body
    }

    /// The length of the body in bytes, as received.
    pub fn body_len(&self) -> usize {
        self.body.len()
    }

    /// The body itself, giving up the rest of the response.
    pub fn into_body(self) -> Vec<u8> {
        self.body
    }

    /// Decode the body as JSON, without copying it.
    ///
    /// A failure is a [`JsonError`](crate::JsonError), which names the cause
    /// and the position and never repeats the body.
    pub fn json<T: serde::de::DeserializeOwned>(&self) -> FnResult<T> {
        Ok(crate::json::from_slice(self.body_bytes())?)
    }

    pub fn headers(&self) -> &BTreeMap<String, String> {
        &self.headers
    }

    pub fn header(&self, name: impl AsRef<str>) -> Option<&str> {
        self.headers.get(name.as_ref()).map(String::as_str)
    }

    /// `Ok(self)` for a status below 400, else a
    /// [`crate::error::HttpStatusError`] carrying the status and any
    /// `Retry-After`, which the PDK reports as `RateLimited` (429) or
    /// `UpstreamUnavailable` (5xx).
    pub fn error_for_status(self) -> FnResult<Self> {
        let retry_after = self
            .headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("retry-after"))
            .map(|(_, value)| value.as_str());
        crate::error::check_http_status(self.status, retry_after)?;
        Ok(self)
    }
}

pub mod config {
    use super::FnResult;

    /// Return one descriptor-bound configuration value.
    ///
    /// The `Result<Option<String>>` shape is deliberate: a caller can either
    /// propagate a host failure or treat the value as a missing optional
    /// setting.
    pub fn get(key: impl Into<String>) -> FnResult<Option<String>> {
        // Two component contracts reach configuration by different imports, so
        // the discriminator is which one this instance actually has, not what
        // it was compiled for: both are `wasm32-wasip2`. A family component's
        // entry macro installs the `scryer:host/services` transport, an
        // indexer component's publishes its own world's `config-get`, and both
        // happen before any plugin code runs. Neither branch may *name* the
        // other world's import, or every component would carry an import its
        // host does not serve; see `component::install_config_get`.
        if super::host::host_call_installed() {
            return Ok(super::host::config_get(key)?);
        }
        if let Some(config_get) = crate::runtime::installed_config_get() {
            return Ok(config_get(&key.into()));
        }
        Ok(super::host::config_get(key)?)
    }
}

/// Typed persistent state, as a small JSON-encoded key/value helper.
pub mod var {
    use super::{FnResult, host};

    pub fn get<T>(key: impl Into<String>) -> FnResult<Option<T>>
    where
        T: serde::de::DeserializeOwned,
    {
        host::state_get(key)?
            .map(|value| decode(&value))
            .transpose()
    }

    pub fn set<T>(key: impl Into<String>, value: T) -> FnResult<()>
    where
        T: serde::Serialize,
    {
        let _ = host::state_set(key, encode(&value)?)?;
        Ok(())
    }

    pub fn remove(key: impl Into<String>) -> FnResult<()> {
        let _ = host::state_delete(key)?;
        Ok(())
    }

    /// The stored form. Released plugins have written it, so it is API.
    pub(super) fn decode<T: serde::de::DeserializeOwned>(value: &[u8]) -> FnResult<T> {
        Ok(crate::json::from_slice(value)?)
    }

    pub(super) fn encode<T: serde::Serialize>(value: &T) -> FnResult<Vec<u8>> {
        Ok(crate::json::to_vec(value)?)
    }
}

pub mod http {
    use super::{FnResult, HttpRequest, HttpResponse, PluginHttpRequest, host};
    use crate::PluginHttpResponse;

    /// Execute an HTTP request through Scryer's descriptor-scoped egress host.
    ///
    /// A `Vec<u8>` or `String` body is moved, not copied, and is released
    /// before the host runs the request. Use [`request_with_body`] for a body
    /// that may be sent again.
    pub fn request<T: Into<Vec<u8>>>(
        request: &HttpRequest,
        body: Option<T>,
    ) -> FnResult<HttpResponse> {
        let mut sent = head(request);
        sent.body = body.map(Into::into).unwrap_or_default();
        Ok(host::http(sent)?.into())
    }

    /// [`request`] with a body the caller keeps, for a request that may be
    /// sent again. The body is not cloned.
    pub fn request_with_body(request: &HttpRequest, body: &[u8]) -> FnResult<HttpResponse> {
        Ok(host::http_with_body(head(request), body)?.into())
    }

    pub(crate) fn head(request: &HttpRequest) -> PluginHttpRequest {
        PluginHttpRequest {
            url: request.url.clone(),
            method: request.method.clone(),
            headers: request.headers.clone(),
            body: Vec::new(),
        }
    }

    impl From<PluginHttpResponse> for HttpResponse {
        fn from(response: PluginHttpResponse) -> Self {
            Self {
                status: response.status,
                headers: response.headers,
                body: response.body,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_builder_preserves_source_shape() {
        let request = HttpRequest::new("https://downloader.example/api")
            .with_method("POST")
            .with_header("X-Test", "one");
        assert_eq!(request.method.as_deref(), Some("POST"));
        assert_eq!(request.headers.get("X-Test"), Some(&"one".to_string()));
    }

    #[test]
    fn error_for_status_passes_success_and_types_failures() {
        let response = |status: u16| HttpResponse {
            status,
            headers: BTreeMap::from([("Retry-After".to_string(), "9".to_string())]),
            body: Vec::new(),
        };
        assert_eq!(response(200).error_for_status().unwrap().status_code(), 200);
        let error = response(429).error_for_status().unwrap_err();
        let status = error
            .downcast_ref::<crate::error::HttpStatusError>()
            .expect("a typed status error");
        assert_eq!(status.status, 429);
        assert_eq!(status.retry_after_seconds, Some(9));
    }

    #[test]
    fn config_get_preserves_result_shape() {
        let _result: FnResult<Option<String>> = config::get("base_url");
    }

    #[test]
    fn var_preserves_result_shapes() {
        let _get: FnResult<Option<String>> = var::get("key");
        let _set: FnResult<()> = var::set("key", "value");
        let _remove: FnResult<()> = var::remove("key");
    }

    #[derive(Debug, PartialEq, serde::Serialize, serde::Deserialize)]
    struct Stored {
        token: String,
        expires_at: u64,
        ratio: f64,
        #[serde(default)]
        note: Option<String>,
    }

    #[test]
    fn stored_state_keeps_its_bytes() {
        let stored = Stored {
            token: "a\"\\/\u{e9}\u{1}".to_string(),
            expires_at: 1_700_000_000_000,
            ratio: 1.5,
            note: None,
        };
        let bytes = "{\"token\":\"a\\\"\\\\/\u{e9}\\u0001\",\"expires_at\":1700000000000,\"ratio\":1.5,\"note\":null}";
        assert_eq!(var::encode(&stored).unwrap(), bytes.as_bytes());
        assert_eq!(var::decode::<Stored>(bytes.as_bytes()).unwrap(), stored);
        assert_eq!(var::encode(&"plain").unwrap(), b"\"plain\"");
        assert_eq!(var::decode::<String>(b"\"plain\"").unwrap(), "plain");
        assert_eq!(var::decode::<Vec<u32>>(b"[1, 2]").unwrap(), [1, 2]);
    }

    #[test]
    fn unreadable_json_is_typed_and_does_not_repeat_the_input() {
        let response = HttpResponse {
            status: 200,
            headers: BTreeMap::new(),
            body: br#"{"expires_at":"synthetic-secret"}"#.to_vec(),
        };
        for error in [
            response.json::<BTreeMap<String, u64>>().unwrap_err(),
            var::decode::<BTreeMap<String, u64>>(response.body.as_slice()).unwrap_err(),
        ] {
            let json = error
                .downcast_ref::<crate::JsonError>()
                .expect("a typed JSON error");
            assert_eq!(json.kind(), crate::JsonErrorKind::Data);
            assert!(!format!("{error:#} {error:?}").contains("synthetic-secret"));
        }
    }
}
