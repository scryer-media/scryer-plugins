//! OpenSubtitles, as a WASI Preview 2 component.
//!
//! The plugin implements `scryer:subtitle/subtitle-provider@1.2.0`: two
//! exports carrying UTF-8 JSON (`describe` returns a `PluginDescriptor`,
//! `process` exchanges a `PluginCommandRequest` for a
//! `PluginCommandResponse`, and `process` is an `async func` on this world
//! revision), plus two imports: the shared `scryer:host/services@1.0.0` door
//! every non-archive family world uses for config, plugin state, and HTTP,
//! and the family-neutral typed `scryer:runtime/host@1.0.0` surface reached
//! through `scryer_plugin_pdk::runtime`.
//!
//! ## What the migration changed
//!
//! The previous artifact was a plain `cdylib` with four exported entry
//! points (`scryer_describe`, `scryer_validate_config`,
//! `scryer_subtitle_search`, `scryer_subtitle_download`) whose host services
//! arrived through the core-module `scryer:host/v1` pointer ABI. A component
//! has no exported linear memory for a host to slice, so both halves move onto
//! the canonical ABI: the four entry points collapse into one `process` export
//! dispatching the SDK's [`PluginSubtitleCommand`], and host services cross as
//! postcard `list<u8>` values through [`scryer_plugin_pdk::host`].
//!
//! Provider behaviour is unchanged — the same login/token lifecycle, the same
//! feature lookup and identifier preference, the same request pacing and
//! rate-limit accounting, the same language mapping and match hints. What used
//! to be a hard ABI failure is now the SDK's typed
//! [`PluginResult::Err`], classified the same way `validate_config` already
//! classified the identical message.
//!
//! ## `RUNTIME_STATE` is still instance-scoped
//!
//! [`RUNTIME_STATE`] caches the bearer token, the negotiated API base, and the
//! request pacing clock for the life of one guest instance. That was true of
//! the previous build too — neither runtime keeps a guest alive across
//! invocations — so the migration neither gains nor loses caching. It is
//! written down here because "a component is instantiated per invocation" is
//! the thing that makes the `TOKEN_LIFETIME_SECONDS` window look more useful
//! than it is: the token is reused within a single `process` call, across the
//! login, download, and content-fetch hops, and nowhere else.
//!
//! ## No host archive extraction here
//!
//! The download endpoint returns a plain `srt` document, so there is nothing
//! to route through [`scryer_plugin_pdk::host::archive_extract`] and the
//! plugin does not enable the PDK's `archive-extract` feature.

use std::borrow::Cow;
use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeSet, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use scryer_plugin_pdk::held::{self, HeldBody, HeldPayload};
use scryer_plugin_pdk::json::{AnswerSummary, content_type};
use scryer_plugin_pdk::sdk::command::{PluginSubtitleCommand, PluginSubtitleCommandResult};
use scryer_plugin_pdk::{HttpRequest, HttpResponse, codes, config, http, plugin_error};
use scryer_plugin_sdk::current_sdk_constraint;
use scryer_plugin_sdk::{
    ConfigFieldDef, ConfigFieldType, ConfigFieldValueSource, PluginDescriptor, PluginError,
    PluginErrorCode, PluginHostBindingId, PluginResult, ProviderDescriptor, SDK_VERSION,
    SubtitleCapabilities, SubtitleDescriptor, SubtitleMatchHint, SubtitleMatchHintKind,
    SubtitlePluginCandidate, SubtitlePluginDownloadRequest, SubtitlePluginDownloadResponse,
    SubtitlePluginSearchRequest, SubtitlePluginSearchResponse, SubtitlePluginValidateConfigRequest,
    SubtitlePluginValidateConfigResponse, SubtitleProviderMode, SubtitleQueryMediaKind,
    SubtitleValidateConfigStatus,
};
use serde::{Deserialize, Serialize};

wit_bindgen::generate!({
    // Fully qualified: `path` resolves two packages, so a bare world name is
    // ambiguous even though only one of them declares a world.
    world: "scryer:subtitle/subtitle-provider@1.2.0",
    // Three packages, three paths, matching the host's own bindgen: the shared
    // `scryer:host` package is listed first so the family package's
    // `import scryer:host/services@1.0.0` resolves against it.
    path: [
        "../../pdk/scryer-plugin-pdk/wit/host-v1.0.0",
        "../../pdk/scryer-plugin-pdk/wit/runtime-v1.0.0",
        "../../pdk/scryer-plugin-pdk/wit/payload-v1.0.0",
        "../../pdk/scryer-plugin-pdk/wit/subtitle-v1.2.0",
    ],
    // The shared host package lives in its own WIT package, so wit-bindgen
    // asks explicitly whether to generate for it. Yes: the PDK holds only a
    // `fn` pointer and the entry macro binds it to this module's
    // `scryer::host::services::host-call`.
    generate_all,
});

scryer_plugin_pdk::scryer_subtitle_v1_2_component_main!(
    descriptor = descriptor,
    handler = handle_subtitle_command,
);

const DEFAULT_API_BASE: &str = "https://api.opensubtitles.com/api/v1";
const TOKEN_LIFETIME_SECONDS: u64 = 11 * 60 * 60;
const DEFAULT_RETRY_AFTER_SECONDS: u64 = 10;
/// The most of a refusal that is read for what it blames.
const MAX_REFUSAL_BYTES: usize = 64 * 1024;
const MAX_RATE_LIMIT_WAIT_SECONDS: u64 = 10;
const MIN_API_REQUEST_INTERVAL_MILLIS: u64 = 1_500;
const USER_AGENT: &str = concat!(env!("CARGO_PKG_NAME"), " v", env!("CARGO_PKG_VERSION"));
const FEATURE_LOOKUP_TITLE_VARIANTS: &[(&str, &[&str])] = &[
    ("superman and lois", &["Superman & Lois"]),
    ("law and order", &["Law & Order"]),
    (
        "marvels agents of shield",
        &["Marvel's Agents of S.H.I.E.L.D."],
    ),
];

static RUNTIME_STATE: OnceLock<Mutex<RuntimeState>> = OnceLock::new();

#[derive(Default)]
struct RuntimeState {
    token: Option<String>,
    token_expires_at: u64,
    auth_fingerprint: Option<String>,
    api_base: String,
    rate_limited_until: Option<u64>,
    last_api_request_at: Option<Instant>,
}

#[derive(Clone)]
struct OpenSubtitlesConfig {
    api_key: String,
    username: String,
    password: String,
    enable_hash_lookup: bool,
}

#[derive(Serialize)]
struct LoginRequestBody<'a> {
    username: &'a str,
    password: &'a str,
}

#[derive(Deserialize)]
struct LoginResponse {
    token: String,
    base_url: Option<String>,
}

#[derive(Deserialize)]
struct SearchResponse {
    data: Vec<SearchResult>,
}

#[derive(Deserialize)]
struct SearchResult {
    attributes: SearchAttributes,
}

#[derive(Deserialize)]
struct SearchAttributes {
    language: Option<String>,
    hearing_impaired: Option<bool>,
    foreign_parts_only: Option<bool>,
    ai_translated: Option<bool>,
    machine_translated: Option<bool>,
    release: Option<String>,
    uploader: Option<SearchUploader>,
    download_count: Option<i64>,
    files: Vec<SearchFile>,
    #[serde(default)]
    moviehash_match: bool,
    feature_details: Option<FeatureDetails>,
}

#[derive(Deserialize)]
struct SearchUploader {
    name: Option<String>,
}

#[derive(Deserialize)]
struct SearchFile {
    file_id: i64,
}

#[derive(Deserialize)]
struct FeatureDetails {
    movie_name: Option<String>,
    #[allow(dead_code)]
    #[serde(default, deserialize_with = "deserialize_optional_provider_i32")]
    year: Option<i32>,
    #[serde(default, deserialize_with = "deserialize_optional_provider_i32")]
    season_number: Option<i32>,
    #[serde(default, deserialize_with = "deserialize_optional_provider_i32")]
    episode_number: Option<i32>,
    #[serde(default)]
    feature_type: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_provider_i64")]
    imdb_id: Option<i64>,
    #[serde(default, deserialize_with = "deserialize_optional_provider_i64")]
    tmdb_id: Option<i64>,
    #[serde(default, deserialize_with = "deserialize_optional_provider_i64")]
    parent_imdb_id: Option<i64>,
    #[serde(default)]
    parent_title: Option<String>,
}

#[derive(Deserialize)]
struct FeatureLookupResponse {
    data: Vec<FeatureLookupResult>,
}

#[derive(Deserialize)]
struct FeatureLookupResult {
    id: String,
    /// `movie`, `tvshow` or `episode` on title queries.
    #[serde(default, rename = "type")]
    kind: Option<String>,
    attributes: FeatureLookupAttributes,
}

#[derive(Deserialize)]
struct FeatureLookupAttributes {
    title: Option<String>,
    #[serde(default)]
    original_title: Option<String>,
    #[serde(default)]
    title_aka: Vec<String>,
    /// `Movie`, `Tvshow` or `Episode`; id lookups carry this instead of `type`.
    #[serde(default)]
    feature_type: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_provider_i32")]
    year: Option<i32>,
    #[serde(default, deserialize_with = "deserialize_optional_provider_i64")]
    imdb_id: Option<i64>,
    #[serde(default, deserialize_with = "deserialize_optional_provider_i64")]
    tmdb_id: Option<i64>,
}

fn deserialize_optional_provider_i32<'de, D>(deserializer: D) -> Result<Option<i32>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(
        deserialize_optional_provider_i64(deserializer)?
            .and_then(|value| i32::try_from(value).ok()),
    )
}

fn deserialize_optional_provider_i64<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    let Some(value) = value else {
        return Ok(None);
    };

    let parsed = match value {
        serde_json::Value::Number(number) => number.as_i64(),
        serde_json::Value::String(value) => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                None
            } else {
                trimmed.parse::<i64>().ok()
            }
        }
        _ => None,
    };
    Ok(parsed)
}

#[derive(Serialize)]
struct DownloadRequestBody {
    file_id: i64,
    sub_format: &'static str,
}

#[derive(Deserialize)]
struct DownloadResponse {
    link: String,
}

/// One `process` invocation, dispatched by operation.
///
/// This is the whole of the world's request surface: `describe` is owned by
/// the PDK entry macro, and every operational failure is reported in-band
/// through [`PluginResult`], never as a world-level `invocation-error`.
async fn handle_subtitle_command(command: PluginSubtitleCommand) -> PluginSubtitleCommandResult {
    match command {
        PluginSubtitleCommand::ValidateConfig(request) => {
            PluginSubtitleCommandResult::ValidateConfig(PluginResult::Ok(validate_config(&request)))
        }
        PluginSubtitleCommand::Search(request) => {
            PluginSubtitleCommandResult::Search(search(&request))
        }
        PluginSubtitleCommand::Download(request) => {
            PluginSubtitleCommandResult::Download(download(&request).await)
        }
        // OpenSubtitles is a catalog provider: it serves subtitles that
        // already exist upstream and has no generator. The host reads
        // `SubtitleCapabilities::mode` and never routes a generate here, so
        // this arm answers in-band rather than trapping.
        PluginSubtitleCommand::Generate(_) => {
            PluginSubtitleCommandResult::Generate(PluginResult::Err(
                plugin_error(
                    PluginErrorCode::Unsupported,
                    "OpenSubtitles is a catalog subtitle provider and cannot generate subtitles",
                )
                .debug("SubtitleProviderMode::Catalog advertises no generate capability")
                .build(),
            ))
        }
        // Alignment moved into this envelope when the subtitle-sync plugin
        // migrated off its own transport, so every subtitle provider now sees
        // the operation whether or not it can serve one. OpenSubtitles cannot: it has
        // no audio decoder and advertises no `sync` capability. Same in-band
        // refusal as `Generate`, for the same reason.
        PluginSubtitleCommand::Sync(_) => PluginSubtitleCommandResult::Sync(PluginResult::Err(
            plugin_error(
                PluginErrorCode::Unsupported,
                "OpenSubtitles cannot align subtitles",
            )
            .debug("SubtitleCapabilities::sync is None for this provider")
            .build(),
        )),
        PluginSubtitleCommand::Cleanup(_) => {
            PluginSubtitleCommandResult::Cleanup(PluginResult::Err(
                plugin_error(
                    PluginErrorCode::Unsupported,
                    "OpenSubtitles cannot repair subtitles",
                )
                .debug("SubtitleCapabilities::supports_text_cleanup is false for this provider")
                .build(),
            ))
        }
    }
}

fn validate_config(
    _request: &SubtitlePluginValidateConfigRequest,
) -> SubtitlePluginValidateConfigResponse {
    match OpenSubtitlesConfig::from_host() {
        Ok(config) => {
            clear_token();
            match validate_authenticated_session(&config) {
                Ok(()) => SubtitlePluginValidateConfigResponse {
                    status: SubtitleValidateConfigStatus::Valid,
                    message: None,
                    retry_after_seconds: None,
                },
                Err(error) => validation_error_response(&error),
            }
        }
        Err(error) => SubtitlePluginValidateConfigResponse {
            status: SubtitleValidateConfigStatus::InvalidConfig,
            message: Some(error),
            retry_after_seconds: None,
        },
    }
}

fn search(request: &SubtitlePluginSearchRequest) -> PluginResult<SubtitlePluginSearchResponse> {
    let config = match OpenSubtitlesConfig::from_host() {
        Ok(config) => config,
        Err(error) => return PluginResult::Err(classify_error(error)),
    };
    match search_subtitles_impl(&config, request) {
        Ok(results) => PluginResult::Ok(SubtitlePluginSearchResponse { results }),
        Err(error) => PluginResult::Err(classify_error(error)),
    }
}

async fn download(
    request: &SubtitlePluginDownloadRequest,
) -> PluginResult<SubtitlePluginDownloadResponse> {
    let config = match OpenSubtitlesConfig::from_host() {
        Ok(config) => config,
        Err(error) => return PluginResult::Err(classify_error(error)),
    };
    match download_subtitle_impl(&config, request).await {
        Ok(response) => PluginResult::Ok(response),
        Err(error) => PluginResult::Err(error),
    }
}

/// The typed counterpart of [`validation_error_response`].
///
/// It reads the same messages `http_error` produces and reaches the same
/// verdicts, so a search or download failure and a validation failure
/// describe the same problem the same way. The message itself can carry
/// upstream text and the API host, so it goes to the debug detail; the public
/// sentence is fixed per verdict. Configuration messages are the plugin's own
/// wording and stay public.
fn classify_error(error: String) -> PluginError {
    let (code, public_message): (PluginErrorCode, &str) = if error.contains(API_KEY_REJECTED) {
        (
            codes::INVALID_API_KEY.into(),
            "OpenSubtitles rejected the API key.",
        )
    } else if error.contains(CREDENTIALS_REJECTED) {
        (
            codes::INVALID_USERNAME_PASSWORD.into(),
            "OpenSubtitles rejected the username or password.",
        )
    } else if error.contains("authentication failed") {
        (
            PluginErrorCode::AuthFailed,
            "OpenSubtitles rejected the credentials.",
        )
    } else if error.contains(QUOTA_REACHED) {
        (
            codes::QUOTA_EXCEEDED.into(),
            "The OpenSubtitles daily download quota is used up.",
        )
    } else if error.contains("rate limited") {
        let mut builder = plugin_error(
            PluginErrorCode::RateLimited,
            "OpenSubtitles is rate limiting requests.",
        )
        .debug(&error);
        if let Some(seconds) = retry_after_from_message(&error) {
            builder = builder.retry_after_seconds(seconds);
        }
        return builder.build();
    } else if error.contains("required")
        || error.contains("missing")
        || error == EMAIL_USERNAME_ERROR
    {
        return plugin_error(PluginErrorCode::InvalidConfig, error).build();
    } else if error.contains(TLS_FAILED) {
        (
            codes::TLS_ERROR.into(),
            "A secure connection to OpenSubtitles could not be established.",
        )
    } else if error.contains("request failed") {
        (
            PluginErrorCode::UpstreamUnavailable,
            "OpenSubtitles could not be reached.",
        )
    } else if error.contains(SERVER_ERROR) {
        (
            PluginErrorCode::UpstreamUnavailable,
            "OpenSubtitles answered with a server error.",
        )
    } else if error.contains("parse error") {
        (
            codes::INVALID_RESPONSE.into(),
            "OpenSubtitles returned a response Scryer could not read.",
        )
    } else {
        (
            PluginErrorCode::Temporary,
            "The OpenSubtitles request could not be completed.",
        )
    };
    plugin_error(code, public_message).debug(error).build()
}

/// Phrases `http_error` writes and `classify_error` reads back.
const API_KEY_REJECTED: &str = "rejected the API key";
const CREDENTIALS_REJECTED: &str = "rejected the username or password";
const QUOTA_REACHED: &str = "daily quota reached";
const SERVER_ERROR: &str = "server error";
const TLS_FAILED: &str = "request failed (tls)";

fn retry_after_from_message(error: &str) -> Option<i64> {
    let (_, tail) = error.split_once("retry after ")?;
    tail.trim_end_matches('s').trim().parse::<i64>().ok()
}

impl OpenSubtitlesConfig {
    fn from_host() -> Result<Self, String> {
        let api_key = config_required_string("api_key")?;
        let username = config_required_string("username")?;
        validate_username(&username)?;
        let password = config_required_string("password")?;
        Ok(Self {
            api_key,
            username,
            password,
            enable_hash_lookup: config_bool("enable_hash_lookup", true),
        })
    }
}

fn descriptor() -> PluginDescriptor {
    PluginDescriptor {
        id: "opensubtitles".to_string(),
        name: "OpenSubtitles".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        sdk_version: SDK_VERSION.to_string(),
        sdk_constraint: current_sdk_constraint(),
        socket_permissions: vec![],
        settings: vec![],
        provider: ProviderDescriptor::Subtitle(SubtitleDescriptor {
            provider_type: "opensubtitles".to_string(),
            provider_aliases: vec![],
            config_fields: vec![
                ConfigFieldDef {
                    key: "api_key".to_string(),
                    label: "OpenSubtitles API Key".to_string(),
                    field_type: ConfigFieldType::Password,
                    required: true,
                    default_value: None,
                    value_source: ConfigFieldValueSource::HostBinding,
                    host_binding: Some(PluginHostBindingId::SmgOpenSubtitlesApiKey),
                    role: None,
                    options: vec![],
                    help_text: Some(
                        "Provided by SMG for the built-in OpenSubtitles plugin.".to_string(),
                    ),
                    ..Default::default()
                },
                ConfigFieldDef {
                    key: "username".to_string(),
                    label: "Username".to_string(),
                    field_type: ConfigFieldType::String,
                    required: true,
                    default_value: None,
                    value_source: ConfigFieldValueSource::User,
                    host_binding: None,
                    role: None,
                    options: vec![],
                    help_text: Some("OpenSubtitles account username.".to_string()),
                    ..Default::default()
                },
                ConfigFieldDef {
                    key: "password".to_string(),
                    label: "Password".to_string(),
                    field_type: ConfigFieldType::Password,
                    required: true,
                    default_value: None,
                    value_source: ConfigFieldValueSource::User,
                    host_binding: None,
                    role: None,
                    options: vec![],
                    help_text: Some("OpenSubtitles account password.".to_string()),
                    ..Default::default()
                },
                ConfigFieldDef {
                    key: "enable_hash_lookup".to_string(),
                    label: "Enable Hash Lookup".to_string(),
                    field_type: ConfigFieldType::Bool,
                    required: false,
                    default_value: Some("true".to_string()),
                    value_source: ConfigFieldValueSource::User,
                    host_binding: None,
                    role: None,
                    options: vec![],
                    help_text: Some(
                        "Use OpenSubtitles file-hash lookups when available.".to_string(),
                    ),
                    ..Default::default()
                },
            ],
            default_base_url: None,
            allowed_hosts: vec!["*.opensubtitles.com".to_string()],
            capabilities: SubtitleCapabilities {
                mode: SubtitleProviderMode::Catalog,
                supported_media_kinds: vec![
                    SubtitleQueryMediaKind::Movie,
                    SubtitleQueryMediaKind::Episode,
                ],
                recommended_facets: vec!["movie".to_string(), "series".to_string()],
                supports_hash_lookup: true,
                supports_forced: true,
                supports_hearing_impaired: true,
                supports_ai_translated: true,
                supports_machine_translated: true,
                supported_languages: vec![],
                ..SubtitleCapabilities::default()
            },
        }),
    }
}

/// Most `/subtitles` and `/features` requests one search makes. Requests are
/// spaced `MIN_API_REQUEST_INTERVAL_MILLIS` apart and the host gives a search
/// call 30 seconds, so the fallbacks stop well inside that.
const MAX_SEARCH_REQUESTS: usize = 8;
/// Most title lookups (`/features?query=`) one search makes when it has no
/// identifier. After an empty identifier search it makes one: the request
/// title, matched against OpenSubtitles' alternate titles as well.
const MAX_FEATURE_LOOKUPS: usize = 3;
/// Most extra scoped IMDb ids (anime specials and movies mapped onto an
/// episode) searched directly.
const MAX_SCOPED_IMDB_SEARCHES: usize = 2;

fn search_subtitles_impl(
    config: &OpenSubtitlesConfig,
    request: &SubtitlePluginSearchRequest,
) -> Result<Vec<SubtitlePluginCandidate>, String> {
    SubtitleSearch::new(ApiTransport { config }, request, config.enable_hash_lookup).run()
}

/// The two OpenSubtitles endpoints a search reads, behind a seam so the
/// fallback order is testable without the network.
trait SearchTransport {
    fn subtitles(
        &mut self,
        params: &[(&'static str, String)],
    ) -> Result<Vec<SearchAttributes>, String>;
    fn features(
        &mut self,
        params: &[(&'static str, String)],
    ) -> Result<Vec<FeatureLookupResult>, String>;
}

struct ApiTransport<'a> {
    config: &'a OpenSubtitlesConfig,
}

impl SearchTransport for ApiTransport<'_> {
    fn subtitles(
        &mut self,
        params: &[(&'static str, String)],
    ) -> Result<Vec<SearchAttributes>, String> {
        let response = send_request_json(self.config, "GET", "subtitles", Some(params), None)?;
        if response.status_code() >= 400 {
            return Err(http_error(self.config, "search", &response));
        }
        let body: SearchResponse = scryer_plugin_pdk::json::from_slice(response.body_bytes())
            .map_err(|error| format!("OpenSubtitles search parse error: {error}"))?;
        Ok(body
            .data
            .into_iter()
            .map(|result| result.attributes)
            .collect())
    }

    fn features(
        &mut self,
        params: &[(&'static str, String)],
    ) -> Result<Vec<FeatureLookupResult>, String> {
        let response = send_request_json(self.config, "GET", "features", Some(params), None)?;
        if response.status_code() >= 400 {
            return Err(http_error(self.config, "feature lookup", &response));
        }
        let body: FeatureLookupResponse =
            scryer_plugin_pdk::json::from_slice(response.body_bytes())
                .map_err(|error| format!("OpenSubtitles feature lookup parse error: {error}"))?;
        Ok(body.data)
    }
}

/// One `/subtitles` query and the checks its rows must pass.
#[derive(Default)]
struct SearchAttempt {
    /// Identifying params; languages, translation filters and the file hash
    /// are added when the query is sent.
    params: Vec<(&'static str, String)>,
    movie_identifier_match: bool,
    series_identifier_match: bool,
    /// Rows must carry this episode number (the absolute-number fallback).
    episode_number: Option<i32>,
    /// Rows must be filed under the requested series. TMDB numbers TV shows
    /// and movies separately, so a bare TMDB parent id can name another show.
    verify_parent: bool,
    /// Rows must be exactly this feature (a scoped IMDb id).
    feature_imdb_id: Option<i64>,
    /// Rows must be the movie with this TMDB id.
    movie_tmdb_id: Option<i64>,
}

/// A series identifier `/subtitles` can scope episodes by.
struct SeriesAnchor {
    key: &'static str,
    id: String,
    verify_parent: bool,
}

impl SeriesAnchor {
    fn episode_attempt(&self, season: Option<i32>, episode: Option<i32>) -> SearchAttempt {
        let mut params = vec![(self.key, self.id.clone())];
        if let Some(season) = season {
            params.push(("season_number", season.to_string()));
        }
        if let Some(episode) = episode {
            params.push(("episode_number", episode.to_string()));
        }
        SearchAttempt {
            params,
            series_identifier_match: true,
            verify_parent: self.verify_parent,
            ..SearchAttempt::default()
        }
    }

    /// No season: OpenSubtitles files some anime by absolute number, either
    /// inside the season (S02E38) or all under season one (S01E892).
    fn absolute_attempt(&self, absolute: i32) -> SearchAttempt {
        SearchAttempt {
            params: vec![
                (self.key, self.id.clone()),
                ("episode_number", absolute.to_string()),
            ],
            series_identifier_match: true,
            verify_parent: self.verify_parent,
            episode_number: Some(absolute),
            ..SearchAttempt::default()
        }
    }
}

#[derive(Clone, Copy)]
enum FeatureKind {
    Movie,
    Tvshow,
}

impl FeatureKind {
    fn query_type(self) -> &'static str {
        match self {
            FeatureKind::Movie => "movie",
            FeatureKind::Tvshow => "tvshow",
        }
    }

    /// Title queries report the kind as `type`, id lookups as `feature_type`.
    fn matches(self, result: &FeatureLookupResult) -> bool {
        match result
            .kind
            .as_deref()
            .or(result.attributes.feature_type.as_deref())
        {
            Some(kind) => kind.eq_ignore_ascii_case(self.query_type()),
            None => true,
        }
    }
}

struct FeatureMatch {
    id: String,
    imdb_id: Option<i64>,
    tmdb_id: Option<i64>,
}

impl FeatureMatch {
    /// Whether an identifier search already covered this feature.
    fn already_searched(&self, imdb_id: Option<&str>, tmdb_id: Option<i64>) -> bool {
        let imdb_id = imdb_id.and_then(|id| id.parse::<i64>().ok());
        (imdb_id.is_some() && self.imdb_id == imdb_id)
            || (tmdb_id.is_some() && self.tmdb_id == tmdb_id)
    }
}

/// One search: the identifier query first, then fallbacks while nothing has
/// been found, within [`MAX_SEARCH_REQUESTS`].
///
/// The request year never becomes a `year` filter. For an episode it is the
/// series premiere year, while OpenSubtitles filters on the episode's own air
/// year, so every episode that aired after the premiere year came back empty.
/// The identifiers already pin the feature; the year only ranks feature
/// lookups in [`SubtitleSearch::find_feature`]. Bazarr's provider omits it the
/// same way.
struct SubtitleSearch<'a, T> {
    transport: T,
    request: &'a SubtitlePluginSearchRequest,
    requested_languages: Vec<String>,
    provider_languages: Vec<String>,
    /// Sent with the first query only.
    file_hash: Option<String>,
    remaining_requests: usize,
}

impl<'a, T: SearchTransport> SubtitleSearch<'a, T> {
    fn new(
        transport: T,
        request: &'a SubtitlePluginSearchRequest,
        enable_hash_lookup: bool,
    ) -> Self {
        let requested_languages: Vec<String> = request
            .languages
            .iter()
            .filter_map(|language| normalize_subtitle_language_code(language))
            .collect();
        let provider_languages = requested_languages
            .iter()
            .filter_map(|language| to_opensubtitles_language(language))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        Self {
            transport,
            request,
            requested_languages,
            provider_languages,
            file_hash: request.file_hash.clone().filter(|_| enable_hash_lookup),
            remaining_requests: MAX_SEARCH_REQUESTS,
        }
    }

    fn run(mut self) -> Result<Vec<SubtitlePluginCandidate>, String> {
        match self.request.media_kind {
            SubtitleQueryMediaKind::Movie => self.search_movie(),
            SubtitleQueryMediaKind::Episode => self.search_episode(),
        }
    }

    fn search_movie(&mut self) -> Result<Vec<SubtitlePluginCandidate>, String> {
        let request = self.request;
        let imdb = request.imdb_id.as_deref().and_then(sanitize_imdb_id);
        let tmdb = first_numeric_external_id(request, "tmdb");

        if let Some(imdb) = &imdb {
            let found = self.attempt(SearchAttempt {
                params: vec![("imdb_id", imdb.clone())],
                movie_identifier_match: true,
                ..SearchAttempt::default()
            })?;
            if !found.is_empty() {
                return Ok(found);
            }
        }
        if let Some(tmdb) = tmdb {
            let found = self.attempt(SearchAttempt {
                params: vec![("tmdb_id", tmdb.to_string())],
                movie_identifier_match: true,
                movie_tmdb_id: Some(tmdb),
                ..SearchAttempt::default()
            })?;
            if !found.is_empty() {
                return Ok(found);
            }
        }

        let has_identifier = imdb.is_some() || tmdb.is_some();
        match self.find_feature(FeatureKind::Movie, has_identifier)? {
            Some(feature) if !feature.already_searched(imdb.as_deref(), tmdb) => {
                self.attempt(SearchAttempt {
                    params: vec![("id", feature.id)],
                    movie_identifier_match: true,
                    ..SearchAttempt::default()
                })
            }
            Some(_) => Ok(Vec::new()),
            None if !has_identifier => self.attempt(SearchAttempt {
                params: vec![("query", request.title.clone())],
                ..SearchAttempt::default()
            }),
            None => Ok(Vec::new()),
        }
    }

    fn search_episode(&mut self) -> Result<Vec<SubtitlePluginCandidate>, String> {
        let request = self.request;
        let series_imdb = request
            .series_imdb_id
            .as_deref()
            .or(request.imdb_id.as_deref())
            .and_then(sanitize_imdb_id);
        let series_tmdb = first_numeric_external_id(request, "tmdb");

        let mut anchors = Vec::new();
        if let Some(imdb) = &series_imdb {
            anchors.push(SeriesAnchor {
                key: "parent_imdb_id",
                id: imdb.clone(),
                verify_parent: false,
            });
        }
        // OpenSubtitles sometimes files a show's episodes under a different
        // IMDb parent than TMDB and Scryer carry; its TMDB parent still holds.
        if let Some(tmdb) = series_tmdb {
            anchors.push(SeriesAnchor {
                key: "parent_tmdb_id",
                id: tmdb.to_string(),
                verify_parent: true,
            });
        }
        for anchor in &anchors {
            let found = self.attempt(anchor.episode_attempt(request.season, request.episode))?;
            if !found.is_empty() {
                return Ok(found);
            }
        }

        if let Some(feature) = self.find_feature(FeatureKind::Tvshow, !anchors.is_empty())?
            && !feature.already_searched(series_imdb.as_deref(), series_tmdb)
        {
            let anchor = SeriesAnchor {
                key: "parent_feature_id",
                id: feature.id,
                verify_parent: false,
            };
            let found = self.attempt(anchor.episode_attempt(request.season, request.episode))?;
            if !found.is_empty() {
                return Ok(found);
            }
            anchors.push(anchor);
        }

        if let Some(absolute) = anime_absolute_fallback(request) {
            for anchor in &anchors {
                let found = self.attempt(anchor.absolute_attempt(absolute))?;
                if !found.is_empty() {
                    return Ok(found);
                }
            }
        }

        for imdb in scoped_imdb_ids(request, series_imdb.as_deref())
            .into_iter()
            .take(MAX_SCOPED_IMDB_SEARCHES)
        {
            let feature_imdb_id = imdb.parse::<i64>().ok();
            let found = self.attempt(SearchAttempt {
                params: vec![("imdb_id", imdb)],
                movie_identifier_match: true,
                feature_imdb_id,
                ..SearchAttempt::default()
            })?;
            if !found.is_empty() {
                return Ok(found);
            }
        }

        Ok(Vec::new())
    }

    /// Looks the title up by name, the request title first and each title's
    /// plain form before its variants, and matches OpenSubtitles' title,
    /// original title and alternate titles. Once an identifier search has run,
    /// only a feature from the requested year counts, so a same-name remake is
    /// never used.
    fn find_feature(
        &mut self,
        kind: FeatureKind,
        require_year: bool,
    ) -> Result<Option<FeatureMatch>, String> {
        let year = self.request.year;
        if require_year && year.is_none() {
            return Ok(None);
        }

        let mut titles = collect_title_candidates(self.request);
        let request_title = normalize_title_for_match(&self.request.title);
        if let Some(position) = titles
            .iter()
            .position(|title| normalize_title_for_match(title) == request_title)
        {
            let title = titles.remove(position);
            titles.insert(0, title);
        }
        let wanted: HashSet<String> = titles
            .iter()
            .flat_map(|title| normalized_title_match_variants(title))
            .collect();
        let per_title: Vec<Vec<String>> = titles
            .iter()
            .map(|title| feature_lookup_queries(title))
            .collect();
        let plain = per_title.iter().filter_map(|queries| queries.first());
        let variants = per_title.iter().flat_map(|queries| queries.iter().skip(1));
        let mut queried = HashSet::new();
        let queries: Vec<String> = plain
            .chain(variants)
            .map(|query| query.to_lowercase())
            .filter(|query| queried.insert(query.clone()))
            .collect();

        let lookups = if require_year { 1 } else { MAX_FEATURE_LOOKUPS };
        for query in queries.into_iter().take(lookups) {
            if self.remaining_requests == 0 {
                break;
            }
            self.remaining_requests -= 1;
            let results = self
                .transport
                .features(&[("query", query), ("type", kind.query_type().to_string())])?;

            let mut fallback = None;
            for result in results {
                if !kind.matches(&result) || !feature_title_matches(&result.attributes, &wanted) {
                    continue;
                }
                let exact_year = year.is_some() && result.attributes.year == year;
                if !exact_year && (require_year || fallback.is_some()) {
                    continue;
                }
                let found = FeatureMatch {
                    id: result.id,
                    imdb_id: result.attributes.imdb_id,
                    tmdb_id: result.attributes.tmdb_id,
                };
                if exact_year {
                    return Ok(Some(found));
                }
                fallback = Some(found);
            }
            if fallback.is_some() {
                return Ok(fallback);
            }
        }

        Ok(None)
    }

    fn attempt(&mut self, attempt: SearchAttempt) -> Result<Vec<SubtitlePluginCandidate>, String> {
        if self.remaining_requests == 0 {
            return Ok(Vec::new());
        }
        self.remaining_requests -= 1;

        let mut params = attempt.params.clone();
        if let Some(hash) = self.file_hash.take() {
            params.push(("moviehash", hash));
        }
        if !self.provider_languages.is_empty() {
            params.push(("languages", self.provider_languages.join(",")));
        }
        append_translation_filter_params(
            &mut params,
            self.request.include_ai_translated,
            self.request.include_machine_translated,
        );
        params.sort_by(|left, right| left.0.cmp(right.0));

        let rows = self.transport.subtitles(&params)?;
        Ok(rows
            .into_iter()
            .filter(|attrs| self.row_passes(attrs, &attempt))
            .filter_map(|attrs| self.candidate(attrs, &attempt))
            .collect())
    }

    fn row_passes(&self, attrs: &SearchAttributes, attempt: &SearchAttempt) -> bool {
        let details = attrs.feature_details.as_ref();
        if attempt.episode_number.is_some()
            && details.and_then(|details| details.episode_number) != attempt.episode_number
        {
            return false;
        }
        if attempt.feature_imdb_id.is_some()
            && details.and_then(|details| details.imdb_id) != attempt.feature_imdb_id
        {
            return false;
        }
        if attempt.movie_tmdb_id.is_some()
            && !details.is_some_and(|details| {
                details.tmdb_id == attempt.movie_tmdb_id
                    && details
                        .feature_type
                        .as_deref()
                        .is_some_and(|kind| kind.eq_ignore_ascii_case("movie"))
            })
        {
            return false;
        }
        if attempt.verify_parent
            && !details.is_some_and(|details| self.is_requested_series(details))
        {
            return false;
        }
        true
    }

    fn is_requested_series(&self, details: &FeatureDetails) -> bool {
        let series_imdb = self
            .request
            .series_imdb_id
            .as_deref()
            .or(self.request.imdb_id.as_deref())
            .and_then(sanitize_imdb_id)
            .and_then(|id| id.parse::<i64>().ok());
        (series_imdb.is_some() && details.parent_imdb_id == series_imdb)
            || title_matches_query(details.parent_title.as_deref(), self.request)
    }

    fn candidate(
        &self,
        attrs: SearchAttributes,
        attempt: &SearchAttempt,
    ) -> Option<SubtitlePluginCandidate> {
        let request = self.request;
        let file = attrs.files.first()?;

        let ai_translated = attrs.ai_translated.unwrap_or(false);
        let machine_translated = attrs.machine_translated.unwrap_or(false);
        if ai_translated && !request.include_ai_translated {
            return None;
        }
        if machine_translated && !request.include_machine_translated {
            return None;
        }

        let hearing_impaired = attrs.hearing_impaired.unwrap_or(false);
        let forced = is_real_forced(attrs.foreign_parts_only.unwrap_or(false), hearing_impaired);
        let language = attrs
            .language
            .as_deref()
            .and_then(from_opensubtitles_language)
            .unwrap_or_default();
        if language.is_empty() {
            return None;
        }
        if !self.requested_languages.is_empty()
            && !self
                .requested_languages
                .iter()
                .any(|requested| same_subtitle_language(requested, &language))
        {
            return None;
        }

        let mut match_hints = Vec::new();
        if attrs.moviehash_match {
            match_hints.push(SubtitleMatchHint {
                kind: SubtitleMatchHintKind::Hash,
                value: None,
            });
        }
        if attempt.movie_identifier_match {
            match_hints.push(SubtitleMatchHint {
                kind: SubtitleMatchHintKind::ImdbId,
                value: None,
            });
        }
        if attempt.series_identifier_match {
            match_hints.push(SubtitleMatchHint {
                kind: SubtitleMatchHintKind::SeriesImdbId,
                value: None,
            });
        }
        if let Some(details) = &attrs.feature_details {
            if title_matches_query(details.movie_name.as_deref(), request) {
                match_hints.push(SubtitleMatchHint {
                    kind: SubtitleMatchHintKind::Title,
                    value: None,
                });
            }
            // An absolute-number row already passed the episode filter, so it
            // is the requested episode under OpenSubtitles' numbering.
            let same_episode = attempt.episode_number.is_some()
                || (request.season.is_some()
                    && request.episode.is_some()
                    && details.season_number == request.season
                    && details.episode_number == request.episode);
            if same_episode {
                match_hints.push(SubtitleMatchHint {
                    kind: SubtitleMatchHintKind::SeasonEpisode,
                    value: None,
                });
            }
        }

        Some(SubtitlePluginCandidate {
            provider_file_id: file.file_id.to_string(),
            language,
            release_info: attrs.release,
            hearing_impaired,
            forced,
            ai_translated,
            machine_translated,
            uploader: attrs.uploader.and_then(|uploader| uploader.name),
            download_count: attrs.download_count,
            match_hints,
        })
    }
}

/// The absolute number to retry an anime episode under when it differs from
/// the in-season number. Anime only: for other shows an absolute number can
/// be a real in-season number of the same season and fetch the wrong episode.
fn anime_absolute_fallback(request: &SubtitlePluginSearchRequest) -> Option<i32> {
    let is_anime = request
        .facet
        .as_deref()
        .is_some_and(|facet| facet.eq_ignore_ascii_case("anime"));
    let absolute = request.absolute_episode.filter(|absolute| *absolute > 0)?;
    (is_anime && request.episode != Some(absolute)).then_some(absolute)
}

fn first_numeric_external_id(request: &SubtitlePluginSearchRequest, source: &str) -> Option<i64> {
    request.external_ids.get(source)?.iter().find_map(|value| {
        let value = value.trim();
        (!value.is_empty() && value.chars().all(|ch| ch.is_ascii_digit()))
            .then(|| value.parse::<i64>().ok())
            .flatten()
    })
}

/// IMDb ids the host scoped to this episode beyond the series id, such as the
/// movie or OVA an anime special maps to.
fn scoped_imdb_ids(
    request: &SubtitlePluginSearchRequest,
    series_imdb: Option<&str>,
) -> Vec<String> {
    let mut seen = HashSet::new();
    request
        .external_ids
        .get("imdb")
        .into_iter()
        .flatten()
        .filter_map(|value| sanitize_imdb_id(value))
        .filter(|id| Some(id.as_str()) != series_imdb && seen.insert(id.clone()))
        .collect()
}

fn feature_title_matches(attributes: &FeatureLookupAttributes, wanted: &HashSet<String>) -> bool {
    attributes
        .title
        .iter()
        .chain(attributes.original_title.iter())
        .chain(attributes.title_aka.iter())
        .any(|title| wanted.contains(&normalize_title_for_match(title)))
}

fn is_real_forced(foreign_parts_only: bool, hearing_impaired: bool) -> bool {
    foreign_parts_only && !hearing_impaired
}

fn append_translation_filter_params(
    params: &mut Vec<(&'static str, String)>,
    include_ai_translated: bool,
    include_machine_translated: bool,
) {
    if !include_ai_translated {
        params.push(("ai_translated", "exclude".to_string()));
    }

    // OpenSubtitles redirects `machine_translated=exclude` to the same URL without
    // the parameter; ureq strips Authorization on redirects, so omit the default
    // and keep excluding machine-translated rows client-side.
    if include_machine_translated {
        params.push(("machine_translated", "include".to_string()));
    }
}

async fn download_subtitle_impl(
    config: &OpenSubtitlesConfig,
    request: &SubtitlePluginDownloadRequest,
) -> Result<SubtitlePluginDownloadResponse, PluginError> {
    let file_id = request
        .provider_file_id
        .trim()
        .parse::<i64>()
        .map_err(|error| classify_error(format!("invalid OpenSubtitles file id: {error}")))?;
    download_subtitle_file(config, file_id).await
}

/// A file the host did not hand over, by the host's own cause.
fn not_held(error: impl Into<scryer_plugin_pdk::Error>) -> PluginError {
    let error = error.into();
    let code = scryer_plugin_pdk::error::plugin_error_from(&error).code;
    let public = if code == PluginErrorCode::UpstreamUnavailable {
        "OpenSubtitles could not be reached."
    } else {
        "The OpenSubtitles file could not be fetched."
    };
    plugin_error(code, public)
        .debug(format!("OpenSubtitles download failed: {error}"))
        .build()
}

async fn download_subtitle_file(
    config: &OpenSubtitlesConfig,
    file_id: i64,
) -> Result<SubtitlePluginDownloadResponse, PluginError> {
    let response = send_request_json(
        config,
        "POST",
        "download",
        None,
        Some(
            scryer_plugin_pdk::json::to_vec(&DownloadRequestBody {
                file_id,
                sub_format: "srt",
            })
            .map_err(|error| {
                classify_error(format!("failed to encode download request: {error}"))
            })?,
        ),
    )
    .map_err(classify_error)?;
    if response.status_code() >= 400 {
        return Err(download_http_error(config, "download", &response));
    }

    let download: DownloadResponse = scryer_plugin_pdk::json::from_slice(response.body_bytes())
        .map_err(|error| classify_error(format!("OpenSubtitles download parse error: {error}")))?;

    let content_request = HttpRequest::new(&download.link).with_method("GET");
    let response = held::http(&content_request, HeldBody::new(), None)
        .await
        .map_err(not_held)?;
    let length = usize::try_from(response.body.len()).unwrap_or(usize::MAX);
    if response.status >= 400 {
        let api_key_named = response.status == 401
            && response
                .body
                .read_all(MAX_REFUSAL_BYTES)
                .is_ok_and(|body| names_api_key(response.status, &body));
        return Err(download_http_failure(
            "subtitle fetch",
            AnswerSummary::new(response.status, response.header("content-type"), length),
            api_key_named,
            parse_retry_after(|name| response.header(name)),
            current_token(config).is_some(),
            &current_api_host(),
        ));
    }

    let body = response.body.read_all(length).map_err(not_held)?;
    let content = match normalize_line_endings(&body) {
        Cow::Borrowed(_) => response.body,
        Cow::Owned(text) => HeldPayload::from_bytes(text.as_bytes()).map_err(not_held)?,
    };
    Ok(SubtitlePluginDownloadResponse {
        content_base64: String::new(),
        held_content: Some(content.into_reply()),
        format: "srt".to_string(),
        filename: None,
        content_type: Some("text/plain; charset=utf-8".to_string()),
    })
}

fn send_request_json(
    config: &OpenSubtitlesConfig,
    method: &str,
    path: &str,
    params: Option<&[(&str, String)]>,
    body: Option<Vec<u8>>,
) -> Result<HttpResponse, String> {
    ensure_authenticated(config)?;
    let mut auth_retry_used = false;
    let mut rate_limit_retry_used = false;

    loop {
        let response = send_request_once(config, method, path, params, body.clone())?;

        if response.status_code() == 401 && !auth_retry_used {
            clear_token();
            ensure_authenticated(config)?;
            auth_retry_used = true;
            continue;
        }

        if response.status_code() == 429 {
            let retry_after = retry_after_seconds(&response)
                .unwrap_or(DEFAULT_RETRY_AFTER_SECONDS)
                .max(1);
            record_rate_limit(retry_after);
            if rate_limit_retry_used || retry_after > MAX_RATE_LIMIT_WAIT_SECONDS {
                return Ok(response);
            }
            rate_limit_retry_used = true;
            continue;
        }

        clear_rate_limit();
        return Ok(response);
    }
}

fn send_request_once(
    config: &OpenSubtitlesConfig,
    method: &str,
    path: &str,
    params: Option<&[(&str, String)]>,
    body: Option<Vec<u8>>,
) -> Result<HttpResponse, String> {
    let mut url = current_api_base();
    url.push('/');
    url.push_str(path.trim_start_matches('/'));
    if let Some(params) = params {
        let query = encode_query(params);
        if !query.is_empty() {
            url.push('?');
            url.push_str(&query);
        }
    }

    let mut request = HttpRequest::new(&url)
        .with_method(method)
        .with_header("User-Agent", USER_AGENT)
        .with_header("Accept", "application/json")
        .with_header("Api-Key", &config.api_key);
    if let Some(token) = current_token(config) {
        request = request.with_header("authorization", format!("Bearer {token}"));
    }
    if body.is_some() {
        request = request.with_header("Content-Type", "application/json");
    }

    send_open_subtitles_request(&request, body)
}

fn ensure_authenticated(config: &OpenSubtitlesConfig) -> Result<(), String> {
    if current_token(config).is_some() {
        return Ok(());
    }

    let auth_fingerprint = config_auth_fingerprint(config);
    let login_request = HttpRequest::new(format!("{DEFAULT_API_BASE}/login"))
        .with_method("POST")
        .with_header("User-Agent", USER_AGENT)
        .with_header("Accept", "application/json")
        .with_header("Api-Key", &config.api_key)
        .with_header("Content-Type", "application/json");
    let body = scryer_plugin_pdk::json::to_vec(&LoginRequestBody {
        username: &config.username,
        password: &config.password,
    })
    .map_err(|error| format!("failed to encode login request: {error}"))?;
    let response = send_open_subtitles_request(&login_request, Some(body))?;

    if response.status_code() >= 400 {
        return Err(http_error(config, "login", &response));
    }

    let login: LoginResponse = scryer_plugin_pdk::json::from_slice(response.body_bytes())
        .map_err(|error| format!("OpenSubtitles login parse error: {error}"))?;
    let mut state = runtime_state()
        .lock()
        .map_err(|_| "OpenSubtitles runtime state is poisoned".to_string())?;
    state.token = Some(login.token);
    state.token_expires_at = now_epoch_seconds() + TOKEN_LIFETIME_SECONDS;
    state.auth_fingerprint = Some(auth_fingerprint);
    state.api_base = login
        .base_url
        .as_deref()
        .and_then(normalize_api_base)
        .unwrap_or_else(|| DEFAULT_API_BASE.to_string());
    Ok(())
}

fn validate_authenticated_session(config: &OpenSubtitlesConfig) -> Result<(), String> {
    ensure_authenticated(config)?;
    let response = send_request_json(config, "GET", "infos/user", None, None)?;
    if response.status_code() >= 400 {
        return Err(http_error(config, "user info", &response));
    }
    Ok(())
}

fn runtime_state() -> &'static Mutex<RuntimeState> {
    RUNTIME_STATE.get_or_init(|| {
        Mutex::new(RuntimeState {
            token: None,
            token_expires_at: 0,
            auth_fingerprint: None,
            api_base: DEFAULT_API_BASE.to_string(),
            rate_limited_until: None,
            last_api_request_at: None,
        })
    })
}

fn now_epoch_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default()
}

fn current_api_base() -> String {
    runtime_state()
        .lock()
        .ok()
        .map(|state| {
            if state.api_base.is_empty() {
                DEFAULT_API_BASE.to_string()
            } else {
                state.api_base.clone()
            }
        })
        .unwrap_or_else(|| DEFAULT_API_BASE.to_string())
}

fn current_token(config: &OpenSubtitlesConfig) -> Option<String> {
    let auth_fingerprint = config_auth_fingerprint(config);
    runtime_state().lock().ok().and_then(|state| {
        let now = now_epoch_seconds();
        if state.token_expires_at > now + 60
            && state.auth_fingerprint.as_deref() == Some(auth_fingerprint.as_str())
        {
            state.token.clone()
        } else {
            None
        }
    })
}

fn clear_token() {
    if let Ok(mut state) = runtime_state().lock() {
        state.token = None;
        state.token_expires_at = 0;
        state.auth_fingerprint = None;
    }
}

fn config_auth_fingerprint(config: &OpenSubtitlesConfig) -> String {
    let mut hasher = DefaultHasher::new();
    config.api_key.hash(&mut hasher);
    config.username.hash(&mut hasher);
    config.password.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

fn record_rate_limit(seconds: u64) {
    if let Ok(mut state) = runtime_state().lock() {
        let deadline = now_epoch_seconds() + seconds.max(1);
        state.rate_limited_until = Some(state.rate_limited_until.unwrap_or_default().max(deadline));
    }
}

fn clear_rate_limit() {
    if let Ok(mut state) = runtime_state().lock() {
        state.rate_limited_until = None;
    }
}

enum ApiRequestGate {
    Ready,
    Wait(Duration),
    RateLimited(u64),
}

fn send_open_subtitles_request(
    request: &HttpRequest,
    body: Option<Vec<u8>>,
) -> Result<HttpResponse, String> {
    wait_for_api_request_slot()?;
    http::request::<Vec<u8>>(request, body).map_err(|error| {
        let tls = scryer_plugin_pdk::error::plugin_error_from(&error).code
            == PluginErrorCode::from(codes::TLS_ERROR);
        if tls {
            format!("OpenSubtitles {TLS_FAILED}: {error}")
        } else {
            format!("OpenSubtitles request failed: {error}")
        }
    })
}

fn wait_for_api_request_slot() -> Result<(), String> {
    loop {
        match reserve_api_request_slot()? {
            ApiRequestGate::Ready => return Ok(()),
            ApiRequestGate::Wait(duration) => wait_duration(duration),
            ApiRequestGate::RateLimited(seconds) => return Err(rate_limit_message(seconds)),
        }
    }
}

fn reserve_api_request_slot() -> Result<ApiRequestGate, String> {
    let mut state = runtime_state()
        .lock()
        .map_err(|_| "OpenSubtitles runtime state is poisoned".to_string())?;

    let now_epoch = now_epoch_seconds();
    if let Some(deadline) = state.rate_limited_until {
        let remaining = deadline.saturating_sub(now_epoch);
        if remaining > MAX_RATE_LIMIT_WAIT_SECONDS {
            return Ok(ApiRequestGate::RateLimited(remaining));
        }
        if remaining > 0 {
            return Ok(ApiRequestGate::Wait(Duration::from_secs(remaining)));
        }
        state.rate_limited_until = None;
    }

    let min_interval = Duration::from_millis(MIN_API_REQUEST_INTERVAL_MILLIS);
    if let Some(last_request) = state.last_api_request_at {
        let elapsed = last_request.elapsed();
        if elapsed < min_interval {
            return Ok(ApiRequestGate::Wait(min_interval - elapsed));
        }
    }

    state.last_api_request_at = Some(Instant::now());
    Ok(ApiRequestGate::Ready)
}

fn wait_duration(duration: Duration) {
    if !duration.is_zero() {
        std::thread::sleep(duration);
    }
}

fn rate_limit_message(retry_after: u64) -> String {
    format!("OpenSubtitles rate limited — retry after {retry_after}s")
}

fn retry_after_seconds(response: &HttpResponse) -> Option<u64> {
    parse_retry_after(|name| response.headers().get(name).map(String::as_str))
}

fn parse_retry_after<'a>(header: impl Fn(&str) -> Option<&'a str>) -> Option<u64> {
    header("retry-after")
        .or_else(|| header("x-retry-after"))
        .and_then(|value| value.parse::<u64>().ok())
}

fn validation_error_response(error: &str) -> SubtitlePluginValidateConfigResponse {
    let public = classify_error(error.to_string()).public_message;
    let error = error.to_string();
    let response = validation_status(&error);
    SubtitlePluginValidateConfigResponse {
        message: Some(public),
        ..response
    }
}

fn validation_status(error: &str) -> SubtitlePluginValidateConfigResponse {
    if error.contains("authentication failed") {
        SubtitlePluginValidateConfigResponse {
            status: SubtitleValidateConfigStatus::AuthFailed,
            message: Some(error.to_string()),
            retry_after_seconds: None,
        }
    } else if error.contains("rate limited") {
        SubtitlePluginValidateConfigResponse {
            status: SubtitleValidateConfigStatus::RateLimited,
            message: Some(error.to_string()),
            retry_after_seconds: runtime_state()
                .lock()
                .ok()
                .and_then(|state| state.rate_limited_until)
                .map(|deadline| deadline.saturating_sub(now_epoch_seconds()) as i64),
        }
    } else if error.contains("required") || error.contains("missing") {
        SubtitlePluginValidateConfigResponse {
            status: SubtitleValidateConfigStatus::InvalidConfig,
            message: Some(error.to_string()),
            retry_after_seconds: None,
        }
    } else if error.contains("request failed") {
        SubtitlePluginValidateConfigResponse {
            status: SubtitleValidateConfigStatus::Unreachable,
            message: Some(error.to_string()),
            retry_after_seconds: None,
        }
    } else {
        SubtitlePluginValidateConfigResponse {
            status: SubtitleValidateConfigStatus::Unsupported,
            message: Some(error.to_string()),
            retry_after_seconds: None,
        }
    }
}

/// A failed step of a download: the `download` link request or the fetch of
/// the link it answered.
fn download_http_error(
    config: &OpenSubtitlesConfig,
    action: &str,
    response: &HttpResponse,
) -> PluginError {
    let body = response.body_bytes();
    download_http_failure(
        action,
        AnswerSummary::new(
            response.status_code(),
            content_type(response.headers()),
            body.len(),
        ),
        names_api_key(response.status_code(), body),
        retry_after_seconds(response),
        current_token(config).is_some(),
        &current_api_host(),
    )
}

/// The typed failure for a download step's error status.
///
/// A 404 means OpenSubtitles no longer has the file the search offered, so
/// it is `item_not_found` and the host stops asking for it. A 410 keeps its
/// own meaning here: the time-limited link expired, which the next download
/// call replaces with a fresh one. Every other status keeps the
/// classification it always had.
fn download_http_failure(
    action: &str,
    answer: AnswerSummary<'_>,
    api_key_named: bool,
    retry_after: Option<u64>,
    bearer_present: bool,
    api_host: &str,
) -> PluginError {
    if answer.status == 404 {
        return plugin_error(
            codes::ITEM_NOT_FOUND,
            "The OpenSubtitles subtitle file no longer exists.",
        )
        .debug(format_args!(
            "OpenSubtitles {action} returned {}",
            answer.describe()
        ))
        .build();
    }
    classify_error(describe_http_failure(
        action,
        answer,
        api_key_named,
        retry_after,
        bearer_present,
        api_host,
    ))
}

fn http_error(config: &OpenSubtitlesConfig, action: &str, response: &HttpResponse) -> String {
    let body = response.body_bytes();
    describe_http_failure(
        action,
        AnswerSummary::new(
            response.status_code(),
            content_type(response.headers()),
            body.len(),
        ),
        names_api_key(response.status_code(), body),
        retry_after_seconds(response),
        current_token(config).is_some(),
        &current_api_host(),
    )
}

/// Whether a 401 blames the `Api-Key` rather than the login. No other status
/// needs its body read.
fn names_api_key(status: u16, body: &[u8]) -> bool {
    status == 401
        && ["api key", "apikey", "api-key", "consume this service"]
            .iter()
            .any(|phrase| {
                body.windows(phrase.len())
                    .any(|window| window.eq_ignore_ascii_case(phrase.as_bytes()))
            })
}

/// The message for a failed OpenSubtitles call, worded so `classify_error`
/// and `validation_error_response` can read the verdict back.
///
/// OpenSubtitles answers a bad or missing `Api-Key` with 403, and a refused
/// login with 401 whose body says which half was wrong; any other 401 is a
/// bearer token it no longer accepts after the one re-login retry.
fn describe_http_failure(
    action: &str,
    answer: AnswerSummary<'_>,
    api_key_named: bool,
    retry_after: Option<u64>,
    bearer_present: bool,
    api_host: &str,
) -> String {
    let status = answer.status;
    match status {
        401 | 403 if api_key_named || status == 403 => format!(
            "OpenSubtitles {action} authentication failed: {API_KEY_REJECTED} on {api_host}: {}",
            answer.describe()
        ),
        401 if action == "login" => format!(
            "OpenSubtitles {action} authentication failed: {CREDENTIALS_REJECTED} on {api_host}: {}",
            answer.describe()
        ),
        401 => format!(
            "OpenSubtitles {action} authentication failed on {api_host} (bearer={}): {}",
            if bearer_present { "present" } else { "missing" },
            answer.describe()
        ),
        406 => format!(
            "OpenSubtitles {QUOTA_REACHED} during {action}: {}",
            answer.describe()
        ),
        410 => format!("OpenSubtitles {action} link expired"),
        429 => {
            let retry_after = retry_after.unwrap_or(DEFAULT_RETRY_AFTER_SECONDS);
            format!("OpenSubtitles rate limited — retry after {retry_after}s")
        }
        500..=599 => format!(
            "OpenSubtitles {action} failed ({SERVER_ERROR}): {}",
            answer.describe()
        ),
        _ => format!("OpenSubtitles {action} returned {}", answer.describe()),
    }
}

fn current_api_host() -> String {
    current_api_base()
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .split('/')
        .next()
        .filter(|host| !host.is_empty())
        .unwrap_or("unknown")
        .to_string()
}

fn normalize_api_base(base_url: &str) -> Option<String> {
    let trimmed = base_url.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    let normalized = if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
        trimmed.to_string()
    } else {
        format!("https://{trimmed}")
    };

    Some(if normalized.ends_with("/api/v1") {
        normalized
    } else {
        format!("{normalized}/api/v1")
    })
}

fn sanitize_imdb_id(imdb_id: &str) -> Option<String> {
    let trimmed = imdb_id
        .trim()
        .trim_start_matches("tt")
        .trim_start_matches('0');
    if trimmed.is_empty() || !trimmed.chars().all(|ch| ch.is_ascii_digit()) {
        return None;
    }
    Some(trimmed.to_string())
}

fn collect_title_candidates(request: &SubtitlePluginSearchRequest) -> Vec<String> {
    let mut candidates =
        Vec::with_capacity(request.title_candidates.len() + request.title_aliases.len() + 1);
    let mut seen = HashSet::new();

    for candidate in request
        .title_candidates
        .iter()
        .chain(std::iter::once(&request.title))
        .chain(request.title_aliases.iter())
    {
        let normalized = normalize_title_for_match(candidate);
        if normalized.is_empty() || !seen.insert(normalized) {
            continue;
        }
        candidates.push(candidate.trim().to_string());
    }

    candidates
}

fn normalize_title_for_match(title: &str) -> String {
    let normalized = title
        .chars()
        .fold(String::with_capacity(title.len()), |mut acc, ch| {
            if ch.is_alphanumeric() {
                acc.push(ch.to_ascii_lowercase());
            } else if ch == '&' {
                acc.push_str(" and ");
            } else if ch.is_whitespace() || matches!(ch, '.' | '-' | '_') {
                acc.push(' ');
            }
            acc
        });
    collapse_title_initialisms(normalized.split_whitespace().collect::<Vec<_>>()).join(" ")
}

fn collapse_title_initialisms(tokens: Vec<&str>) -> Vec<String> {
    let mut collapsed = Vec::with_capacity(tokens.len());
    let mut idx = 0;

    while idx < tokens.len() {
        if tokens[idx].len() == 1 && tokens[idx].chars().all(|ch| ch.is_ascii_alphabetic()) {
            let start = idx;
            while idx < tokens.len()
                && tokens[idx].len() == 1
                && tokens[idx].chars().all(|ch| ch.is_ascii_alphabetic())
            {
                idx += 1;
            }

            if idx - start > 1 {
                collapsed.push(tokens[start..idx].concat());
                continue;
            }

            idx = start;
        }

        collapsed.push(tokens[idx].to_string());
        idx += 1;
    }

    collapsed
}

fn feature_lookup_queries(title: &str) -> Vec<String> {
    let trimmed = title.trim();
    let mut queries = Vec::new();
    let mut seen = HashSet::new();

    let mut push_query = |candidate: String| {
        let trimmed_candidate = candidate.trim();
        let normalized = normalize_title_for_match(trimmed_candidate);
        let dedupe_key = trimmed_candidate.to_ascii_lowercase();
        if !trimmed_candidate.is_empty() && !normalized.is_empty() && seen.insert(dedupe_key) {
            queries.push(trimmed_candidate.to_string());
        }
    };

    push_query(trimmed.to_string());
    if trimmed.contains('&') {
        push_query(trimmed.replace('&', "and"));
    }
    if trimmed.to_ascii_lowercase().contains(" and ") {
        push_query(trimmed.replace(" and ", " & "));
        push_query(trimmed.replace(" And ", " & "));
    }

    let normalized = normalize_title_for_match(trimmed);
    if !normalized.is_empty() {
        push_query(normalized.clone());
    }

    for (canonical, variants) in FEATURE_LOOKUP_TITLE_VARIANTS {
        if normalized == *canonical {
            for variant in *variants {
                push_query((*variant).to_string());
            }
        }
    }

    queries
}

fn normalized_title_match_variants(title: &str) -> HashSet<String> {
    feature_lookup_queries(title)
        .into_iter()
        .map(|candidate| normalize_title_for_match(&candidate))
        .filter(|candidate| !candidate.is_empty())
        .collect()
}

fn title_matches_query(candidate: Option<&str>, query: &SubtitlePluginSearchRequest) -> bool {
    let Some(candidate) = candidate else {
        return false;
    };
    let candidate = normalize_title_for_match(candidate);
    collect_title_candidates(query)
        .into_iter()
        .any(|title| normalize_title_for_match(&title) == candidate)
}

fn normalize_subtitle_language_code(code: &str) -> Option<String> {
    let trimmed = code.trim();
    if trimmed.is_empty() {
        return None;
    }

    let upper = trimmed.replace('_', "-").to_ascii_uppercase();
    let normalized = match upper.as_str() {
        "ALB" | "SQ" | "SQI" => "sqi",
        "ARA" | "AR" => "ara",
        "ARM" | "HY" | "HYE" => "hye",
        "BAQ" | "EU" | "EUS" => "eus",
        "BEN" | "BN" => "ben",
        "BOS" | "BS" => "bos",
        "BUL" | "BG" | "BGAUDIO" | "BG-AUDIO" => "bul",
        "BUR" | "MY" | "MYA" => "mya",
        "CAT" | "CA" => "cat",
        "CHI" | "ZH" | "ZHO" | "ZH-CN" | "CHS" | "SC" | "ZHS" | "HANS" | "GB" => "zho",
        "CHT" | "TC" | "ZHT" | "HANT" | "BIG5" | "ZH-TW" => "zht",
        "CES" | "CS" | "CZE" => "ces",
        "DAN" | "DA" | "DK" => "dan",
        "DE" | "DEU" | "GER" | "GERMAN" => "deu",
        "DUT" | "NL" | "NLD" => "nld",
        "EA" | "ES-MX" => "ea",
        "EL" | "ELL" | "GRE" => "ell",
        "EN" | "ENG" | "EN-GB" | "EN-US" => "eng",
        "ES" | "SPA" | "ESP" => "spa",
        "EST" | "ET" => "est",
        "FA" | "FAS" | "PER" => "fas",
        "FI" | "FIN" => "fin",
        "FRA" | "FR" | "FRE" | "VF" | "VF2" | "VFF" | "VFQ" => "fra",
        "GEO" | "KA" | "KAT" => "kat",
        "HE" | "HEB" | "IW" => "heb",
        "HI" | "HIN" => "hin",
        "HR" | "HRV" => "hrv",
        "HU" | "HUN" => "hun",
        "ICE" | "IS" | "ISL" => "isl",
        "ID" | "IND" => "ind",
        "IT" | "ITA" => "ita",
        "JA" | "JPN" | "JP" => "jpn",
        "KO" | "KOR" | "KORSUB" | "KORSUBS" => "kor",
        "LAV" | "LV" => "lav",
        "LIT" | "LT" => "lit",
        "MAC" | "MK" | "MKD" => "mkd",
        "MAY" | "MS" | "MSA" => "msa",
        "NOR" | "NB" | "NN" | "NO" => "nor",
        "PL" | "POL" => "pol",
        "POB" | "PB" | "PT-BR" => "pob",
        "POR" | "PT" | "PT-PT" => "por",
        "RO" | "RON" | "RUM" | "RODUBBED" => "ron",
        "RU" | "RUS" => "rus",
        "SCC" | "SR" | "SRP" => "srp",
        "SIN" | "SI" => "sin",
        "SK" | "SLK" | "SLO" => "slk",
        "SLV" | "SL" => "slv",
        "SV" | "SWE" => "swe",
        "TH" | "THA" => "tha",
        "TR" | "TUR" => "tur",
        "UK" | "UKR" => "ukr",
        "UR" | "URD" => "urd",
        "VI" | "VIE" => "vie",
        _ if upper.len() == 3 && upper.chars().all(|ch| ch.is_ascii_alphanumeric()) => {
            return Some(upper.to_ascii_lowercase());
        }
        _ => return None,
    };

    Some(normalized.to_string())
}

fn same_subtitle_language(left: &str, right: &str) -> bool {
    match (
        normalize_subtitle_language_code(left),
        normalize_subtitle_language_code(right),
    ) {
        (Some(left), Some(right)) => left == right,
        _ => false,
    }
}

fn to_opensubtitles_language(code: &str) -> Option<String> {
    let normalized = normalize_subtitle_language_code(code)?;
    let provider_code = match normalized.as_str() {
        "sqi" => "sq",
        "ara" => "ar",
        "hye" => "hy",
        "eus" => "eu",
        "ben" => "bn",
        "bos" => "bs",
        "bul" => "bg",
        "mya" => "my",
        "cat" => "ca",
        "zho" => "zh-cn",
        "zht" => "zh-tw",
        "ces" => "cs",
        "dan" => "da",
        "deu" => "de",
        "nld" => "nl",
        "ea" => "es",
        "ell" => "el",
        "eng" => "en",
        "spa" => "es",
        "est" => "et",
        "fas" => "fa",
        "fin" => "fi",
        "fra" => "fr",
        "kat" => "ka",
        "heb" => "he",
        "hin" => "hi",
        "hrv" => "hr",
        "hun" => "hu",
        "isl" => "is",
        "ind" => "id",
        "ita" => "it",
        "jpn" => "ja",
        "kor" => "ko",
        "lav" => "lv",
        "lit" => "lt",
        "mkd" => "mk",
        "msa" => "ms",
        "nor" => "no",
        "pob" => "pt-br",
        "por" => "pt-pt",
        "pol" => "pl",
        "ron" => "ro",
        "rus" => "ru",
        "srp" => "sr",
        "sin" => "si",
        "slk" => "sk",
        "slv" => "sl",
        "swe" => "sv",
        "tha" => "th",
        "tur" => "tr",
        "ukr" => "uk",
        "urd" => "ur",
        "vie" => "vi",
        other => other,
    };
    Some(provider_code.to_string())
}

fn from_opensubtitles_language(code: &str) -> Option<String> {
    match code.trim().replace('_', "-").as_str() {
        "pt-PT" => Some("por".to_string()),
        "zh-CN" => Some("zho".to_string()),
        "zh-TW" => Some("zht".to_string()),
        "es-MX" => Some("ea".to_string()),
        other => normalize_subtitle_language_code(other),
    }
}

fn encode_query(params: &[(&str, String)]) -> String {
    params
        .iter()
        .map(|(key, value)| format!("{key}={}", encode_query_value(value)))
        .collect::<Vec<_>>()
        .join("&")
}

fn encode_query_value(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(byte as char)
            }
            // OpenSubtitles 301-redirects `%20` to `+`, costing a round trip.
            b' ' => encoded.push('+'),
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}

/// The file as UTF-8 text with `\n` line endings; borrowed when it already is.
fn normalize_line_endings(body: &[u8]) -> Cow<'_, str> {
    let text = String::from_utf8_lossy(body);
    if text.contains("\r\n") {
        Cow::Owned(text.replace("\r\n", "\n"))
    } else {
        text
    }
}

fn config_required_string(key: &str) -> Result<String, String> {
    let value = config::get(key)
        .map_err(|error| format!("failed to read config field '{key}': {error}"))?
        .unwrap_or_default()
        .trim()
        .to_string();
    if value.is_empty() {
        Err(format!("missing required config field '{key}'"))
    } else {
        Ok(value)
    }
}

const EMAIL_USERNAME_ERROR: &str =
    "OpenSubtitles requires the account username, not the email address";

fn validate_username(username: &str) -> Result<(), String> {
    if username.contains('@') {
        return Err(EMAIL_USERNAME_ERROR.to_string());
    }
    Ok(())
}

fn config_bool(key: &str, default: bool) -> bool {
    match config::get(key) {
        Ok(Some(value)) => match value.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => true,
            "0" | "false" | "no" | "off" => false,
            _ => default,
        },
        Ok(None) => default,
        Err(_) => default,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AnswerSummary, FeatureDetails, FeatureLookupResponse, FeatureLookupResult,
        MAX_SEARCH_REQUESTS, OpenSubtitlesConfig, SearchAttributes, SearchResult, SearchTransport,
        SubtitleSearch, append_translation_filter_params, config_auth_fingerprint, descriptor,
        encode_query, from_opensubtitles_language, is_real_forced, names_api_key,
        to_opensubtitles_language, validate_username,
    };
    use super::{classify_error, describe_http_failure, download_http_failure, not_held};
    use scryer_plugin_pdk::codes;
    use scryer_plugin_sdk::{
        ConfigFieldValueSource, PluginHostBindingId, ProviderDescriptor, SubtitleMatchHintKind,
        SubtitlePluginCandidate, SubtitlePluginSearchRequest,
    };
    use scryer_plugin_sdk::{PluginError, PluginErrorCode};
    use std::cell::RefCell;
    use std::rc::Rc;

    fn answer(status: u16, body: &str) -> AnswerSummary<'static> {
        AnswerSummary::new(status, Some("text/html"), body.len())
    }

    #[test]
    fn a_file_that_was_not_fetched_keeps_the_host_s_cause() {
        use scryer_plugin_pdk::held::HeldHttpError;
        use scryer_plugin_sdk::PluginErrorCode;

        for (cause, code) in [
            (
                HeldHttpError::Transport,
                PluginErrorCode::UpstreamUnavailable,
            ),
            (HeldHttpError::RedirectFailed, PluginErrorCode::Temporary),
            (HeldHttpError::RouteUnavailable, PluginErrorCode::Temporary),
            (HeldHttpError::Timeout, PluginErrorCode::Temporary),
            (HeldHttpError::InvalidRequest, PluginErrorCode::Permanent),
            (
                HeldHttpError::ResponseTooLarge(5),
                PluginErrorCode::Permanent,
            ),
        ] {
            assert_eq!(not_held(cause).code, code, "{cause:?}");
        }
    }

    #[test]
    fn feature_lookup_accepts_numeric_and_string_years() {
        let numeric: FeatureLookupResponse = serde_json::from_str(
            r#"{"data":[{"id":"feature-1","attributes":{"title":"Synthetic Ledger","year":2014}}]}"#,
        )
        .expect("numeric feature lookup year should parse");
        assert_eq!(numeric.data[0].attributes.year, Some(2014));

        let quoted: FeatureLookupResponse = serde_json::from_str(
            r#"{"data":[{"id":"feature-2","attributes":{"title":"Synthetic Ledger","year":"2014"}}]}"#,
        )
        .expect("string feature lookup year should parse");
        assert_eq!(quoted.data[0].attributes.year, Some(2014));
    }

    #[test]
    fn feature_lookup_ignores_absent_blank_or_invalid_years() {
        let response: FeatureLookupResponse = serde_json::from_str(
            r#"{
                "data": [
                    {"id":"missing","attributes":{"title":"Missing"}},
                    {"id":"null","attributes":{"title":"Null","year":null}},
                    {"id":"blank","attributes":{"title":"Blank","year":"  "}},
                    {"id":"invalid","attributes":{"title":"Invalid","year":"unknown"}}
                ]
            }"#,
        )
        .expect("optional provider years should not fail the whole response");

        assert!(
            response
                .data
                .iter()
                .all(|result| result.attributes.year.is_none())
        );
    }

    #[test]
    fn feature_details_accepts_numeric_strings_for_optional_indexes() {
        let details: FeatureDetails = serde_json::from_str(
            r#"{
                "movie_name": "Synthetic Ledger",
                "year": "2020",
                "season_number": "1",
                "episode_number": "2"
            }"#,
        )
        .expect("feature details numeric strings should parse");

        assert_eq!(details.year, Some(2020));
        assert_eq!(details.season_number, Some(1));
        assert_eq!(details.episode_number, Some(2));
    }

    #[test]
    fn auth_fingerprint_changes_when_credentials_change() {
        let base = OpenSubtitlesConfig {
            api_key: "api-key".to_string(),
            username: "user".to_string(),
            password: "password-one".to_string(),
            enable_hash_lookup: true,
        };
        let changed = OpenSubtitlesConfig {
            password: "password-two".to_string(),
            ..base.clone()
        };

        assert_ne!(
            config_auth_fingerprint(&base),
            config_auth_fingerprint(&changed)
        );
    }

    #[test]
    fn rejects_email_addresses_as_usernames() {
        let error = validate_username("person@example.com").expect_err("email should be rejected");
        assert_eq!(
            error,
            "OpenSubtitles requires the account username, not the email address"
        );
        let structured = super::classify_error(error);
        assert_eq!(
            structured.code,
            scryer_plugin_sdk::PluginErrorCode::InvalidConfig
        );
        assert!(structured.retry_after_seconds.is_none());
    }

    fn refused_login(page: &[u8]) -> String {
        describe_http_failure(
            "login",
            AnswerSummary::new(401, Some("text/html"), page.len()),
            names_api_key(401, page),
            None,
            false,
            "api.fixture.invalid",
        )
    }

    #[test]
    fn a_large_error_page_is_described_by_status_type_and_size() {
        let failure = refused_login(&vec![b'x'; 4 * 1024 * 1024]);
        assert!(
            failure.ends_with("HTTP 401, content type text/html, 4194304 bytes"),
            "{failure}"
        );
    }

    #[test]
    #[ignore = "measurement; run explicitly in release"]
    fn measure_a_large_error_page() {
        let page = vec![b'x'; 4 * 1024 * 1024];
        let (_failure, peak, _) = scryer_plugin_measure::measure(1, || refused_login(&page));
        eprintln!(
            "measure opensubtitles error page: body={} B peak_heap={peak} B",
            page.len()
        );
    }

    fn verdict(action: &str, status: u16, body: &str) -> PluginError {
        classify_error(describe_http_failure(
            action,
            answer(status, body),
            names_api_key(status, body.as_bytes()),
            Some(120),
            true,
            "api.fixture.invalid",
        ))
    }

    #[test]
    fn a_refused_login_reports_which_credential_was_wrong() {
        let password = verdict(
            "login",
            401,
            r#"{"message":"Error, invalid username/password","status":401}"#,
        );
        assert_eq!(
            password.code,
            PluginErrorCode::from(codes::INVALID_USERNAME_PASSWORD)
        );
        assert!(!password.public_message.contains("fixture"));
        assert!(
            !password
                .public_message
                .contains("invalid username/password")
        );
        assert!(
            !password
                .debug_message
                .as_deref()
                .unwrap()
                .contains("invalid username/password")
        );

        let api_key = verdict(
            "search",
            403,
            r#"{"message":"You cannot consume this service","status":403}"#,
        );
        assert_eq!(api_key.code, PluginErrorCode::from(codes::INVALID_API_KEY));
        let login_api_key = verdict("login", 401, r#"{"message":"Invalid API key"}"#);
        assert_eq!(
            login_api_key.code,
            PluginErrorCode::from(codes::INVALID_API_KEY)
        );
    }

    fn download_verdict(action: &str, status: u16, body: &str) -> PluginError {
        download_http_failure(
            action,
            answer(status, body),
            names_api_key(status, body.as_bytes()),
            Some(120),
            true,
            "api.fixture.invalid",
        )
    }

    #[test]
    fn a_download_opensubtitles_no_longer_has_is_item_not_found() {
        for action in ["download", "subtitle fetch"] {
            let error = download_verdict(action, 404, r#"{"message":"fixture upstream text"}"#);
            assert_eq!(error.code, PluginErrorCode::from(codes::ITEM_NOT_FOUND));
            assert!(!error.public_message.contains("fixture upstream text"));
            let debug = error.debug_message.as_deref().unwrap();
            assert!(debug.contains("HTTP 404"));
            assert!(!debug.contains("fixture upstream text"), "{debug}");
        }
    }

    #[test]
    fn other_download_failures_are_not_item_not_found() {
        for status in [401, 403, 406, 410, 429, 500, 503] {
            for action in ["download", "subtitle fetch"] {
                let error = download_verdict(action, status, "busy");
                assert_ne!(
                    error.code,
                    PluginErrorCode::from(codes::ITEM_NOT_FOUND),
                    "{action} HTTP {status}"
                );
                assert_eq!(
                    error.code,
                    verdict(action, status, "busy").code,
                    "{action} HTTP {status} keeps its old code"
                );
            }
        }
        assert_eq!(
            download_verdict("download", 500, "busy").code,
            PluginErrorCode::UpstreamUnavailable
        );
        // An expired link is not a missing file: the next download call asks
        // for a fresh one.
        assert_eq!(
            download_verdict("subtitle fetch", 410, "").code,
            PluginErrorCode::Temporary
        );
    }

    #[test]
    fn quota_rate_limit_and_unreadable_bodies_carry_their_codes() {
        let quota = verdict(
            "download",
            406,
            r#"{"message":"You have downloaded your allowed 20 subtitles for 24h"}"#,
        );
        assert_eq!(quota.code, PluginErrorCode::from(codes::QUOTA_EXCEEDED));

        let limited = verdict("search", 429, "");
        assert_eq!(limited.code, PluginErrorCode::RateLimited);
        assert_eq!(limited.retry_after_seconds, Some(120));

        assert_eq!(
            verdict("search", 503, "busy").code,
            PluginErrorCode::UpstreamUnavailable
        );
        assert_eq!(
            classify_error("OpenSubtitles search parse error: expected value".to_string()).code,
            PluginErrorCode::from(codes::INVALID_RESPONSE)
        );
    }

    #[test]
    fn accepts_account_usernames() {
        assert!(validate_username("account-name").is_ok());
    }

    #[test]
    fn maps_internal_language_codes_to_opensubtitles_codes() {
        assert_eq!(to_opensubtitles_language("eng").as_deref(), Some("en"));
        assert_eq!(to_opensubtitles_language("deu").as_deref(), Some("de"));
        assert_eq!(to_opensubtitles_language("pob").as_deref(), Some("pt-br"));
        assert_eq!(to_opensubtitles_language("zho").as_deref(), Some("zh-cn"));
    }

    #[test]
    fn maps_opensubtitles_language_codes_back_to_internal_codes() {
        assert_eq!(from_opensubtitles_language("pt-PT").as_deref(), Some("por"));
        assert_eq!(from_opensubtitles_language("zh-CN").as_deref(), Some("zho"));
        assert_eq!(from_opensubtitles_language("es-MX").as_deref(), Some("ea"));
    }

    #[test]
    fn descriptor_exposes_expected_public_settings() {
        let ProviderDescriptor::Subtitle(descriptor) = descriptor().provider else {
            panic!("opensubtitles should be a subtitle provider");
        };

        let keys = descriptor
            .config_fields
            .iter()
            .map(|field| field.key.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            keys,
            vec!["api_key", "username", "password", "enable_hash_lookup"]
        );

        let api_key = descriptor
            .config_fields
            .iter()
            .find(|field| field.key == "api_key")
            .expect("api_key field should exist");
        assert_eq!(api_key.value_source, ConfigFieldValueSource::HostBinding);
        assert_eq!(
            api_key.host_binding,
            Some(PluginHostBindingId::SmgOpenSubtitlesApiKey)
        );

        let hash_lookup = descriptor
            .config_fields
            .iter()
            .find(|field| field.key == "enable_hash_lookup")
            .expect("enable_hash_lookup field should exist");
        assert_eq!(hash_lookup.default_value.as_deref(), Some("true"));
    }

    #[test]
    fn omits_default_translation_filters_until_requested() {
        let mut params = Vec::new();
        append_translation_filter_params(&mut params, false, false);

        assert!(params.contains(&("ai_translated", "exclude".to_string())));
        assert!(!params.iter().any(|(key, _)| *key == "machine_translated"));
    }

    #[test]
    fn includes_translation_filters_when_requested() {
        let mut params = Vec::new();
        append_translation_filter_params(&mut params, true, true);

        assert!(!params.iter().any(|(key, _)| *key == "ai_translated"));
        assert!(params.contains(&("machine_translated", "include".to_string())));
    }

    fn search_request(value: serde_json::Value) -> SubtitlePluginSearchRequest {
        serde_json::from_value(value).expect("search request fixture should parse")
    }

    type Params = Vec<(&'static str, String)>;

    /// Answers `/subtitles` and `/features` from a closure over the endpoint
    /// and params, and records every call.
    struct FakeTransport<F> {
        respond: F,
        calls: Rc<RefCell<Vec<(&'static str, Params)>>>,
    }

    impl<F: FnMut(&str, &Params) -> serde_json::Value> SearchTransport for FakeTransport<F> {
        fn subtitles(
            &mut self,
            params: &[(&'static str, String)],
        ) -> Result<Vec<SearchAttributes>, String> {
            self.calls.borrow_mut().push(("subtitles", params.to_vec()));
            let data = (self.respond)("subtitles", &params.to_vec());
            let rows: Vec<SearchResult> = serde_json::from_value(data).expect("subtitle rows");
            Ok(rows.into_iter().map(|row| row.attributes).collect())
        }

        fn features(
            &mut self,
            params: &[(&'static str, String)],
        ) -> Result<Vec<FeatureLookupResult>, String> {
            self.calls.borrow_mut().push(("features", params.to_vec()));
            let data = (self.respond)("features", &params.to_vec());
            Ok(serde_json::from_value(data).expect("feature rows"))
        }
    }

    fn run_search(
        request: &SubtitlePluginSearchRequest,
        respond: impl FnMut(&str, &Params) -> serde_json::Value,
    ) -> (Vec<SubtitlePluginCandidate>, Vec<(&'static str, Params)>) {
        let calls = Rc::new(RefCell::new(Vec::new()));
        let transport = FakeTransport {
            respond,
            calls: Rc::clone(&calls),
        };
        let found = SubtitleSearch::new(transport, request, true)
            .run()
            .expect("search should succeed");
        let calls = calls.borrow().clone();
        (found, calls)
    }

    fn param<'a>(params: &'a Params, key: &str) -> Option<&'a str> {
        params
            .iter()
            .find(|(name, _)| *name == key)
            .map(|(_, value)| value.as_str())
    }

    fn row(file_id: i64, details: serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "attributes": {
                "language": "en",
                "files": [{ "file_id": file_id }],
                "feature_details": details,
            }
        })
    }

    fn file_ids(found: &[SubtitlePluginCandidate]) -> Vec<&str> {
        found
            .iter()
            .map(|candidate| candidate.provider_file_id.as_str())
            .collect()
    }

    fn has_hint(candidate: &SubtitlePluginCandidate, kind: SubtitleMatchHintKind) -> bool {
        candidate.match_hints.iter().any(|hint| hint.kind == kind)
    }

    #[test]
    fn episode_search_scopes_by_series_without_premiere_year() {
        let request = search_request(serde_json::json!({
            "media_kind": "episode",
            "title": "Synthetic Frontier",
            "series_imdb_id": "tt0012345",
            "year": 2022,
            "season": 4,
            "episode": 1,
            "languages": ["eng"],
        }));

        let (found, calls) = run_search(&request, |_, _| {
            serde_json::json!([row(
                1,
                serde_json::json!({"season_number": 4, "episode_number": 1})
            )])
        });

        assert_eq!(
            calls,
            vec![(
                "subtitles",
                vec![
                    ("ai_translated", "exclude".to_string()),
                    ("episode_number", "1".to_string()),
                    ("languages", "en".to_string()),
                    ("parent_imdb_id", "12345".to_string()),
                    ("season_number", "4".to_string()),
                ]
            )]
        );
        assert!(has_hint(&found[0], SubtitleMatchHintKind::SeriesImdbId));
        assert!(has_hint(&found[0], SubtitleMatchHintKind::SeasonEpisode));
    }

    #[test]
    fn episode_falls_back_to_tmdb_parent_and_keeps_only_that_series() {
        let request = search_request(serde_json::json!({
            "media_kind": "episode",
            "title": "Synthetic Frontier",
            "series_imdb_id": "tt0012345",
            "year": 2019,
            "season": 1,
            "episode": 1,
            "external_ids": { "tmdb": ["4242"], "imdb": ["tt0012345"] },
        }));

        let (found, calls) = run_search(&request, |_, params| {
            if param(params, "parent_tmdb_id") == Some("4242") {
                serde_json::json!([
                    row(
                        1,
                        serde_json::json!({"parent_title": "Synthetic Frontier", "parent_imdb_id": 67890})
                    ),
                    row(
                        2,
                        serde_json::json!({"parent_title": "Unrelated Harbor", "parent_imdb_id": 11111})
                    ),
                ])
            } else {
                serde_json::json!([])
            }
        });

        assert_eq!(file_ids(&found), vec!["1"]);
        assert_eq!(calls.len(), 2);
        assert_eq!(param(&calls[0].1, "parent_imdb_id"), Some("12345"));
    }

    #[test]
    fn episode_without_identifiers_searches_the_title_feature() {
        let request = search_request(serde_json::json!({
            "media_kind": "episode",
            "title": "Synthetic Frontier: The Series",
            "year": 2022,
            "season": 2,
            "episode": 3,
        }));

        let (found, calls) = run_search(&request, |endpoint, params| match endpoint {
            "features" => {
                assert_eq!(param(params, "type"), Some("tvshow"));
                serde_json::json!([{
                    "id": "98765",
                    "type": "tvshow",
                    "attributes": { "title": "synthetic frontier: the series", "year": "2022" },
                }])
            }
            _ if param(params, "parent_feature_id") == Some("98765") => {
                serde_json::json!([row(
                    7,
                    serde_json::json!({"season_number": 2, "episode_number": 3})
                )])
            }
            _ => serde_json::json!([]),
        });

        assert_eq!(file_ids(&found), vec!["7"]);
        assert!(
            calls
                .iter()
                .all(|(_, params)| param(params, "year").is_none())
        );
    }

    #[test]
    fn episode_without_identifiers_or_feature_makes_no_subtitle_query() {
        let request = search_request(serde_json::json!({
            "media_kind": "episode",
            "title": "Synthetic Frontier",
            "year": 2022,
            "season": 1,
            "episode": 1,
        }));

        let (found, calls) = run_search(&request, |_, _| serde_json::json!([]));

        assert!(found.is_empty());
        assert!(calls.iter().all(|(endpoint, _)| *endpoint == "features"));
    }

    #[test]
    fn alias_lookup_after_empty_id_search_needs_the_requested_year() {
        let request = search_request(serde_json::json!({
            "media_kind": "episode",
            "title": "Synthetic Frontier",
            "title_aliases": ["Kasou Furonteia"],
            "series_imdb_id": "tt0012345",
            "year": 2022,
            "season": 1,
            "episode": 2,
        }));

        let (found, calls) = run_search(&request, |endpoint, params| match endpoint {
            "features" => serde_json::json!([
                {
                    "id": "111",
                    "type": "tvshow",
                    "attributes": { "title": "synthetic frontier", "year": "1985" },
                },
                {
                    "id": "222",
                    "type": "tvshow",
                    "attributes": {
                        "title": "the frontier project",
                        "title_aka": ["Kasou Furonteia"],
                        "year": "2022",
                    },
                },
            ]),
            _ if param(params, "parent_feature_id") == Some("222") => {
                serde_json::json!([row(
                    9,
                    serde_json::json!({"season_number": 1, "episode_number": 2})
                )])
            }
            _ => serde_json::json!([]),
        });

        assert_eq!(file_ids(&found), vec!["9"]);
        assert_eq!(
            calls
                .iter()
                .filter(|(endpoint, _)| *endpoint == "features")
                .count(),
            1
        );
        assert!(
            !calls
                .iter()
                .any(|(_, params)| param(params, "parent_feature_id") == Some("111"))
        );
    }

    #[test]
    fn anime_retries_the_absolute_number_and_keeps_only_those_rows() {
        let request = search_request(serde_json::json!({
            "media_kind": "episode",
            "facet": "anime",
            "title": "Synthetic Blossom",
            "series_imdb_id": "tt0012345",
            "season": 2,
            "episode": 10,
            "absolute_episode": 38,
        }));

        let (found, calls) = run_search(&request, |endpoint, params| {
            if endpoint == "subtitles" && param(params, "episode_number") == Some("38") {
                assert_eq!(param(params, "season_number"), None);
                serde_json::json!([
                    row(
                        38,
                        serde_json::json!({"season_number": 2, "episode_number": 38})
                    ),
                    row(
                        10,
                        serde_json::json!({"season_number": 1, "episode_number": 10})
                    ),
                ])
            } else {
                serde_json::json!([])
            }
        });

        assert_eq!(file_ids(&found), vec!["38"]);
        assert!(has_hint(&found[0], SubtitleMatchHintKind::SeasonEpisode));
        assert!(calls.len() <= MAX_SEARCH_REQUESTS);
    }

    #[test]
    fn non_anime_never_retries_the_absolute_number() {
        let request = search_request(serde_json::json!({
            "media_kind": "episode",
            "facet": "series",
            "title": "Synthetic Frontier",
            "series_imdb_id": "tt0012345",
            "year": 2022,
            "season": 2,
            "episode": 1,
            "absolute_episode": 11,
        }));

        let (_, calls) = run_search(&request, |_, _| serde_json::json!([]));

        assert!(
            !calls
                .iter()
                .any(|(_, params)| param(params, "episode_number") == Some("11"))
        );
    }

    #[test]
    fn special_searches_its_scoped_imdb_id_directly() {
        let request = search_request(serde_json::json!({
            "media_kind": "episode",
            "facet": "anime",
            "title": "Synthetic Blossom",
            "series_imdb_id": "tt0012345",
            "season": 0,
            "episode": 3,
            "external_ids": { "imdb": ["tt0012345", "tt0099999"] },
        }));

        let (found, _) = run_search(&request, |_, params| {
            if param(params, "imdb_id") == Some("99999") {
                serde_json::json!([
                    row(
                        5,
                        serde_json::json!({"feature_type": "Movie", "imdb_id": 99999})
                    ),
                    row(
                        6,
                        serde_json::json!({"feature_type": "Movie", "imdb_id": 88888})
                    ),
                ])
            } else {
                serde_json::json!([])
            }
        });

        assert_eq!(file_ids(&found), vec!["5"]);
    }

    #[test]
    fn movie_search_scopes_by_imdb_id_without_year() {
        let request = search_request(serde_json::json!({
            "media_kind": "movie",
            "title": "Synthetic Voyage",
            "imdb_id": "tt0054321",
            "year": 2024,
            "file_hash": "0123456789abcdef",
        }));

        let (_, calls) = run_search(&request, |_, _| {
            serde_json::json!([row(1, serde_json::json!({}))])
        });

        let keys: Vec<&str> = calls[0].1.iter().map(|(key, _)| *key).collect();
        assert_eq!(keys, vec!["ai_translated", "imdb_id", "moviehash"]);
        assert_eq!(calls.len(), 1);
    }

    #[test]
    fn movie_falls_back_to_tmdb_and_keeps_only_that_movie() {
        let request = search_request(serde_json::json!({
            "media_kind": "movie",
            "title": "Synthetic Voyage",
            "imdb_id": "tt0054321",
            "year": 2024,
            "file_hash": "0123456789abcdef",
            "external_ids": { "tmdb": ["777"] },
        }));

        let (found, calls) = run_search(&request, |_, params| {
            if param(params, "tmdb_id") == Some("777") {
                serde_json::json!([
                    row(
                        1,
                        serde_json::json!({"feature_type": "Movie", "tmdb_id": 777})
                    ),
                    row(
                        2,
                        serde_json::json!({"feature_type": "Episode", "tmdb_id": 777})
                    ),
                ])
            } else {
                serde_json::json!([])
            }
        });

        assert_eq!(file_ids(&found), vec!["1"]);
        assert_eq!(param(&calls[1].1, "moviehash"), None);
    }

    #[test]
    fn fallbacks_stop_at_the_request_budget() {
        let request = search_request(serde_json::json!({
            "media_kind": "episode",
            "facet": "anime",
            "title": "Synthetic Blossom",
            "title_aliases": ["Kasou Hana", "Gousei Hana", "Blossom Synth"],
            "series_imdb_id": "tt0012345",
            "year": 2020,
            "season": 3,
            "episode": 4,
            "absolute_episode": 40,
            "external_ids": { "tmdb": ["4242"], "imdb": ["tt0012345", "tt0099991", "tt0099992", "tt0099993"] },
        }));

        let (found, calls) = run_search(&request, |endpoint, _| match endpoint {
            "features" => serde_json::json!([{
                "id": "333",
                "type": "tvshow",
                "attributes": { "title": "synthetic blossom", "year": 2020 },
            }]),
            _ => serde_json::json!([]),
        });

        assert!(found.is_empty());
        assert_eq!(calls.len(), MAX_SEARCH_REQUESTS);
    }

    #[test]
    fn query_values_encode_spaces_as_plus() {
        assert_eq!(
            encode_query(&[("query", "the frontier & co".to_string())]),
            "query=the+frontier+%26+co"
        );
    }

    #[test]
    fn forced_subtitle_excludes_hearing_impaired_rows() {
        assert!(is_real_forced(true, false));
        assert!(!is_real_forced(true, true));
        assert!(!is_real_forced(false, false));
    }

    /// The bytes sent keep their member order, escapes and number forms.
    #[test]
    fn request_bodies_are_written_byte_for_byte() {
        const TEXT: &str = "Caf\u{e9} \"Quote\" \\ a/b <i>&\t\u{1}\n\u{1f600}";
        use crate::{DownloadRequestBody, LoginRequestBody};
        assert_eq!(
            scryer_plugin_pdk::json::to_string(&LoginRequestBody {
                username: "user",
                password: TEXT
            })
            .unwrap(),
            r#"{"username":"user","password":"Café \"Quote\" \\ a/b <i>&\t\u0001\n😀"}"#
        );
        assert_eq!(
            scryer_plugin_pdk::json::to_string(&DownloadRequestBody {
                file_id: 1234567,
                sub_format: "srt"
            })
            .unwrap(),
            r#"{"file_id":1234567,"sub_format":"srt"}"#
        );
    }
}
