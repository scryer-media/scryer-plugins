use std::collections::{BTreeMap, HashMap};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use quick_xml::escape::resolve_predefined_entity;
use quick_xml::events::attributes::Attribute;
use quick_xml::events::{BytesRef, BytesStart, Event};
use quick_xml::{Reader, XmlVersion};
use regex::Regex;
use scryer_plugin_pdk::component::{self, LogLevel, RowSink, StartRateGate};
use scryer_plugin_pdk::*;
use scryer_plugin_sdk::current_sdk_constraint;
use scryer_plugin_sdk::{
    ConfigFieldDef, ConfigFieldOption, ConfigFieldRole, ConfigFieldType,
    IndexerCapabilities as Capabilities, IndexerCategoryModel, IndexerCategoryValueKind,
    IndexerDescriptor, IndexerFeedMode, IndexerLimitCapabilities, IndexerProtocol,
    IndexerResponseFeatures, IndexerSearchInput, IndexerSourceKind, IndexerTorrentCapabilities,
    PluginDescriptor, PluginSearchRequest as SearchRequest, PluginSearchResponse as SearchResponse,
    PluginSearchResult as SearchResult, ProviderDescriptor, SDK_VERSION,
};

macro_rules! log {
    ($level:expr, $($argument:tt)*) => {
        component::log($level, format!($($argument)*))
    };
}

#[derive(Default)]
struct ParsedItem {
    title: Option<String>,
    link: Option<String>,
    guid: Option<String>,
    description: Option<String>,
    published_at: Option<String>,
    enclosure_url: Option<String>,
    enclosure_type: Option<String>,
    enclosure_length: Option<i64>,
    categories: Vec<String>,
    attrs: Vec<(String, String)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DownloadPreference {
    Auto,
    Enclosure,
    Magnet,
    Link,
    Guid,
}

/// One operator-supplied title rewrite, applied before Scryer parses the item.
///
/// Some release groups name episodes in a form Scryer's parser cannot read:
/// a group that numbers a long-running series by its TVDB season while the
/// title carries only a bare number, or a token that the parser mistakes for
/// metadata. A rule maps such a title onto a form the parser handles, and the
/// original title is kept in the result's provider metadata so the change is
/// visible in every decision record.
struct TitleRewriteRule {
    pattern: Regex,
    replacement: String,
}

/// Parse `title_rewrite_rules`: one `regex => replacement` per line, applied in
/// order. Blank lines and lines starting with `#` are ignored. A rule that does
/// not parse is a configuration error and fails the search loudly rather than
/// silently passing titles through unchanged.
fn parse_title_rewrite_rules(text: &str) -> Result<Vec<TitleRewriteRule>, Error> {
    let mut rules = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((pattern, replacement)) = line.split_once("=>") else {
            return Err(rewrite_rule_error(format!(
                "title_rewrite_rules line {}: expected `<regex> => <replacement>`",
                index + 1
            )));
        };
        let pattern = Regex::new(pattern.trim()).map_err(|error| {
            rewrite_rule_error(format!(
                "title_rewrite_rules line {}: invalid regex: {error}",
                index + 1
            ))
        })?;
        rules.push(TitleRewriteRule {
            pattern,
            replacement: replacement.trim().to_string(),
        });
    }
    Ok(rules)
}

fn rewrite_rule_error(detail: String) -> Error {
    plugin_error(
        PluginErrorCode::InvalidConfig,
        "the title_rewrite_rules setting has a line that cannot be used",
    )
    .debug(detail)
    .into_error()
}

/// Apply every rule in order. Returns the rewritten title and whether any rule
/// matched, so the caller can record the original title only when it changed.
fn apply_title_rewrites(rules: &[TitleRewriteRule], title: &str) -> (String, bool) {
    let mut current = title.to_string();
    let mut changed = false;
    for rule in rules {
        let next = rule
            .pattern
            .replace_all(&current, rule.replacement.as_str())
            .into_owned();
        if next != current {
            changed = true;
            current = next;
        }
    }
    (current, changed)
}

fn build_descriptor() -> PluginDescriptor {
    PluginDescriptor {
        id: "torrent-rss".to_string(),
        name: "Torrent RSS Feed Indexer".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        sdk_version: SDK_VERSION.to_string(),
        sdk_constraint: current_sdk_constraint(),
        socket_permissions: vec![],
        settings: vec![],
        provider: ProviderDescriptor::Indexer(IndexerDescriptor {
            provider_type: "torrent_rss".to_string(),
            provider_aliases: vec!["rss".to_string()],
            provider_profiles: vec![],
            search_semantics_version: Some(2),
            strategy_plan: Some(scryer_plugin_sdk::IndexerStrategyPlanCapability {
                version: 1,
                max_parallel_strategies: 4,
            }),
            source_kind: IndexerSourceKind::Torrent,
            capabilities: Capabilities {
                resolve_network_endpoints: false,
                http: None,
                dynamic_config_fields: None,
                supported_ids: HashMap::new(),
                deduplicates_aliases: false,
                season_param: None,
                episode_param: None,
                query_param: None,
                supported_query_facets: vec![],
                search: false,
                imdb_search: false,
                tvdb_search: false,
                anidb_search: false,
                rss: true,
                protocols: vec![IndexerProtocol::Torrent],
                feed_modes: vec![IndexerFeedMode::Recent, IndexerFeedMode::Rss],
                search_inputs: vec![
                    IndexerSearchInput::TextQuery,
                    IndexerSearchInput::Category,
                    IndexerSearchInput::Season,
                    IndexerSearchInput::Episode,
                    IndexerSearchInput::Limit,
                ],
                supported_external_ids: vec!["imdb_id".into(), "tvdb_id".into()],
                category_model: Some(IndexerCategoryModel {
                    value_kinds: vec![IndexerCategoryValueKind::String],
                    provider_category_metadata: true,
                    ..IndexerCategoryModel::default()
                }),
                limits: Some(IndexerLimitCapabilities {
                    page_size: Some(200),
                    max_page_size: Some(200),
                    rate_limit_hint_seconds: Some(2),
                    ..IndexerLimitCapabilities::default()
                }),
                torrent: Some(IndexerTorrentCapabilities {
                    reports_seeders: true,
                    reports_peers: true,
                    reports_info_hash: true,
                    reports_magnet_uri: true,
                    reports_volume_factors: true,
                    supports_private_tracker_flags: true,
                    supports_seed_requirements: true,
                    ..IndexerTorrentCapabilities::default()
                }),
                response_features: Some(IndexerResponseFeatures {
                    languages: true,
                    grabs: true,
                    info_url: true,
                    guid: true,
                    raw_provider_metadata: true,
                    ..IndexerResponseFeatures::default()
                }),
                ..Capabilities::default()
            },
            scoring_policies: vec![],
            config_fields: config_fields(),
            allowed_hosts: vec![],
            rate_limit_seconds: Some(2),
        }),
    }
}

async fn search(req: SearchRequest, rows: &mut RowSink) -> Result<SearchResponse, Error> {
    let feed_url = read_config("feed_url")?;
    if feed_url.trim().is_empty() {
        return Err(missing_setting_error("feed_url"));
    }

    let cookie = optional_config("cookie");
    let username = optional_config("username");
    let password = optional_config("password");
    let user_agent = optional_config("user_agent")
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "Scryer Torrent RSS Indexer/0.1".to_string());
    let additional_headers = optional_config("additional_headers").unwrap_or_default();
    let preference = download_preference(optional_config("download_preference"));
    let rewrite_rules =
        parse_title_rewrite_rules(&optional_config("title_rewrite_rules").unwrap_or_default())?;

    let credentials = Credentials {
        cookie: cookie.is_some(),
        username: username.is_some(),
    };
    let body = fetch_feed(
        feed_url.trim(),
        &user_agent,
        cookie.as_deref(),
        username.as_deref(),
        password.as_deref(),
        &additional_headers,
    )
    .await
    .map_err(|error| match error.downcast::<HttpStatus>() {
        Ok(HttpStatus {
            status,
            retry_after,
        }) => classify_feed_status(status, retry_after.as_deref(), credentials),
        Err(error) => error,
    })?;
    check_feed_body(&body, credentials)?;

    let limit = req.limit.clamp(1, 200);
    push_feed(&body, preference, &rewrite_rules, &req, limit, rows).await?;
    Ok(SearchResponse::default())
}

/// Pushes the rows of the feed the request asks for, each read, built and
/// dropped before the next is. A feed that breaks off keeps the rows ahead of
/// the break; one without a single release has to be a feed.
async fn push_feed(
    body: &str,
    preference: DownloadPreference,
    rewrite_rules: &[TitleRewriteRule],
    req: &SearchRequest,
    limit: usize,
    rows: &mut RowSink,
) -> Result<(), Error> {
    let mut releases = FeedReleases::new(body, preference, rewrite_rules);
    for result in filter_results(releases.by_ref(), req, limit) {
        rows.push(result).await?;
    }
    if !releases.any && (releases.parse_failed || !has_feed_root(body)) {
        return plugin_error(
            codes::INVALID_RESPONSE,
            "the feed returned a response that could not be read",
        )
        .debug("the body is not an RSS or Atom document")
        .err();
    }
    Ok(())
}

fn config_fields() -> Vec<ConfigFieldDef> {
    vec![
        ConfigFieldDef {
            key: "feed_url".to_string(),
            label: "Feed URL".to_string(),
            field_type: ConfigFieldType::String,
            required: true,
            default_value: None,
            value_source: Default::default(),
            role: Some(ConfigFieldRole::ConnectionUrl),
            host_binding: None,
            options: vec![],
            help_text: Some(
                "Direct RSS feed URL for the torrent tracker or aggregator".to_string(),
            ),
            ..Default::default()
        },
        ConfigFieldDef {
            key: "download_preference".to_string(),
            label: "Download Preference".to_string(),
            field_type: ConfigFieldType::Select,
            required: false,
            default_value: Some("auto".to_string()),
            value_source: Default::default(),
            role: None,
            host_binding: None,
            options: vec![
                ConfigFieldOption {
                    value: "auto".to_string(),
                    label: "Auto".to_string(),
                    config_overrides: Default::default(),
                },
                ConfigFieldOption {
                    value: "magnet".to_string(),
                    label: "Magnet".to_string(),
                    config_overrides: Default::default(),
                },
                ConfigFieldOption {
                    value: "enclosure".to_string(),
                    label: "Enclosure".to_string(),
                    config_overrides: Default::default(),
                },
                ConfigFieldOption {
                    value: "link".to_string(),
                    label: "Link".to_string(),
                    config_overrides: Default::default(),
                },
                ConfigFieldOption {
                    value: "guid".to_string(),
                    label: "GUID".to_string(),
                    config_overrides: Default::default(),
                },
            ],
            help_text: Some(
                "Which RSS field should be used as the download URL when multiple candidates exist"
                    .to_string(),
            ),
            ..Default::default()
        },
        ConfigFieldDef {
            key: "username".to_string(),
            label: "Username".to_string(),
            field_type: ConfigFieldType::String,
            required: false,
            default_value: None,
            value_source: Default::default(),
            role: None,
            host_binding: None,
            options: vec![],
            help_text: Some("Optional username for HTTP basic auth".to_string()),
            ..Default::default()
        },
        ConfigFieldDef {
            key: "password".to_string(),
            label: "Password".to_string(),
            field_type: ConfigFieldType::Password,
            required: false,
            default_value: None,
            value_source: Default::default(),
            role: None,
            host_binding: None,
            options: vec![],
            help_text: Some("Optional password for HTTP basic auth".to_string()),
            ..Default::default()
        },
        ConfigFieldDef {
            key: "cookie".to_string(),
            label: "Cookie Header".to_string(),
            field_type: ConfigFieldType::Password,
            required: false,
            default_value: None,
            value_source: Default::default(),
            role: None,
            host_binding: None,
            options: vec![],
            help_text: Some(
                "Optional raw Cookie header for private trackers that gate RSS with session cookies"
                    .to_string(),
            ),
            ..Default::default()
        },
        ConfigFieldDef {
            key: "user_agent".to_string(),
            label: "User Agent".to_string(),
            field_type: ConfigFieldType::String,
            required: false,
            default_value: Some("Scryer Torrent RSS Indexer/0.1".to_string()),
            value_source: Default::default(),
            role: None,
            host_binding: None,
            options: vec![],
            help_text: Some("Optional custom User-Agent header".to_string()),
            ..Default::default()
        },
        ConfigFieldDef {
            key: "additional_headers".to_string(),
            label: "Additional Headers".to_string(),
            // The help text has always said one header per line; the field type
            // said otherwise, so the form only ever offered a single line.
            field_type: ConfigFieldType::Multiline,
            required: false,
            default_value: None,
            value_source: Default::default(),
            role: None,
            host_binding: None,
            options: vec![],
            help_text: Some(
                "Optional extra headers, one per line, formatted as Header-Name: value".to_string(),
            ),
            ..Default::default()
        },
        ConfigFieldDef {
            key: "title_rewrite_rules".to_string(),
            label: "Title Rewrite Rules".to_string(),
            field_type: ConfigFieldType::Multiline,
            required: false,
            default_value: None,
            value_source: Default::default(),
            role: None,
            host_binding: None,
            options: vec![],
            help_text: Some(
                "Optional, one rule per line: <regex> => <replacement>, applied in order to each \
                 item title before Scryer parses it. Use $1, $2 for capture groups. For a group \
                 whose numbering Scryer cannot read, e.g. \
                 ^\\[FSP\\] Battle Through The Heavens NF - (\\d{3}) \\[4K\\]( V2)?$ => \
                 [FSP] Battle Through The Heavens - S05E$1 [2160p]$2 . The original title is \
                 kept as original_title in the result's provider metadata."
                    .to_string(),
            ),
            advanced: true,
            ..Default::default()
        },
    ]
}

fn read_config(key: &str) -> Result<String, Error> {
    component::config_get(key).ok_or_else(|| missing_setting_error(key))
}

fn missing_setting_error(key: &str) -> Error {
    plugin_error(
        PluginErrorCode::InvalidConfig,
        format!("the {key} setting is required"),
    )
    .into_error()
}

/// Which credentials the operator configured, so a refusal can name the one
/// the feed rejected.
#[derive(Clone, Copy, Debug, Default)]
struct Credentials {
    cookie: bool,
    username: bool,
}

/// A non-success status, carried out of `fetch_feed` for classification.
#[derive(Debug)]
struct HttpStatus {
    status: u16,
    retry_after: Option<String>,
}

impl std::fmt::Display for HttpStatus {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "Torrent RSS feed returned HTTP {}", self.status)
    }
}

impl std::error::Error for HttpStatus {}

fn credential_error(credentials: Credentials, detail: String) -> Error {
    let (code, public_message) = if credentials.cookie {
        (
            PluginErrorCode::from(codes::INVALID_COOKIE),
            "the feed rejected the configured cookie",
        )
    } else if credentials.username {
        (
            PluginErrorCode::from(codes::INVALID_USERNAME_PASSWORD),
            "the feed rejected the configured username and password",
        )
    } else {
        (
            PluginErrorCode::AuthFailed,
            "the feed requires credentials that are not configured",
        )
    };
    plugin_error(code, public_message)
        .debug(detail)
        .into_error()
}

fn classify_feed_status(status: u16, retry_after: Option<&str>, credentials: Credentials) -> Error {
    let detail = format!("Torrent RSS feed returned HTTP {status}");
    match status {
        401 | 403 => credential_error(credentials, detail),
        404 => plugin_error(codes::ENDPOINT_NOT_FOUND, "the feed address was not found")
            .debug(detail)
            .into_error(),
        _ => match check_http_status(status, retry_after) {
            Err(error) => error,
            Ok(()) => plugin_error(
                PluginErrorCode::Temporary,
                "the feed answered with an unexpected status",
            )
            .debug(detail)
            .into_error(),
        },
    }
}

/// An HTML page where the feed belongs: a CAPTCHA challenge, a login wall
/// (the configured credentials were not accepted), or something unreadable.
fn check_feed_body(body: &str, credentials: Credentials) -> Result<(), Error> {
    let head = body.trim_start().to_ascii_lowercase();
    if !(head.starts_with("<!doctype html") || head.starts_with("<html")) {
        return Ok(());
    }
    if head.contains("captcha")
        || head.contains("cf-challenge")
        || head.contains("challenge-platform")
    {
        return plugin_error(
            codes::CAPTCHA_REQUIRED,
            "the feed answered with a CAPTCHA challenge",
        )
        .err();
    }
    if head.contains("type=\"password\"") || head.contains("type='password'") {
        return Err(credential_error(
            credentials,
            "the feed answered with a login page".to_string(),
        ));
    }
    plugin_error(
        codes::INVALID_RESPONSE,
        "the feed returned a response that could not be read",
    )
    .debug("the feed answered with an HTML page")
    .err()
}

/// Whether the body has an RSS or Atom root at all.
fn has_feed_root(body: &str) -> bool {
    let lowered = body.to_ascii_lowercase();
    lowered.contains("<rss") || lowered.contains("<feed") || lowered.contains("<channel")
}

fn optional_config(key: &str) -> Option<String> {
    component::config_get(key).filter(|value| !value.is_empty())
}

fn download_preference(value: Option<String>) -> DownloadPreference {
    match value
        .unwrap_or_else(|| "auto".to_string())
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "enclosure" => DownloadPreference::Enclosure,
        "magnet" => DownloadPreference::Magnet,
        "link" => DownloadPreference::Link,
        "guid" => DownloadPreference::Guid,
        _ => DownloadPreference::Auto,
    }
}

async fn fetch_feed(
    feed_url: &str,
    user_agent: &str,
    cookie: Option<&str>,
    username: Option<&str>,
    password: Option<&str>,
    additional_headers: &str,
) -> Result<String, Error> {
    let logged_url = redact_url_for_log(feed_url);

    let mut headers = BTreeMap::from([
        (
            "Accept".to_string(),
            "application/rss+xml, application/xml, text/xml;q=0.9, */*;q=0.8".to_string(),
        ),
        ("User-Agent".to_string(), user_agent.to_string()),
        ("Accept-Language".to_string(), "en-US,en;q=0.9".to_string()),
    ]);

    if let Some(cookie) = cookie {
        headers.insert("Cookie".to_string(), cookie.to_string());
    }

    if let Some(username) = username {
        let password = password.unwrap_or_default();
        let encoded = STANDARD.encode(format!("{username}:{password}"));
        headers.insert("Authorization".to_string(), format!("Basic {encoded}"));
    }

    for line in additional_headers.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            let header_name = name.trim();
            let header_value = value.trim();
            if !header_name.is_empty() && !header_value.is_empty() {
                headers.insert(header_name.to_string(), header_value.to_string());
            }
        }
    }

    log!(
        LogLevel::Debug,
        "http_trace plugin=torrent_rss method=GET attempt=1 url={}",
        logged_url
    );

    StartRateGate::new("torrent-rss.http.start", 1, 2_000)
        .acquire()
        .await
        .map_err(component::deadline_deferred_error)?;
    let response = component::http(PluginHttpRequest {
        url: feed_url.to_string(),
        method: Some("GET".to_string()),
        headers,
        body: Vec::new(),
    })
    .await
    .map_err(|e| {
        log!(
            LogLevel::Debug,
            "http_trace_error plugin=torrent_rss method=GET attempt=1 url={} error={}",
            logged_url,
            e
        );
        Error::new(e).context("Torrent RSS feed request failed")
    })?;
    let status = response.status;
    log!(
        LogLevel::Debug,
        "http_trace_response plugin=torrent_rss method=GET attempt=1 status={} url={}",
        status,
        logged_url
    );
    if status >= 400 {
        return Err(Error::new(HttpStatus {
            status,
            retry_after: response
                .headers
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case("retry-after"))
                .map(|(_, value)| value.clone()),
        }));
    }

    Ok(String::from_utf8_lossy(&response.body).to_string())
}

fn redact_url_for_log(url: &str) -> String {
    let Some((base, query)) = url.split_once('?') else {
        return url.to_string();
    };

    let redacted_query = query
        .split('&')
        .map(|pair| {
            let Some((key, value)) = pair.split_once('=') else {
                return pair.to_string();
            };

            if matches!(
                key.trim().to_ascii_lowercase().as_str(),
                "apikey" | "api_key" | "token" | "key" | "password" | "pass"
            ) {
                format!("{key}=REDACTED")
            } else {
                format!("{key}={value}")
            }
        })
        .collect::<Vec<_>>()
        .join("&");

    format!("{base}?{redacted_query}")
}

/// Reads the releases of a feed one by one, so that the body and one item are
/// all there is in memory. Ends at the end of the document, or where it stops
/// being XML.
struct FeedReleases<'a> {
    reader: Reader<&'a [u8]>,
    buf: Vec<u8>,
    preference: DownloadPreference,
    rewrite_rules: &'a [TitleRewriteRule],
    /// Whether the feed gave a release.
    any: bool,
    /// Whether the reader stopped on an error rather than at the end of the
    /// document.
    parse_failed: bool,
    done: bool,
}

impl<'a> FeedReleases<'a> {
    fn new(
        body: &'a str,
        preference: DownloadPreference,
        rewrite_rules: &'a [TitleRewriteRule],
    ) -> Self {
        Self {
            reader: Reader::from_str(body),
            buf: Vec::new(),
            preference,
            rewrite_rules,
            any: false,
            parse_failed: false,
            done: false,
        }
    }
}

impl Iterator for FeedReleases<'_> {
    type Item = SearchResult;

    fn next(&mut self) -> Option<SearchResult> {
        if self.done {
            return None;
        }
        // Element text arrives split at every entity reference, so it is
        // collected untrimmed and trimmed once when the element closes.
        let mut item = ParsedItem::default();
        let mut in_item = false;
        let mut current_tag: Option<String> = None;
        let mut text = String::new();

        loop {
            self.buf.clear();
            match self.reader.read_event_into(&mut self.buf) {
                Ok(Event::Start(ref event)) => {
                    let name = tag_name(event);
                    text.clear();
                    if name == "item" {
                        in_item = true;
                        item = ParsedItem::default();
                        current_tag = None;
                    } else if in_item {
                        match name.as_str() {
                            "title" | "link" | "guid" | "description" | "pubDate" | "category" => {
                                current_tag = Some(name);
                            }
                            "enclosure" => {
                                parse_enclosure(event, &mut item);
                                current_tag = None;
                            }
                            _ => current_tag = None,
                        }
                    }
                }
                Ok(Event::Empty(ref event)) if in_item => {
                    let name = tag_name(event);
                    if name == "enclosure" {
                        parse_enclosure(event, &mut item);
                    } else if (name == "attr" || name.ends_with(":attr"))
                        && let Some(pair) = parse_attr_pair(event)
                    {
                        item.attrs.push(pair);
                    }
                }
                Ok(Event::Text(ref fragment)) if in_item && current_tag.is_some() => {
                    text.push_str(&fragment.xml10_content());
                }
                Ok(Event::GeneralRef(ref reference)) if in_item && current_tag.is_some() => {
                    push_general_ref(&mut text, reference);
                }
                Ok(Event::CData(ref fragment)) if in_item && current_tag.is_some() => {
                    text.push_str(&fragment.xml10_content());
                }
                Ok(Event::End(ref event)) => {
                    let name = event.name().as_ref().to_string();
                    if name == "item" {
                        in_item = false;
                        current_tag = None;
                        if let Some(result) =
                            build_result(item, self.preference, self.rewrite_rules)
                        {
                            self.any = true;
                            return Some(result);
                        }
                        item = ParsedItem::default();
                    } else if current_tag.as_deref() == Some(name.as_str()) {
                        apply_text(&mut item, current_tag.as_deref(), &text);
                        text.clear();
                        current_tag = None;
                    }
                }
                Ok(Event::Eof) => break,
                Err(_) => {
                    self.parse_failed = true;
                    break;
                }
                _ => {}
            }
        }

        self.done = true;
        None
    }
}

fn tag_name(event: &BytesStart<'_>) -> String {
    event.name().as_ref().to_string()
}

/// Append the text an entity or character reference stands for. A named entity
/// XML does not predefine is kept as written rather than dropped.
fn push_general_ref(text: &mut String, reference: &BytesRef<'_>) {
    if let Ok(Some(ch)) = reference.resolve_char_ref() {
        text.push(ch);
        return;
    }
    let name = reference.xml10_content();
    match resolve_predefined_entity(&name) {
        Some(resolved) => text.push_str(resolved),
        None => {
            text.push('&');
            text.push_str(&name);
            text.push(';');
        }
    }
}

/// An attribute's value with entity and character references resolved, or
/// the raw value when it holds a reference XML does not define.
fn attr_text(attr: &Attribute<'_>) -> String {
    attr.normalized_value(XmlVersion::Implicit1_0)
        .map(|value| value.into_owned())
        .unwrap_or_else(|_| attr.value.to_string())
}

fn apply_text(item: &mut ParsedItem, current_tag: Option<&str>, value: &str) {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return;
    }

    match current_tag.unwrap_or_default() {
        "title" => merge_text(&mut item.title, trimmed),
        "link" => merge_text(&mut item.link, trimmed),
        "guid" => merge_text(&mut item.guid, trimmed),
        "description" => merge_text(&mut item.description, trimmed),
        "pubDate" => merge_text(&mut item.published_at, trimmed),
        "category" => item.categories.push(trimmed.to_string()),
        _ => {}
    }
}

fn merge_text(slot: &mut Option<String>, value: &str) {
    match slot {
        Some(existing) => existing.push_str(value),
        None => *slot = Some(value.to_string()),
    }
}

fn parse_enclosure(event: &BytesStart<'_>, item: &mut ParsedItem) {
    for attr in event.attributes().flatten() {
        let key = attr.key.as_ref();
        let value = attr_text(&attr);
        match key {
            "url" => item.enclosure_url = Some(value),
            "length" => item.enclosure_length = value.replace(',', "").parse::<i64>().ok(),
            "type" => item.enclosure_type = Some(value),
            _ => {}
        }
    }
}

fn parse_attr_pair(event: &BytesStart<'_>) -> Option<(String, String)> {
    let mut name = None;
    let mut value = None;
    for attr in event.attributes().flatten() {
        match attr.key.as_ref() {
            "name" => name = Some(attr_text(&attr)),
            "value" => value = Some(attr_text(&attr)),
            _ => {}
        }
    }
    Some((name?, value?))
}

fn build_result(
    item: ParsedItem,
    preference: DownloadPreference,
    rewrite_rules: &[TitleRewriteRule],
) -> Option<SearchResult> {
    let original_title = item.title.clone()?.trim().to_string();
    if original_title.is_empty() {
        return None;
    }
    let (title, rewritten) = apply_title_rewrites(rewrite_rules, &original_title);
    if title.trim().is_empty() {
        return None;
    }
    // The host log import only exists inside the component; native unit tests
    // exercise the rewrite without a host, so the log stays wasm-only.
    #[cfg(target_arch = "wasm32")]
    if rewritten {
        log!(
            LogLevel::Debug,
            "title rewritten by title_rewrite_rules: {original_title:?} -> {title:?}"
        );
    }

    let mut extra = HashMap::new();
    if rewritten {
        extra.insert(
            "original_title".to_string(),
            serde_json::Value::from(original_title.clone()),
        );
    }
    let mut languages = Vec::new();
    let mut grabs = None;
    let mut info_hash = None;
    let mut magnet_uri = find_first_magnet_in_sources(&[
        item.enclosure_url.as_deref(),
        item.link.as_deref(),
        item.guid.as_deref(),
        item.description.as_deref(),
    ]);

    for (name, value) in &item.attrs {
        let normalized = normalize_key(name);
        let trimmed = value.trim();
        match normalized.as_str() {
            "language" => languages.extend(split_multi_value(trimmed)),
            "grabs" | "downloads" => {
                grabs = parse_i64(trimmed).or(grabs);
                if let Some(value) = parse_i64(trimmed) {
                    extra.insert("downloads".to_string(), serde_json::Value::from(value));
                }
            }
            "seeders" => {
                if let Some(value) = parse_i64(trimmed) {
                    extra.insert("seeders".to_string(), serde_json::Value::from(value));
                }
            }
            "peers" | "leechers" => {
                if let Some(value) = parse_i64(trimmed) {
                    extra.insert("peers".to_string(), serde_json::Value::from(value));
                }
            }
            "downloadvolumefactor" => {
                if let Some(value) = parse_f64(trimmed) {
                    extra.insert(
                        "downloadvolumefactor".to_string(),
                        serde_json::Value::from(value),
                    );
                    if (value - 0.0).abs() < f64::EPSILON {
                        extra.insert("freeleech".to_string(), serde_json::Value::from(true));
                    }
                }
            }
            "uploadvolumefactor" => {
                if let Some(value) = parse_f64(trimmed) {
                    extra.insert(
                        "uploadvolumefactor".to_string(),
                        serde_json::Value::from(value),
                    );
                }
            }
            "minimumratio" => {
                if let Some(value) = parse_f64(trimmed) {
                    extra.insert("minimumratio".to_string(), serde_json::Value::from(value));
                }
            }
            "minimumseedtime" => {
                if let Some(value) = parse_i64(trimmed) {
                    extra.insert(
                        "minimumseedtime".to_string(),
                        serde_json::Value::from(value),
                    );
                }
            }
            "infohash" => {
                let normalized_hash = normalize_info_hash(trimmed);
                if !normalized_hash.is_empty() {
                    info_hash = Some(normalized_hash.clone());
                    extra.insert(
                        "info_hash".to_string(),
                        serde_json::Value::from(normalized_hash),
                    );
                }
            }
            "magneturl" if !trimmed.is_empty() => {
                magnet_uri = Some(trimmed.to_string());
            }
            "imdb" | "imdbid" => {
                let normalized_id = normalize_imdb(trimmed);
                if !normalized_id.is_empty() {
                    extra.insert(
                        "response_imdbid".to_string(),
                        serde_json::Value::from(normalized_id),
                    );
                }
            }
            "tvdbid" if !trimmed.is_empty() && trimmed != "0" => {
                extra.insert(
                    "response_tvdbid".to_string(),
                    serde_json::Value::from(trimmed),
                );
            }
            "size" if item.enclosure_length.is_none() => {
                if let Some(value) = parse_i64(trimmed) {
                    extra.insert("reported_size".to_string(), serde_json::Value::from(value));
                }
            }
            _ => {}
        }
    }

    if info_hash.is_none() {
        info_hash = magnet_uri
            .as_deref()
            .and_then(extract_info_hash_from_magnet)
            .or_else(|| item.guid.as_deref().and_then(find_hex_info_hash));
    }

    if let Some(ref value) = info_hash {
        extra.insert(
            "info_hash".to_string(),
            serde_json::Value::from(value.as_str()),
        );
    }
    if let Some(ref value) = magnet_uri {
        extra.insert(
            "magnet_uri".to_string(),
            serde_json::Value::from(value.as_str()),
        );
    }
    if !item.categories.is_empty() {
        extra.insert(
            "categories".to_string(),
            serde_json::to_value(dedupe(item.categories.clone())).unwrap_or_default(),
        );
    }
    if let Some(ref value) = item.enclosure_type {
        extra.insert(
            "enclosure_type".to_string(),
            serde_json::Value::from(value.as_str()),
        );
    }
    extra.insert("feed_source".to_string(), serde_json::Value::from("rss"));

    let download_url = select_download_url(&item, magnet_uri.as_deref(), preference);
    let size_bytes = item
        .enclosure_length
        .or_else(|| extra.get("reported_size").and_then(|value| value.as_i64()));

    let link = item.link.filter(|value| !value.trim().is_empty());
    let info_url = link
        .clone()
        .filter(|value| Some(value.as_str()) != download_url.as_deref());

    Some(SearchResult {
        title,
        link,
        download_url,
        size_bytes,
        published_at: item.published_at,
        grabs,
        languages: dedupe(languages),
        thumbs_up: extra
            .get("seeders")
            .and_then(|value| value.as_i64())
            .and_then(|value| i32::try_from(value).ok()),
        thumbs_down: extra
            .get("peers")
            .and_then(|value| value.as_i64())
            .and_then(|value| i32::try_from(value).ok()),
        subtitles: vec![],
        password_hint: None,
        protected: None,
        provider_extra: extra,
        guid: item.guid,
        info_url,
        ..SearchResult::default()
    })
}

fn normalize_key(value: &str) -> String {
    value
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .collect::<String>()
        .to_ascii_lowercase()
}

fn split_multi_value(value: &str) -> Vec<String> {
    value
        .split(['/', '|'])
        .flat_map(|part| part.split(" - "))
        .flat_map(|part| part.split(','))
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(ToString::to_string)
        .collect()
}

fn parse_i64(value: &str) -> Option<i64> {
    value.replace(',', "").parse::<i64>().ok()
}

fn parse_f64(value: &str) -> Option<f64> {
    value.replace(',', "").parse::<f64>().ok()
}

fn normalize_info_hash(value: &str) -> String {
    let normalized = value
        .trim()
        .chars()
        .filter(|ch| ch.is_ascii_hexdigit())
        .collect::<String>()
        .to_ascii_lowercase();
    if normalized.len() == 40 {
        normalized
    } else {
        String::new()
    }
}

fn normalize_imdb(value: &str) -> String {
    let digits = value
        .trim()
        .trim_start_matches("tt")
        .chars()
        .filter(|ch| ch.is_ascii_digit())
        .collect::<String>();
    if digits.is_empty() {
        String::new()
    } else {
        format!("tt{digits}")
    }
}

fn find_first_magnet(value: Option<&str>) -> Option<String> {
    let text = value?.replace("&amp;", "&");
    let start = text.find("magnet:?")?;
    let rest = &text[start..];
    let end = rest
        .find(['"', '\'', '<', '>', ' ', '\n', '\r', '\t'])
        .unwrap_or(rest.len());
    Some(rest[..end].to_string())
}

fn find_first_magnet_in_sources(values: &[Option<&str>]) -> Option<String> {
    values
        .iter()
        .flatten()
        .find_map(|value| find_first_magnet(Some(value)))
}

fn extract_info_hash_from_magnet(magnet: &str) -> Option<String> {
    let marker = "xt=urn:btih:";
    let index = magnet.find(marker)?;
    let tail = &magnet[index + marker.len()..];
    let value = tail.split('&').next()?.trim();
    let normalized = normalize_info_hash(value);
    if normalized.is_empty() {
        None
    } else {
        Some(normalized)
    }
}

fn find_hex_info_hash(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    if bytes.len() < 40 {
        return None;
    }

    for window in bytes.windows(40) {
        if window.iter().all(|byte| byte.is_ascii_hexdigit()) {
            return Some(String::from_utf8_lossy(window).to_ascii_lowercase());
        }
    }

    None
}

fn select_download_url(
    item: &ParsedItem,
    magnet_uri: Option<&str>,
    preference: DownloadPreference,
) -> Option<String> {
    let enclosure = item.enclosure_url.as_deref();
    let link = item
        .link
        .as_deref()
        .filter(|value| looks_like_download_candidate(value));
    let guid = item
        .guid
        .as_deref()
        .filter(|value| looks_like_download_candidate(value));

    match preference {
        DownloadPreference::Enclosure => enclosure.map(ToString::to_string),
        DownloadPreference::Magnet => magnet_uri.map(ToString::to_string),
        DownloadPreference::Link => link.map(ToString::to_string),
        DownloadPreference::Guid => guid.map(ToString::to_string),
        DownloadPreference::Auto => magnet_uri
            .or_else(|| enclosure.filter(|value| value.starts_with("magnet:?")))
            .or(enclosure)
            .or(link)
            .or(guid)
            .map(ToString::to_string),
    }
}

fn looks_like_download_candidate(value: &str) -> bool {
    value.starts_with("magnet:?") || value.starts_with("http://") || value.starts_with("https://")
}

fn filter_results(
    results: impl Iterator<Item = SearchResult>,
    req: &SearchRequest,
    limit: usize,
) -> impl Iterator<Item = SearchResult> {
    let normalized_query = normalize_for_match(&req.query);
    let imdb_id = req.ids.get("imdb_id").map(|value| normalize_imdb(value));
    let tvdb_id = req.ids.get("tvdb_id").map(|value| value.trim().to_string());
    let season_episode = build_episode_tokens(req.season, req.episode);
    let category_terms = requested_category_terms(req);

    results
        .filter(move |result| {
            title_matches(result, &normalized_query)
                && imdb_matches(result, imdb_id.as_deref())
                && tvdb_matches(result, tvdb_id.as_deref())
                && episode_matches(result, season_episode.as_deref())
                && category_matches(result, &category_terms)
        })
        .take(limit)
}

fn title_matches(result: &SearchResult, normalized_query: &str) -> bool {
    if normalized_query.is_empty() {
        return true;
    }

    let title = normalize_for_match(&result.title);
    if title.contains(normalized_query) {
        return true;
    }

    normalized_query
        .split_whitespace()
        .all(|token| !token.is_empty() && title.contains(token))
}

fn imdb_matches(result: &SearchResult, requested: Option<&str>) -> bool {
    let Some(requested) = requested else {
        return true;
    };
    match result
        .provider_extra
        .get("response_imdbid")
        .and_then(|value| value.as_str())
    {
        Some(found) => found.eq_ignore_ascii_case(requested),
        None => true,
    }
}

fn tvdb_matches(result: &SearchResult, requested: Option<&str>) -> bool {
    let Some(requested) = requested else {
        return true;
    };
    match result
        .provider_extra
        .get("response_tvdbid")
        .and_then(|value| value.as_str())
    {
        Some(found) => found == requested,
        None => true,
    }
}

fn episode_matches(result: &SearchResult, token: Option<&str>) -> bool {
    let Some(token) = token else {
        return true;
    };
    normalize_for_match(&result.title).contains(token)
}

fn build_episode_tokens(season: Option<u32>, episode: Option<u32>) -> Option<String> {
    match (season, episode) {
        (Some(season), Some(episode)) => Some(format!("s{season:02}e{episode:02}")),
        _ => None,
    }
}

fn requested_category_terms(req: &SearchRequest) -> Vec<String> {
    let mut terms = Vec::new();
    if let Some(facet) = req.facet.as_deref() {
        let normalized = normalize_for_match(facet);
        if !normalized.is_empty() {
            terms.push(normalized);
        }
    }
    if let Some(category) = req.category.as_deref() {
        let normalized = normalize_for_match(category);
        if !normalized.is_empty() {
            terms.push(normalized);
        }
    }
    for category in &req.categories {
        let normalized = normalize_for_match(category);
        if !normalized.is_empty() {
            terms.push(normalized);
        }
    }
    dedupe(terms)
}

fn category_matches(result: &SearchResult, requested: &[String]) -> bool {
    if requested.is_empty() {
        return true;
    }

    let available = result
        .provider_extra
        .get("categories")
        .and_then(|value| value.as_array())
        .map(|values| {
            values
                .iter()
                .filter_map(|value| value.as_str())
                .map(normalize_for_match)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    available.is_empty()
        || requested
            .iter()
            .any(|wanted| available.iter().any(|have| have.contains(wanted)))
}

fn normalize_for_match(value: &str) -> String {
    value
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .map(|part| part.to_ascii_lowercase())
        .collect::<Vec<_>>()
        .join(" ")
}

fn dedupe(values: Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    for value in values {
        if out
            .iter()
            .all(|existing: &String| !existing.eq_ignore_ascii_case(&value))
        {
            out.push(value);
        }
    }
    out
}

scryer_plugin_pdk::scryer_indexer_v1_3_component_main!(
    descriptor = build_descriptor,
    search_rows = search,
);

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(body: &str, preference: DownloadPreference) -> Vec<SearchResult> {
        FeedReleases::new(body, preference, &[]).collect()
    }

    fn parse_with(body: &str, rules: &[TitleRewriteRule]) -> Vec<SearchResult> {
        FeedReleases::new(body, DownloadPreference::Auto, rules).collect()
    }

    /// Searches `body` for `query`: the titles pushed, and the outcome.
    fn pushed(body: &str, query: &str, limit: usize) -> (Vec<String>, Result<(), Error>) {
        let req = SearchRequest {
            query: query.to_string(),
            ..SearchRequest::default()
        };
        let mut rows = RowSink::collecting();
        let outcome = {
            let push = push_feed(body, DownloadPreference::Auto, &[], &req, limit, &mut rows);
            let mut push = std::pin::pin!(push);
            match push
                .as_mut()
                .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
            {
                std::task::Poll::Ready(outcome) => outcome,
                std::task::Poll::Pending => panic!("the sink never suspends"),
            }
        };
        let titles = rows
            .into_collected()
            .into_iter()
            .map(|row| row.title)
            .collect();
        (titles, outcome)
    }

    fn feed_item(title: &str) -> String {
        format!(
            "<item><title>{title}</title><link>https://example.invalid/{title}.torrent</link></item>"
        )
    }

    #[test]
    fn releases_are_pushed_in_feed_order_up_to_the_limit() {
        let items: String = ["Show.One", "Other", "Show.Two", "Show.Three"]
            .map(feed_item)
            .concat();
        let feed = format!("<rss><channel>{items}</channel></rss>");
        for (query, limit, expected) in [
            ("", 10, &["Show.One", "Other", "Show.Two", "Show.Three"][..]),
            ("Show", 10, &["Show.One", "Show.Two", "Show.Three"]),
            ("Show", 2, &["Show.One", "Show.Two"]),
        ] {
            let (titles, outcome) = pushed(&feed, query, limit);
            outcome.expect("the feed reads");
            assert_eq!(titles, expected);
        }
    }

    #[test]
    fn a_feed_cut_inside_an_item_keeps_the_releases_ahead_of_it() {
        let feed = format!(
            "<rss><channel>{}{}<item><title>Show.Th</ti",
            feed_item("Show.One"),
            feed_item("Show.Two")
        );
        let (titles, outcome) = pushed(&feed, "", 10);
        outcome.expect("the releases ahead of the cut are the answer");
        assert_eq!(titles, ["Show.One", "Show.Two"]);

        // Releases the request leaves out still make it a feed.
        let (titles, outcome) = pushed(&feed, "Absent", 10);
        outcome.expect("the feed has releases");
        assert!(titles.is_empty());

        let (_, outcome) = pushed("<rss><channel><item><title>Show.On</ti", "", 10);
        let error = scryer_plugin_pdk::error::plugin_error_from(&outcome.unwrap_err());
        assert_eq!(error.code, PluginErrorCode::from(codes::INVALID_RESPONSE));
        assert_eq!(
            error.debug_message.as_deref(),
            Some("the body is not an RSS or Atom document")
        );
    }

    #[test]
    fn descriptor_is_torrent_rss() {
        let json = serde_json::to_string(&build_descriptor()).unwrap();
        assert!(json.contains("\"provider_type\":\"torrent_rss\""));
        assert!(json.contains("\"source_kind\":\"torrent\""));
    }

    #[test]
    fn entity_and_cdata_text_decodes_whole() {
        let body = r#"
<rss>
  <channel>
    <item>
      <title>Sample &amp; Order &#39;Pilot&#39; &#x2013; &lt;Cut&gt; 1080p</title>
      <link>https://tracker.example/details.php?id=1&amp;hit=1</link>
      <guid>https://tracker.example/details.php?id=1&amp;guid=1</guid>
      <enclosure url="https://tracker.example/download.php?id=1&amp;passkey=synthetic" length="10" type="application/x-bittorrent" />
      <torznab:attr name="magneturl" value="magnet:?xt=urn:btih:abcdef1234567890abcdef1234567890abcdef12&amp;tr=udp%3A%2F%2Ftracker.example%3A80" />
    </item>
    <item>
      <title><![CDATA[Sample & Friends <Special>]]></title>
      <enclosure url="https://tracker.example/download.php?id=2" length="10" type="application/x-bittorrent" />
    </item>
  </channel>
</rss>
"#;

        let results = parse(body, DownloadPreference::Auto);
        assert_eq!(results.len(), 2);
        let first = &results[0];
        assert_eq!(first.title, "Sample & Order 'Pilot' \u{2013} <Cut> 1080p");
        assert_eq!(
            first.link.as_deref(),
            Some("https://tracker.example/details.php?id=1&hit=1")
        );
        assert_eq!(
            first.guid.as_deref(),
            Some("https://tracker.example/details.php?id=1&guid=1")
        );
        assert_eq!(
            parse(body, DownloadPreference::Enclosure)[0]
                .download_url
                .as_deref(),
            Some("https://tracker.example/download.php?id=1&passkey=synthetic")
        );
        assert_eq!(
            first.provider_extra.get("magnet_uri"),
            Some(&serde_json::Value::from(
                "magnet:?xt=urn:btih:abcdef1234567890abcdef1234567890abcdef12&tr=udp%3A%2F%2Ftracker.example%3A80"
            ))
        );
        assert_eq!(results[1].title, "Sample & Friends <Special>");
    }

    #[test]
    fn parses_enclosure_and_torrent_attrs() {
        let body = r#"
<rss>
  <channel>
    <item>
      <title>Glass.Harbor.Part.Two.2024.2160p.WEB-DL</title>
      <link>https://tracker.example/torrents/123</link>
      <guid>https://tracker.example/download/123.torrent</guid>
      <pubDate>Tue, 10 Mar 2026 12:00:00 GMT</pubDate>
      <category>Movies</category>
      <enclosure url="https://tracker.example/download/123.torrent" length="123456" type="application/x-bittorrent" />
      <torznab:attr name="seeders" value="55" />
      <torznab:attr name="peers" value="12" />
      <torznab:attr name="infohash" value="ABCDEF1234567890ABCDEF1234567890ABCDEF12" />
      <torznab:attr name="imdbid" value="tt15239678" />
    </item>
  </channel>
</rss>
"#;

        let results = parse(body, DownloadPreference::Auto);
        assert_eq!(results.len(), 1);
        let result = &results[0];
        assert_eq!(
            result.download_url.as_deref(),
            Some("https://tracker.example/download/123.torrent")
        );
        assert_eq!(result.size_bytes, Some(123456));
        assert_eq!(
            result.provider_extra.get("seeders"),
            Some(&serde_json::Value::from(55))
        );
        assert_eq!(
            result.provider_extra.get("peers"),
            Some(&serde_json::Value::from(12))
        );
        assert_eq!(
            result.provider_extra.get("info_hash"),
            Some(&serde_json::Value::from(
                "abcdef1234567890abcdef1234567890abcdef12"
            ))
        );
        assert_eq!(
            result.provider_extra.get("response_imdbid"),
            Some(&serde_json::Value::from("tt15239678"))
        );
    }

    #[test]
    fn auto_prefers_magnet_when_present() {
        let body = r#"
<rss>
  <channel>
    <item>
      <title>Show.S01E02.1080p.WEB</title>
      <link>https://tracker.example/torrents/123</link>
      <description><![CDATA[<a href="magnet:?xt=urn:btih:abcdef1234567890abcdef1234567890abcdef12&dn=Show">Magnet</a>]]></description>
      <enclosure url="https://tracker.example/download/123.torrent" length="999" type="application/x-bittorrent" />
    </item>
  </channel>
</rss>
"#;

        let results = parse(body, DownloadPreference::Auto);
        assert_eq!(results.len(), 1);
        assert_eq!(
            results[0].download_url.as_deref(),
            Some("magnet:?xt=urn:btih:abcdef1234567890abcdef1234567890abcdef12&dn=Show")
        );
        assert_eq!(
            results[0].provider_extra.get("info_hash"),
            Some(&serde_json::Value::from(
                "abcdef1234567890abcdef1234567890abcdef12"
            ))
        );
    }

    #[test]
    fn explicit_enclosure_preference_uses_torrent_file() {
        let body = r#"
<rss>
  <channel>
    <item>
      <title>Movie.2026.1080p.BluRay</title>
      <link>magnet:?xt=urn:btih:abcdef1234567890abcdef1234567890abcdef12</link>
      <enclosure url="https://tracker.example/download/123.torrent" length="42" type="application/x-bittorrent" />
    </item>
  </channel>
</rss>
"#;

        let results = parse(body, DownloadPreference::Enclosure);
        assert_eq!(results.len(), 1);
        assert_eq!(
            results[0].download_url.as_deref(),
            Some("https://tracker.example/download/123.torrent")
        );
    }

    #[test]
    fn filter_results_matches_query_and_episode_token() {
        let results = vec![
            SearchResult {
                title: "Show.S01E02.1080p.WEB".to_string(),
                link: None,
                download_url: None,
                size_bytes: None,
                published_at: None,
                grabs: None,
                languages: vec![],
                thumbs_up: None,
                thumbs_down: None,
                subtitles: vec![],
                password_hint: None,
                protected: None,
                provider_extra: HashMap::new(),
                guid: None,
                info_url: None,
                ..SearchResult::default()
            },
            SearchResult {
                title: "Other.S01E02.1080p.WEB".to_string(),
                link: None,
                download_url: None,
                size_bytes: None,
                published_at: None,
                grabs: None,
                languages: vec![],
                thumbs_up: None,
                thumbs_down: None,
                subtitles: vec![],
                password_hint: None,
                protected: None,
                provider_extra: HashMap::new(),
                guid: None,
                info_url: None,
                ..SearchResult::default()
            },
        ];

        let filtered = filter_results(
            results.into_iter(),
            &SearchRequest {
                query: "Show".to_string(),
                ids: HashMap::new(),
                facet: Some("series".to_string()),
                category: Some("tv".to_string()),
                categories: vec![],
                limit: 10,
                season: Some(1),
                episode: Some(2),
                absolute_episode: None,
                tagged_aliases: vec![],
                ..SearchRequest::default()
            },
            10,
        )
        .collect::<Vec<_>>();

        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].title, "Show.S01E02.1080p.WEB");
    }

    #[test]
    fn title_rewrite_rules_parse_in_order_and_ignore_comments_and_blanks() {
        let rules = parse_title_rewrite_rules(
            "# donghua numbering\n\n^Foo NF - (\\d{3}) => Foo - S05E$1\n\\[4K\\] => [2160p]\n",
        )
        .expect("rules parse");
        assert_eq!(rules.len(), 2);
        let (title, changed) = apply_title_rewrites(&rules, "Foo NF - 210 [4K]");
        assert!(changed);
        assert_eq!(title, "Foo - S05E210 [2160p]");
    }

    #[test]
    fn title_rewrite_leaves_non_matching_titles_alone() {
        let rules = parse_title_rewrite_rules("^Foo NF - (\\d{3}) => Foo - S05E$1").unwrap();
        let (title, changed) = apply_title_rewrites(&rules, "Bar.S01E02.1080p.WEB");
        assert!(!changed);
        assert_eq!(title, "Bar.S01E02.1080p.WEB");
    }

    #[test]
    fn title_rewrite_rule_without_separator_or_with_bad_regex_is_an_error() {
        assert!(parse_title_rewrite_rules("no separator here").is_err());
        assert!(parse_title_rewrite_rules("([unclosed => x").is_err());
        assert!(parse_title_rewrite_rules("").unwrap().is_empty());
    }

    #[test]
    fn rewritten_feed_item_keeps_the_original_title_in_provider_extra() {
        let body = r#"<?xml version="1.0"?><rss><channel><item>
            <title>[FSP] Battle Through The Heavens NF - 210 [4K]</title>
            <link>https://example.invalid/download/1.torrent</link>
        </item></channel></rss>"#;
        let rules = parse_title_rewrite_rules(
            "^\\[FSP\\] Battle Through The Heavens NF - (\\d{3}) \\[4K\\]( V2)?$ => [FSP] Battle Through The Heavens - S05E$1 [2160p]$2",
        )
        .unwrap();
        let results = parse_with(body, &rules);
        assert_eq!(results.len(), 1);
        assert_eq!(
            results[0].title,
            "[FSP] Battle Through The Heavens - S05E210 [2160p]"
        );
        assert_eq!(
            results[0]
                .provider_extra
                .get("original_title")
                .and_then(|v| v.as_str()),
            Some("[FSP] Battle Through The Heavens NF - 210 [4K]")
        );
        let untouched = parse(body, DownloadPreference::Auto);
        assert_eq!(
            untouched[0].title,
            "[FSP] Battle Through The Heavens NF - 210 [4K]"
        );
        assert!(!untouched[0].provider_extra.contains_key("original_title"));
    }

    #[test]
    fn title_rewrites_do_not_emit_blank_feed_items() {
        let body = r#"<rss><channel>
            <item><title>Remove.Me</title><link>https://example.invalid/1.torrent</link></item>
            <item><title>Keep.Me</title><link>https://example.invalid/2.torrent</link></item>
        </channel></rss>"#;
        for rule in [
            "^Remove\\.Me$ =>",
            "^Remove(\\.)Me$ => $missing",
            "^Remove\\.Me$ => ${1}",
        ] {
            let rules = parse_title_rewrite_rules(rule).unwrap();
            let results = parse_with(body, &rules);
            assert_eq!(results.len(), 1);
            assert_eq!(results[0].title, "Keep.Me");
        }
    }

    fn code(error: &Error) -> PluginErrorCode {
        scryer_plugin_pdk::error::plugin_error_from(error).code
    }

    #[test]
    fn a_refused_feed_names_the_configured_credential() {
        let cookie = Credentials {
            cookie: true,
            username: false,
        };
        let login = Credentials {
            cookie: false,
            username: true,
        };
        assert_eq!(
            code(&classify_feed_status(403, None, cookie)),
            PluginErrorCode::from(codes::INVALID_COOKIE)
        );
        assert_eq!(
            code(&classify_feed_status(401, None, login)),
            PluginErrorCode::from(codes::INVALID_USERNAME_PASSWORD)
        );
        assert_eq!(
            code(&classify_feed_status(401, None, Credentials::default())),
            PluginErrorCode::AuthFailed
        );
    }

    #[test]
    fn other_statuses_carry_their_codes() {
        let none = Credentials::default();
        assert_eq!(
            code(&classify_feed_status(404, None, none)),
            PluginErrorCode::from(codes::ENDPOINT_NOT_FOUND)
        );
        let limited = scryer_plugin_pdk::error::plugin_error_from(&classify_feed_status(
            429,
            Some("30"),
            none,
        ));
        assert_eq!(limited.code, PluginErrorCode::RateLimited);
        assert_eq!(limited.retry_after_seconds, Some(30));
        assert_eq!(
            code(&classify_feed_status(502, None, none)),
            PluginErrorCode::UpstreamUnavailable
        );
    }

    #[test]
    fn an_html_page_is_classified() {
        let cookie = Credentials {
            cookie: true,
            username: false,
        };
        let login = "<html><form><input type=\"password\" name=\"password\"></form></html>";
        assert_eq!(
            code(&check_feed_body(login, cookie).unwrap_err()),
            PluginErrorCode::from(codes::INVALID_COOKIE)
        );
        let challenge = "<!DOCTYPE html><html><div class=\"cf-challenge\"></div></html>";
        assert_eq!(
            code(&check_feed_body(challenge, cookie).unwrap_err()),
            PluginErrorCode::from(codes::CAPTCHA_REQUIRED)
        );
        assert_eq!(
            code(&check_feed_body("<html><body>synthetic</body></html>", cookie).unwrap_err()),
            PluginErrorCode::from(codes::INVALID_RESPONSE)
        );
        assert!(check_feed_body("<rss><channel></channel></rss>", cookie).is_ok());
    }

    #[test]
    fn a_body_that_is_not_a_feed_is_detected() {
        let mut releases = FeedReleases::new(
            "<rss><channel></item></channel></rss>",
            DownloadPreference::Auto,
            &[],
        );
        assert!(releases.next().is_none());
        assert!(
            releases.parse_failed,
            "a mismatched end tag is a parse failure"
        );
        assert!(!has_feed_root("synthetic plain text"));
        assert!(has_feed_root("<rss><channel></channel></rss>"));
    }

    #[test]
    fn a_bad_rewrite_rule_is_invalid_config() {
        let Err(error) = parse_title_rewrite_rules("no separator") else {
            panic!("the rule is rejected");
        };
        let error = scryer_plugin_pdk::error::plugin_error_from(&error);
        assert_eq!(error.code, PluginErrorCode::InvalidConfig);
        assert!(error.public_message.contains("title_rewrite_rules"));
    }
}
