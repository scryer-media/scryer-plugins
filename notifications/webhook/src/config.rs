//! The channel's settings, read once per delivery into types.
//!
//! The host checks only that a required setting is filled in, so everything
//! else is checked here, before a request is built. No refusal quotes a value:
//! it names the setting, and the line where there are several.

use std::collections::BTreeMap;
use std::fmt;

use scryer_plugin_pdk::{PluginError, PluginErrorCode, plugin_error};

use crate::body::{Template, TemplateIssue};
use crate::encode::base64;
use crate::signing::{ID_HEADER, SIGNATURE_HEADER, SecretIssue, SigningKey, TIMESTAMP_HEADER};

/// Receivers may match on this value, so it does not follow the version.
const USER_AGENT: &str = "scryer-webhook-plugin/0.1";

pub const MAX_URL_BYTES: usize = 8 * 1024;
pub const MAX_CUSTOM_HEADERS: usize = 32;
pub const MAX_HEADER_NAME_BYTES: usize = 128;
pub const MAX_HEADER_VALUE_BYTES: usize = 8 * 1024;
pub const MAX_ACCEPTED_STATUSES: usize = 32;

/// Headers the transport or this plugin writes itself. `Authorization` is
/// among them because a custom header value is not stored as a secret.
const RESERVED_HEADERS: [&str; 13] = [
    "authorization",
    "connection",
    "content-length",
    "expect",
    "host",
    "keep-alive",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    ID_HEADER,
    SIGNATURE_HEADER,
    TIMESTAMP_HEADER,
];

/// A setting of the channel. Saved configurations hold the keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Setting {
    WebhookUrl,
    Method,
    ContentType,
    BodyTemplate,
    AuthType,
    AuthUsername,
    AuthPassword,
    AuthToken,
    AuthHeaderName,
    AuthHeaderValue,
    SigningSecret,
    CustomHeaders,
    AcceptedStatuses,
}

impl Setting {
    pub fn key(self) -> &'static str {
        match self {
            Self::WebhookUrl => "webhook_url",
            Self::Method => "method",
            Self::ContentType => "content_type",
            Self::BodyTemplate => "body_template",
            Self::AuthType => "auth_type",
            Self::AuthUsername => "auth_username",
            Self::AuthPassword => "auth_password",
            Self::AuthToken => "auth_token",
            Self::AuthHeaderName => "auth_header_name",
            Self::AuthHeaderValue => "auth_header_value",
            Self::SigningSecret => "signing_secret",
            Self::CustomHeaders => "custom_headers",
            Self::AcceptedStatuses => "accepted_statuses",
        }
    }
}

/// A setting with a fixed list of values.
pub trait Choice: Copy + Default + 'static {
    const ALL: &'static [Self];
    /// The saved value.
    fn value(self) -> &'static str;
    fn label(self) -> &'static str;

    fn from_value(value: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|choice| choice.value().eq_ignore_ascii_case(value))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Method {
    #[default]
    Post,
    Put,
    Patch,
}

impl Choice for Method {
    const ALL: &'static [Self] = &[Self::Post, Self::Put, Self::Patch];

    fn value(self) -> &'static str {
        match self {
            Self::Post => "POST",
            Self::Put => "PUT",
            Self::Patch => "PATCH",
        }
    }

    fn label(self) -> &'static str {
        self.value()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ContentType {
    #[default]
    Json,
    Form,
    Text,
}

impl Choice for ContentType {
    const ALL: &'static [Self] = &[Self::Json, Self::Form, Self::Text];

    fn value(self) -> &'static str {
        match self {
            Self::Json => "application/json",
            Self::Form => "application/x-www-form-urlencoded",
            Self::Text => "text/plain",
        }
    }

    fn label(self) -> &'static str {
        self.value()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AuthType {
    #[default]
    None,
    Basic,
    Bearer,
    Header,
}

impl Choice for AuthType {
    const ALL: &'static [Self] = &[Self::None, Self::Basic, Self::Bearer, Self::Header];

    fn value(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Basic => "basic",
            Self::Bearer => "bearer",
            Self::Header => "header",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::None => "None",
            Self::Basic => "Basic (username and password)",
            Self::Bearer => "Bearer token",
            Self::Header => "Secret header",
        }
    }
}

/// Which answers count as delivered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AcceptedStatuses {
    AnySuccess,
    Listed(Vec<u16>),
}

impl AcceptedStatuses {
    pub fn contains(&self, status: u16) -> bool {
        match self {
            Self::AnySuccess => (200..300).contains(&status),
            Self::Listed(statuses) => statuses.contains(&status),
        }
    }
}

/// Everything one delivery needs. It holds secrets, so it has no `Debug`.
pub struct Settings {
    pub url: String,
    /// The URL carries a username or password of its own.
    pub credentials_in_url: bool,
    pub method: Method,
    pub content_type: ContentType,
    pub template: Option<Template>,
    pub headers: BTreeMap<String, String>,
    /// Requests are signed when there is one.
    pub signing_key: Option<SigningKey>,
    pub accepted: AcceptedStatuses,
}

/// Why the settings cannot be used.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfigIssue {
    Missing(Setting),
    /// Not one of the values the setting offers.
    NotAChoice(Setting),
    /// Needed by the chosen authentication and not filled in.
    MissingForAuth(Setting),
    UrlTooLong,
    UrlScheme,
    UrlHost,
    UrlControlCharacter,
    /// Credentials in the URL beside a chosen authentication.
    UrlCredentials,
    UsernameColon,
    ControlCharacter(Setting),
    TokenCharacters,
    TooLong(Setting),
    AuthHeaderName,
    AuthHeaderReserved,
    SigningSecret(SecretIssue),
    TooManyHeaders,
    HeaderLine {
        line: usize,
    },
    HeaderName {
        line: usize,
    },
    HeaderValue {
        line: usize,
    },
    HeaderReserved {
        line: usize,
    },
    HeaderRepeated {
        line: usize,
    },
    TooManyStatuses,
    Status,
    Template(TemplateIssue),
}

impl fmt::Display for ConfigIssue {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        let url = Setting::WebhookUrl.key();
        let headers = Setting::CustomHeaders.key();
        match self {
            Self::Missing(setting) => {
                write!(out, "the {} setting is not configured", setting.key())
            }
            Self::NotAChoice(setting) => write!(
                out,
                "the {} setting has a value this plugin does not offer",
                setting.key()
            ),
            Self::MissingForAuth(setting) => write!(
                out,
                "the {} setting is needed for the chosen authentication",
                setting.key()
            ),
            Self::UrlTooLong => write!(
                out,
                "the {url} setting is longer than {MAX_URL_BYTES} bytes"
            ),
            Self::UrlScheme => write!(out, "the {url} setting must start with http:// or https://"),
            Self::UrlHost => write!(out, "the {url} setting names no host"),
            Self::UrlControlCharacter => {
                write!(out, "the {url} setting contains a control character")
            }
            Self::UrlCredentials => write!(
                out,
                "the {url} setting must not contain a username or password when authentication is chosen"
            ),
            Self::UsernameColon => write!(
                out,
                "the {} setting must not contain a colon",
                Setting::AuthUsername.key()
            ),
            Self::ControlCharacter(setting) => write!(
                out,
                "the {} setting contains a control character",
                setting.key()
            ),
            Self::TokenCharacters => write!(
                out,
                "the {} setting must be the token alone, without spaces or the word Bearer",
                Setting::AuthToken.key()
            ),
            Self::TooLong(setting) => write!(
                out,
                "the {} setting is longer than {MAX_HEADER_VALUE_BYTES} bytes",
                setting.key()
            ),
            Self::AuthHeaderName => write!(
                out,
                "the {} setting is not a valid header name",
                Setting::AuthHeaderName.key()
            ),
            Self::AuthHeaderReserved => write!(
                out,
                "the {} setting names a header that cannot be set",
                Setting::AuthHeaderName.key()
            ),
            Self::SigningSecret(issue) => {
                write!(out, "the {} setting {issue}", Setting::SigningSecret.key())
            }
            Self::TooManyHeaders => write!(
                out,
                "the {headers} setting has more than {MAX_CUSTOM_HEADERS} headers"
            ),
            Self::HeaderLine { line } => write!(
                out,
                "line {line} of the {headers} setting is not Header-Name: value"
            ),
            Self::HeaderName { line } => write!(
                out,
                "line {line} of the {headers} setting has an invalid header name"
            ),
            Self::HeaderValue { line } => write!(
                out,
                "line {line} of the {headers} setting has an invalid header value"
            ),
            Self::HeaderReserved { line } => write!(
                out,
                "line {line} of the {headers} setting names a header that cannot be set there"
            ),
            Self::HeaderRepeated { line } => {
                write!(out, "line {line} of the {headers} setting repeats a header")
            }
            Self::TooManyStatuses => write!(
                out,
                "the {} setting has more than {MAX_ACCEPTED_STATUSES} status codes",
                Setting::AcceptedStatuses.key()
            ),
            Self::Status => write!(
                out,
                "the {} setting must be status codes from 200 to 599, separated by commas",
                Setting::AcceptedStatuses.key()
            ),
            Self::Template(issue) => {
                write!(out, "the {} setting {issue}", Setting::BodyTemplate.key())
            }
        }
    }
}

impl From<ConfigIssue> for PluginError {
    fn from(issue: ConfigIssue) -> Self {
        plugin_error(PluginErrorCode::InvalidConfig, issue.to_string()).build()
    }
}

impl Settings {
    /// The settings `get` answers for. A blank value is an unset one.
    pub fn read<E: From<ConfigIssue>>(
        get: impl Fn(Setting) -> Result<Option<String>, E>,
    ) -> Result<Self, E> {
        let value = |setting| -> Result<Option<String>, E> {
            Ok(get(setting)?.filter(|value| !value.trim().is_empty()))
        };

        let url = value(Setting::WebhookUrl)?.ok_or(ConfigIssue::Missing(Setting::WebhookUrl))?;
        let credentials_in_url = check_url(&url)?;
        let method: Method = choice(Setting::Method, value(Setting::Method)?)?;
        let content_type: ContentType = choice(Setting::ContentType, value(Setting::ContentType)?)?;
        let template = value(Setting::BodyTemplate)?
            .map(|text| Template::parse(&text, content_type).map_err(ConfigIssue::Template))
            .transpose()?;
        let accepted = value(Setting::AcceptedStatuses)?
            .map_or(Ok(AcceptedStatuses::AnySuccess), |text| {
                accepted_statuses(&text)
            })?;

        let auth_type: AuthType = choice(Setting::AuthType, value(Setting::AuthType)?)?;
        if credentials_in_url && auth_type != AuthType::None {
            return Err(ConfigIssue::UrlCredentials.into());
        }
        let needed = |setting| -> Result<String, E> {
            Ok(value(setting)?.ok_or(ConfigIssue::MissingForAuth(setting))?)
        };
        let auth = match auth_type {
            AuthType::None => None,
            AuthType::Basic => {
                let username = needed(Setting::AuthUsername)?;
                // Some services take a token as the username and no password.
                let password = get(Setting::AuthPassword)?.unwrap_or_default();
                Some(basic_auth(&username, &password)?)
            }
            AuthType::Bearer => Some(bearer_auth(needed(Setting::AuthToken)?.trim())?),
            AuthType::Header => Some(secret_header(
                needed(Setting::AuthHeaderName)?.trim(),
                needed(Setting::AuthHeaderValue)?.trim(),
            )?),
        };

        let signing_key = value(Setting::SigningSecret)?
            .map(|secret| SigningKey::parse(secret.trim()).map_err(ConfigIssue::SigningSecret))
            .transpose()?;

        let custom = value(Setting::CustomHeaders)?.unwrap_or_default();
        Ok(Self {
            url,
            credentials_in_url,
            method,
            content_type,
            template,
            headers: request_headers(content_type, auth, &custom)?,
            signing_key,
            accepted,
        })
    }
}

fn choice<C: Choice>(setting: Setting, value: Option<String>) -> Result<C, ConfigIssue> {
    value.map_or(Ok(C::default()), |value| {
        C::from_value(value.trim()).ok_or(ConfigIssue::NotAChoice(setting))
    })
}

/// Whether `url` can be posted to, and whether it carries credentials.
fn check_url(url: &str) -> Result<bool, ConfigIssue> {
    if url.len() > MAX_URL_BYTES {
        return Err(ConfigIssue::UrlTooLong);
    }
    if url.chars().any(char::is_control) {
        return Err(ConfigIssue::UrlControlCharacter);
    }
    let rest = url
        .split_once("://")
        .filter(|(scheme, _)| {
            scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
        })
        .map(|(_, rest)| rest)
        .ok_or(ConfigIssue::UrlScheme)?;
    let authority = rest.split(['/', '\\', '?', '#']).next().unwrap_or_default();
    let (credentials, host) = match authority.rsplit_once('@') {
        Some((_, host)) => (true, host),
        None => (false, authority),
    };
    if host.is_empty() || host.starts_with(':') {
        return Err(ConfigIssue::UrlHost);
    }
    Ok(credentials)
}

fn basic_auth(username: &str, password: &str) -> Result<(String, String), ConfigIssue> {
    for (setting, value) in [
        (Setting::AuthUsername, username),
        (Setting::AuthPassword, password),
    ] {
        if value.chars().any(char::is_control) {
            return Err(ConfigIssue::ControlCharacter(setting));
        }
        if value.len() > MAX_HEADER_VALUE_BYTES {
            return Err(ConfigIssue::TooLong(setting));
        }
    }
    if username.contains(':') {
        return Err(ConfigIssue::UsernameColon);
    }
    let credentials = base64(format!("{username}:{password}").as_bytes());
    Ok(("Authorization".to_string(), format!("Basic {credentials}")))
}

fn bearer_auth(token: &str) -> Result<(String, String), ConfigIssue> {
    if token.len() > MAX_HEADER_VALUE_BYTES {
        return Err(ConfigIssue::TooLong(Setting::AuthToken));
    }
    if !token.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err(ConfigIssue::TokenCharacters);
    }
    Ok(("Authorization".to_string(), format!("Bearer {token}")))
}

fn secret_header(name: &str, value: &str) -> Result<(String, String), ConfigIssue> {
    if !is_header_name(name) {
        return Err(ConfigIssue::AuthHeaderName);
    }
    if is_reserved(name) && !name.eq_ignore_ascii_case("authorization") {
        return Err(ConfigIssue::AuthHeaderReserved);
    }
    if value.len() > MAX_HEADER_VALUE_BYTES {
        return Err(ConfigIssue::TooLong(Setting::AuthHeaderValue));
    }
    if !is_header_value(value) {
        return Err(ConfigIssue::ControlCharacter(Setting::AuthHeaderValue));
    }
    Ok((name.to_string(), value.to_string()))
}

/// The headers of the request. A custom `User-Agent` or `Content-Type`
/// replaces the plugin's own.
fn request_headers(
    content_type: ContentType,
    auth: Option<(String, String)>,
    custom: &str,
) -> Result<BTreeMap<String, String>, ConfigIssue> {
    let mut headers: BTreeMap<String, String> = auth.into_iter().collect();
    let mut count = 0;
    for (index, content) in custom.lines().enumerate() {
        let line = index + 1;
        if content.trim().is_empty() {
            continue;
        }
        count += 1;
        if count > MAX_CUSTOM_HEADERS {
            return Err(ConfigIssue::TooManyHeaders);
        }
        let (name, value) = content
            .split_once(':')
            .map(|(name, value)| (name.trim(), value.trim()))
            .ok_or(ConfigIssue::HeaderLine { line })?;
        if !is_header_name(name) {
            return Err(ConfigIssue::HeaderName { line });
        }
        if is_reserved(name) {
            return Err(ConfigIssue::HeaderReserved { line });
        }
        if value.is_empty() || value.len() > MAX_HEADER_VALUE_BYTES || !is_header_value(value) {
            return Err(ConfigIssue::HeaderValue { line });
        }
        if has_header(&headers, name) {
            return Err(ConfigIssue::HeaderRepeated { line });
        }
        headers.insert(name.to_string(), value.to_string());
    }
    for (name, value) in [
        ("Content-Type", content_type.value()),
        ("User-Agent", USER_AGENT),
    ] {
        if !has_header(&headers, name) {
            headers.insert(name.to_string(), value.to_string());
        }
    }
    Ok(headers)
}

/// Header names ignore case and the map's keys do not.
fn has_header(headers: &BTreeMap<String, String>, name: &str) -> bool {
    headers.keys().any(|known| known.eq_ignore_ascii_case(name))
}

fn is_reserved(name: &str) -> bool {
    let is_proxy_header = name
        .get(..6)
        .is_some_and(|start| start.eq_ignore_ascii_case("proxy-"));
    is_proxy_header
        || RESERVED_HEADERS
            .iter()
            .any(|reserved| reserved.eq_ignore_ascii_case(name))
}

/// An RFC 9110 token.
fn is_header_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_HEADER_NAME_BYTES
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
}

fn is_header_value(value: &str) -> bool {
    value
        .bytes()
        .all(|byte| byte == b'\t' || byte == b' ' || byte.is_ascii_graphic())
}

fn accepted_statuses(text: &str) -> Result<AcceptedStatuses, ConfigIssue> {
    let mut statuses = Vec::new();
    for part in text
        .split([',', ';', ' ', '\n', '\r', '\t'])
        .filter(|part| !part.is_empty())
    {
        let status = part
            .parse::<u16>()
            .ok()
            .filter(|status| (200..=599).contains(status))
            .ok_or(ConfigIssue::Status)?;
        if statuses.len() == MAX_ACCEPTED_STATUSES {
            return Err(ConfigIssue::TooManyStatuses);
        }
        if !statuses.contains(&status) {
            statuses.push(status);
        }
    }
    if statuses.is_empty() {
        return Err(ConfigIssue::Status);
    }
    Ok(AcceptedStatuses::Listed(statuses))
}

#[cfg(test)]
mod tests {
    use super::*;

    const URL: (Setting, &str) = (Setting::WebhookUrl, "https://hooks.example.invalid/scryer");

    fn read(values: &[(Setting, &str)]) -> Result<Settings, ConfigIssue> {
        Settings::read(|setting| {
            Ok(values
                .iter()
                .find(|(known, _)| *known == setting)
                .map(|(_, value)| value.to_string()))
        })
    }

    fn accepted(values: &[(Setting, &str)]) -> Settings {
        match read(values) {
            Ok(settings) => settings,
            Err(issue) => panic!("refused: {issue}"),
        }
    }

    fn refusal(values: &[(Setting, &str)]) -> ConfigIssue {
        match read(values) {
            Ok(_) => panic!("the settings must be refused"),
            Err(issue) => issue,
        }
    }

    fn headers(settings: &Settings) -> Vec<(&str, &str)> {
        settings
            .headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect()
    }

    #[test]
    fn a_url_alone_is_a_json_post_without_further_headers() {
        let settings = accepted(&[URL]);
        assert_eq!(settings.url, URL.1);
        assert_eq!(settings.method, Method::Post);
        assert_eq!(settings.content_type, ContentType::Json);
        assert!(settings.template.is_none());
        assert!(settings.signing_key.is_none());
        assert_eq!(settings.accepted, AcceptedStatuses::AnySuccess);
        assert_eq!(
            headers(&settings),
            [
                ("Content-Type", "application/json"),
                ("User-Agent", "scryer-webhook-plugin/0.1"),
            ]
        );
    }

    #[test]
    fn every_offered_choice_is_read_back_and_others_are_refused() {
        for method in Method::ALL {
            assert_eq!(
                accepted(&[URL, (Setting::Method, method.value())]).method,
                *method
            );
        }
        for content_type in ContentType::ALL {
            let settings = accepted(&[URL, (Setting::ContentType, content_type.value())]);
            assert_eq!(settings.content_type, *content_type);
            assert_eq!(settings.headers["Content-Type"], content_type.value());
        }
        for (setting, value) in [
            (Setting::Method, "GET"),
            (Setting::ContentType, "application/xml"),
            (Setting::AuthType, "digest"),
        ] {
            assert_eq!(
                refusal(&[URL, (setting, value)]),
                ConfigIssue::NotAChoice(setting)
            );
        }
    }

    #[test]
    fn each_authentication_writes_its_header() {
        for (values, name, value) in [
            (
                &[
                    (Setting::AuthType, "basic"),
                    (Setting::AuthUsername, "Aladdin"),
                    (Setting::AuthPassword, "open sesame"),
                ][..],
                "Authorization",
                "Basic QWxhZGRpbjpvcGVuIHNlc2FtZQ==",
            ),
            (
                &[
                    (Setting::AuthType, "basic"),
                    (Setting::AuthUsername, "token"),
                ],
                "Authorization",
                "Basic dG9rZW46",
            ),
            (
                &[
                    (Setting::AuthType, "bearer"),
                    (Setting::AuthToken, "synthetic.token"),
                ],
                "Authorization",
                "Bearer synthetic.token",
            ),
            (
                &[
                    (Setting::AuthType, "header"),
                    (Setting::AuthHeaderName, "X-Hook-Key"),
                    (Setting::AuthHeaderValue, "synthetic key"),
                ],
                "X-Hook-Key",
                "synthetic key",
            ),
            (
                &[
                    (Setting::AuthType, "header"),
                    (Setting::AuthHeaderName, "Authorization"),
                    (Setting::AuthHeaderValue, "ApiKey synthetic"),
                ],
                "Authorization",
                "ApiKey synthetic",
            ),
        ] {
            let settings = accepted(&[&[URL], values].concat());
            assert_eq!(settings.headers.len(), 3);
            assert_eq!(settings.headers[name], value);
        }
    }

    #[test]
    fn unused_authentication_settings_are_ignored() {
        let settings = accepted(&[
            URL,
            (Setting::AuthType, "none"),
            (Setting::AuthToken, "bad token"),
            (Setting::AuthPassword, "left over"),
        ]);
        assert_eq!(settings.headers.len(), 2);
    }

    #[test]
    fn incomplete_or_unusable_authentication_is_refused() {
        for (values, issue) in [
            (
                &[(Setting::AuthType, "basic")][..],
                ConfigIssue::MissingForAuth(Setting::AuthUsername),
            ),
            (
                &[(Setting::AuthType, "basic"), (Setting::AuthUsername, "a:b")],
                ConfigIssue::UsernameColon,
            ),
            (
                &[(Setting::AuthType, "bearer")],
                ConfigIssue::MissingForAuth(Setting::AuthToken),
            ),
            (
                &[
                    (Setting::AuthType, "bearer"),
                    (Setting::AuthToken, "Bearer abc"),
                ],
                ConfigIssue::TokenCharacters,
            ),
            (
                &[
                    (Setting::AuthType, "header"),
                    (Setting::AuthHeaderName, "X-Key"),
                ],
                ConfigIssue::MissingForAuth(Setting::AuthHeaderValue),
            ),
            (
                &[
                    (Setting::AuthType, "header"),
                    (Setting::AuthHeaderName, "X Key"),
                    (Setting::AuthHeaderValue, "v"),
                ],
                ConfigIssue::AuthHeaderName,
            ),
            (
                &[
                    (Setting::AuthType, "header"),
                    (Setting::AuthHeaderName, "Host"),
                    (Setting::AuthHeaderValue, "v"),
                ],
                ConfigIssue::AuthHeaderReserved,
            ),
            (
                &[
                    (Setting::AuthType, "header"),
                    (Setting::AuthHeaderName, "X-Key"),
                    (Setting::AuthHeaderValue, "a\r\nX-Other: b"),
                ],
                ConfigIssue::ControlCharacter(Setting::AuthHeaderValue),
            ),
        ] {
            assert_eq!(refusal(&[&[URL], values].concat()), issue);
        }
    }

    #[test]
    fn a_signing_secret_is_raw_or_marked_base64_and_blank_is_none() {
        for secret in ["synthetic-signing-key", " whsec_AAECAwQF \n"] {
            let settings = accepted(&[URL, (Setting::SigningSecret, secret)]);
            assert!(settings.signing_key.is_some());
            assert_eq!(settings.headers.len(), 2);
        }
        assert!(
            accepted(&[URL, (Setting::SigningSecret, "  ")])
                .signing_key
                .is_none()
        );
        let long = "k".repeat(crate::signing::MAX_SECRET_BYTES + 1);
        for (secret, issue) in [
            ("whsec_not base64", SecretIssue::NotBase64),
            ("one\ntwo", SecretIssue::ControlCharacter),
            (long.as_str(), SecretIssue::TooLong),
        ] {
            assert_eq!(
                refusal(&[URL, (Setting::SigningSecret, secret)]),
                ConfigIssue::SigningSecret(issue)
            );
        }
        for name in ["Webhook-Id", "webhook-timestamp", "WEBHOOK-SIGNATURE"] {
            assert_eq!(
                refusal(&[
                    URL,
                    (Setting::AuthType, "header"),
                    (Setting::AuthHeaderName, name),
                    (Setting::AuthHeaderValue, "v"),
                ]),
                ConfigIssue::AuthHeaderReserved
            );
        }
    }

    #[test]
    fn custom_headers_are_added_and_may_replace_the_plugins_own() {
        let settings = accepted(&[
            URL,
            (
                Setting::CustomHeaders,
                "X-Source: scryer\r\n\nuser-agent: Example/1.0 (a: b)\ncontent-type: application/cloudevents+json",
            ),
        ]);
        assert_eq!(
            headers(&settings),
            [
                ("X-Source", "scryer"),
                ("content-type", "application/cloudevents+json"),
                ("user-agent", "Example/1.0 (a: b)"),
            ]
        );
    }

    #[test]
    fn unusable_custom_headers_are_refused_by_line() {
        for (line, issue) in [
            ("no separator", ConfigIssue::HeaderLine { line: 2 }),
            ("X Name: v", ConfigIssue::HeaderName { line: 2 }),
            (": v", ConfigIssue::HeaderName { line: 2 }),
            ("X-Name:", ConfigIssue::HeaderValue { line: 2 }),
            ("X-Name: a\rb", ConfigIssue::HeaderValue { line: 2 }),
            ("X-Name: é", ConfigIssue::HeaderValue { line: 2 }),
            ("x-first: again", ConfigIssue::HeaderRepeated { line: 2 }),
            ("Content-Length: 1", ConfigIssue::HeaderReserved { line: 2 }),
            ("host: other", ConfigIssue::HeaderReserved { line: 2 }),
            (
                "Transfer-Encoding: chunked",
                ConfigIssue::HeaderReserved { line: 2 },
            ),
            ("Webhook-Id: 1", ConfigIssue::HeaderReserved { line: 2 }),
            (
                "webhook-signature: v1,x",
                ConfigIssue::HeaderReserved { line: 2 },
            ),
            (
                "webhook-timestamp: 1",
                ConfigIssue::HeaderReserved { line: 2 },
            ),
            (
                "Authorization: Bearer x",
                ConfigIssue::HeaderReserved { line: 2 },
            ),
            (
                "Proxy-Authorization: x",
                ConfigIssue::HeaderReserved { line: 2 },
            ),
        ] {
            let text = format!("X-First: 1\n{line}");
            assert_eq!(
                refusal(&[URL, (Setting::CustomHeaders, &text)]),
                issue,
                "{line}"
            );
        }
        let many: String = (0..=MAX_CUSTOM_HEADERS)
            .map(|index| format!("X-{index}: v\n"))
            .collect();
        assert_eq!(
            refusal(&[URL, (Setting::CustomHeaders, &many)]),
            ConfigIssue::TooManyHeaders
        );
        assert_eq!(
            refusal(&[
                URL,
                (Setting::AuthType, "header"),
                (Setting::AuthHeaderName, "X-Key"),
                (Setting::AuthHeaderValue, "v"),
                (Setting::CustomHeaders, "x-key: w"),
            ]),
            ConfigIssue::HeaderRepeated { line: 1 }
        );
    }

    #[test]
    fn urls_are_checked_before_use() {
        for (url, issue) in [
            ("", ConfigIssue::Missing(Setting::WebhookUrl)),
            ("hooks.example.invalid/x", ConfigIssue::UrlScheme),
            ("ftp://hooks.example.invalid/x", ConfigIssue::UrlScheme),
            ("https:///x", ConfigIssue::UrlHost),
            ("https://user:secret@/x", ConfigIssue::UrlHost),
            ("https://a.invalid/\nx", ConfigIssue::UrlControlCharacter),
        ] {
            assert_eq!(refusal(&[(Setting::WebhookUrl, url)]), issue, "{url}");
        }
        let long = format!("https://a.invalid/{}", "x".repeat(MAX_URL_BYTES));
        assert_eq!(
            refusal(&[(Setting::WebhookUrl, &long)]),
            ConfigIssue::UrlTooLong
        );
        for url in [
            "http://127.0.0.1:8080/hook",
            "HTTPS://[::1]/hook?a=b@c",
            "http://receiver",
        ] {
            assert!(!accepted(&[(Setting::WebhookUrl, url)]).credentials_in_url);
        }
    }

    #[test]
    fn credentials_in_the_url_work_alone_and_not_beside_an_authentication() {
        let url = (Setting::WebhookUrl, "https://user:secret@a.invalid/x");
        assert!(accepted(&[url]).credentials_in_url);
        assert_eq!(
            refusal(&[
                url,
                (Setting::AuthType, "bearer"),
                (Setting::AuthToken, "t")
            ]),
            ConfigIssue::UrlCredentials
        );
    }

    #[test]
    fn accepted_statuses_replace_the_default() {
        let settings = accepted(&[URL, (Setting::AcceptedStatuses, "202, 409 202")]);
        assert_eq!(settings.accepted, AcceptedStatuses::Listed(vec![202, 409]));
        assert!(settings.accepted.contains(409));
        assert!(!settings.accepted.contains(200));
        assert!(AcceptedStatuses::AnySuccess.contains(299));
        assert!(!AcceptedStatuses::AnySuccess.contains(300));
        for text in ["ok", "199", "600", "2xx", ","] {
            assert_eq!(
                refusal(&[URL, (Setting::AcceptedStatuses, text)]),
                ConfigIssue::Status,
                "{text}"
            );
        }
        let many: String = (200..=232).map(|status| format!("{status},")).collect();
        assert_eq!(
            refusal(&[URL, (Setting::AcceptedStatuses, &many)]),
            ConfigIssue::TooManyStatuses
        );
    }

    #[test]
    fn a_refusal_is_a_configuration_error_that_quotes_no_value() {
        const SECRET: &str = "synthetic-secret";
        for values in [
            &[
                (Setting::AuthType, "bearer"),
                (Setting::AuthToken, "synthetic-secret x"),
            ][..],
            &[
                (Setting::AuthType, "basic"),
                (Setting::AuthUsername, "synthetic-secret:x"),
            ],
            &[
                (Setting::AuthType, "header"),
                (Setting::AuthHeaderName, "synthetic-secret x"),
                (Setting::AuthHeaderValue, "synthetic-secret"),
            ],
            &[(Setting::SigningSecret, "whsec_synthetic-secret")],
            &[(Setting::SigningSecret, "synthetic-secret\n2")],
            &[(Setting::CustomHeaders, "synthetic-secret")],
            &[(Setting::CustomHeaders, "Host: synthetic-secret")],
            &[(Setting::AcceptedStatuses, "synthetic-secret")],
            &[(Setting::Method, "synthetic-secret")],
        ] {
            let error = PluginError::from(refusal(&[&[URL], values].concat()));
            assert_eq!(error.code, PluginErrorCode::InvalidConfig);
            assert!(
                !format!("{error:?}").contains(SECRET),
                "{}",
                error.public_message
            );
        }
        assert_eq!(
            PluginError::from(ConfigIssue::Missing(Setting::WebhookUrl)).public_message,
            "the webhook_url setting is not configured"
        );
    }
}
