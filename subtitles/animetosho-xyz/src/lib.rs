//! AnimeTosho.net subtitles, as a WASI Preview 2 component.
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
//! Provider behaviour is unchanged — the same JSON API and release-page
//! scraping, the same redirect and 429 backoff policy, the same candidates and
//! match hints. What used to be a hard ABI failure is now the
//! SDK's typed [`PluginResult::Err`]; the meaning is identical, the channel is
//! not.
//!
//! ## No host archive extraction here
//!
//! AnimeTosho serves XZ-compressed attachments, but this provider has never
//! decompressed them: it verifies the XZ magic and hands the container to
//! Scryer as `application/x-xz`. There is therefore nothing to extract, and the
//! file never leaves the host.

use std::collections::HashSet;

use scryer_plugin_pdk::held::{self, HeldBody, HeldResponse};
use scryer_plugin_pdk::json::{AnswerSummary, content_type};
use scryer_plugin_pdk::sdk::command::{PluginSubtitleCommand, PluginSubtitleCommandResult};
use scryer_plugin_pdk::{HttpRequest, HttpResponse, codes, config, http, plugin_error, runtime};
use scryer_plugin_sdk::current_sdk_constraint;
use scryer_plugin_sdk::{
    ConfigFieldDef, ConfigFieldRole, ConfigFieldType, ConfigFieldValueSource, PluginDescriptor,
    PluginError, PluginErrorCode, PluginResult, ProviderDescriptor, SDK_VERSION,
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

const DEFAULT_BASE_URL: &str = "https://feed.animetosho.net";
const DEFAULT_SITE_URL: &str = "https://animetosho.net";
const STORAGE_BASE_URL: &str = "https://storage.animetosho.net";
const USER_AGENT: &str = concat!(env!("CARGO_PKG_NAME"), " v", env!("CARGO_PKG_VERSION"));
const DEFAULT_SEARCH_THRESHOLD: usize = 6;
const MAX_SEARCH_THRESHOLD: usize = 15;
const MAX_REDIRECTS: usize = 4;
const RATE_LIMIT_BACKOFF_SECONDS: &[u64] = &[2, 5, 10];
const MAX_RATE_LIMIT_WAIT_SECONDS: u64 = 10;
const XZ_MAGIC: &[u8] = b"\xFD\x37\x7A\x58\x5A\x00";

#[derive(Clone, Debug)]
struct AnimeToshoConfig {
    base_url: String,
    site_url: String,
    api_key: String,
    search_threshold: usize,
}

#[derive(Debug, Deserialize)]
struct ApiEnvelope<T> {
    data: T,
}

#[derive(Debug, Deserialize)]
struct EpisodeResponse {
    #[serde(default)]
    releases: Vec<ReleaseSummary>,
}

#[derive(Debug, Clone, Deserialize)]
struct ReleaseSummary {
    id: i64,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    is_multisub_release: bool,
}

#[derive(Debug, Clone)]
struct SubtitleLink {
    url: String,
    subtitle_id: String,
    label: String,
    language: String,
    format: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AnimeToshoDownloadRef {
    url: String,
    filename: String,
    language: String,
    format: String,
}

/// One `process` invocation, dispatched by operation.
///
/// This is the whole of the world's request surface: `describe` is owned by
/// the PDK entry macro, and every operational failure is reported in-band
/// through [`PluginResult`], never as a world-level `invocation-error`.
async fn handle_subtitle_command(command: PluginSubtitleCommand) -> PluginSubtitleCommandResult {
    match command {
        PluginSubtitleCommand::ValidateConfig(request) => {
            PluginSubtitleCommandResult::ValidateConfig(PluginResult::Ok(
                validate_config(&request).await,
            ))
        }
        PluginSubtitleCommand::Search(request) => {
            PluginSubtitleCommandResult::Search(search(&request).await)
        }
        PluginSubtitleCommand::Download(request) => {
            PluginSubtitleCommandResult::Download(download(&request).await)
        }
        // AnimeTosho is a catalog provider: it serves subtitles that already
        // exist upstream and has no generator. The host reads
        // `SubtitleCapabilities::mode` and never routes a generate here, so
        // this arm answers in-band rather than trapping.
        PluginSubtitleCommand::Generate(_) => {
            PluginSubtitleCommandResult::Generate(PluginResult::Err(
                plugin_error(
                    PluginErrorCode::Unsupported,
                    "AnimeTosho.net is a catalog subtitle provider and cannot generate subtitles",
                )
                .debug("SubtitleProviderMode::Catalog advertises no generate capability")
                .build(),
            ))
        }
        // Alignment moved into this envelope when the subtitle-sync plugin
        // migrated off its own transport, so every subtitle provider now sees
        // the operation whether or not it can serve one. AnimeTosho.net cannot: it has
        // no audio decoder and advertises no `sync` capability. Same in-band
        // refusal as `Generate`, for the same reason.
        PluginSubtitleCommand::Sync(_) => PluginSubtitleCommandResult::Sync(PluginResult::Err(
            plugin_error(
                PluginErrorCode::Unsupported,
                "AnimeTosho.net cannot align subtitles",
            )
            .debug("SubtitleCapabilities::sync is None for this provider")
            .build(),
        )),
        PluginSubtitleCommand::Cleanup(_) => {
            PluginSubtitleCommandResult::Cleanup(PluginResult::Err(
                plugin_error(
                    PluginErrorCode::Unsupported,
                    "AnimeTosho.net cannot repair subtitles",
                )
                .debug("SubtitleCapabilities::supports_text_cleanup is false for this provider")
                .build(),
            ))
        }
    }
}

async fn validate_config(
    _request: &SubtitlePluginValidateConfigRequest,
) -> SubtitlePluginValidateConfigResponse {
    match AnimeToshoConfig::from_host() {
        Ok(config) => {
            match get_json::<Vec<ReleaseSummary>>(&config, "/json/v1/search?q=naruto&limit=1").await
            {
                Ok(_) => SubtitlePluginValidateConfigResponse {
                    status: SubtitleValidateConfigStatus::Valid,
                    message: None,
                    retry_after_seconds: None,
                },
                Err(error) => SubtitlePluginValidateConfigResponse {
                    status: SubtitleValidateConfigStatus::InvalidConfig,
                    message: Some(classify_error(error).public_message),
                    retry_after_seconds: None,
                },
            }
        }
        Err(error) => SubtitlePluginValidateConfigResponse {
            status: SubtitleValidateConfigStatus::InvalidConfig,
            message: Some(error),
            retry_after_seconds: None,
        },
    }
}

/// Search failures were a hard ABI failure before the
/// migration; they are the SDK's typed [`PluginResult::Err`] now. Same
/// meaning, typed channel — the host keeps this provider's own diagnosis
/// instead of a generic ABI fault.
async fn search(
    request: &SubtitlePluginSearchRequest,
) -> PluginResult<SubtitlePluginSearchResponse> {
    let config = match AnimeToshoConfig::from_host() {
        Ok(config) => config,
        Err(error) => return PluginResult::Err(classify_error(error)),
    };
    match search_subtitles_impl(&config, request).await {
        Ok(results) => PluginResult::Ok(SubtitlePluginSearchResponse { results }),
        Err(error) => PluginResult::Err(classify_error(error)),
    }
}

async fn download(
    request: &SubtitlePluginDownloadRequest,
) -> PluginResult<SubtitlePluginDownloadResponse> {
    let config = match AnimeToshoConfig::from_host() {
        Ok(config) => config,
        Err(error) => return PluginResult::Err(classify_error(error)),
    };
    let reference: AnimeToshoDownloadRef =
        match scryer_plugin_pdk::json::from_str(&request.provider_file_id) {
            Ok(reference) => reference,
            Err(error) => {
                return PluginResult::Err(classify_error(format!(
                    "AnimeTosho subtitle reference is not valid: {error}"
                )));
            }
        };
    match download_subtitle_impl(&config, &reference).await {
        Ok(response) => PluginResult::Ok(response),
        Err(error) => PluginResult::Err(error),
    }
}

/// Map this provider's string failures onto the SDK's typed error.
///
/// The rate-limit branch reads the message the provider already produced, so
/// the retry hint the upstream sent survives. The message can carry the
/// request URL (with the API key in its query) or AnimeTosho's own response
/// text, so it goes to the debug detail behind a fixed public sentence.
fn classify_error(error: String) -> PluginError {
    let (code, public_message): (PluginErrorCode, &str) = if error.contains("rate limited") {
        let mut builder = plugin_error(
            PluginErrorCode::RateLimited,
            "AnimeTosho is rate limiting requests.",
        )
        .debug(&error);
        if let Some(seconds) = retry_after_from_message(&error) {
            builder = builder.retry_after_seconds(seconds);
        }
        return builder.build();
    } else if error.contains(AUTH_REJECTED) {
        (
            PluginErrorCode::AuthFailed,
            "AnimeTosho refused the request; check the API key.",
        )
    } else if error.contains(TLS_FAILED) {
        (
            codes::TLS_ERROR.into(),
            "A secure connection to AnimeTosho could not be established.",
        )
    } else if error.contains("request failed") {
        (
            PluginErrorCode::UpstreamUnavailable,
            "AnimeTosho could not be reached.",
        )
    } else if error.contains("JSON parse error") {
        (
            codes::INVALID_RESPONSE.into(),
            "AnimeTosho returned a response Scryer could not read.",
        )
    } else if error.contains(SERVER_ERROR) {
        (
            PluginErrorCode::UpstreamUnavailable,
            "AnimeTosho answered with a server error.",
        )
    } else {
        (
            PluginErrorCode::Temporary,
            "The AnimeTosho request could not be completed.",
        )
    };
    plugin_error(code, public_message).debug(error).build()
}

/// Phrases the transport and `http_error` write and `classify_error` reads back.
const AUTH_REJECTED: &str = "refused the request";
const TLS_FAILED: &str = "request failed (tls)";
const SERVER_ERROR: &str = "server error";

fn retry_after_from_message(error: &str) -> Option<i64> {
    let (_, tail) = error.split_once("retry after ")?;
    tail.trim_end_matches('s').trim().parse::<i64>().ok()
}

impl AnimeToshoConfig {
    fn from_host() -> Result<Self, String> {
        Self::from_config(config_string)
    }

    fn from_config(
        mut read: impl FnMut(&str) -> Result<Option<String>, String>,
    ) -> Result<Self, String> {
        Ok(Self {
            base_url: migrate_animetosho_url(
                &read("base_url")?
                    .filter(|v| !v.trim().is_empty())
                    .unwrap_or_else(|| DEFAULT_BASE_URL.to_string()),
            ),
            site_url: migrate_animetosho_url(
                &read("site_url")?
                    .filter(|v| !v.trim().is_empty())
                    .unwrap_or_else(|| DEFAULT_SITE_URL.to_string()),
            ),
            api_key: read("api_key")?.unwrap_or_default().trim().to_string(),
            search_threshold: read("search_threshold")?
                .and_then(|value| value.parse::<usize>().ok())
                .unwrap_or(DEFAULT_SEARCH_THRESHOLD)
                .clamp(1, MAX_SEARCH_THRESHOLD),
        })
    }
}

fn descriptor() -> PluginDescriptor {
    PluginDescriptor {
        id: "animetosho-xyz-subtitles".to_string(),
        name: "AnimeTosho.net Subtitles".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        sdk_version: SDK_VERSION.to_string(),
        sdk_constraint: current_sdk_constraint(),
        socket_permissions: vec![],
        settings: vec![],
        provider: ProviderDescriptor::Subtitle(SubtitleDescriptor {
            provider_type: "animetosho-xyz".to_string(),
            provider_aliases: vec![],
            config_fields: config_fields(),
            default_base_url: Some(DEFAULT_BASE_URL.to_string()),
            // Match every official subdomain accepted by legacy URL migration,
            // including stored attachment URLs and redirect destinations.
            allowed_hosts: vec!["animetosho.net".into(), "*.animetosho.net".into()],
            capabilities: SubtitleCapabilities {
                mode: SubtitleProviderMode::Catalog,
                supported_media_kinds: vec![SubtitleQueryMediaKind::Episode],
                recommended_facets: vec!["anime".to_string()],
                supports_hash_lookup: false,
                supports_forced: false,
                supports_hearing_impaired: false,
                supports_ai_translated: false,
                supports_machine_translated: false,
                supported_languages: vec![
                    "ara".to_string(),
                    "deu".to_string(),
                    "eng".to_string(),
                    "fra".to_string(),
                    "ita".to_string(),
                    "jpn".to_string(),
                    "pob".to_string(),
                    "por".to_string(),
                    "rus".to_string(),
                    "spa".to_string(),
                    "zho".to_string(),
                ],
                ..SubtitleCapabilities::default()
            },
        }),
    }
}

fn config_fields() -> Vec<ConfigFieldDef> {
    vec![
        ConfigFieldDef {
            key: "base_url".to_string(),
            label: "API Base URL".to_string(),
            field_type: ConfigFieldType::String,
            required: true,
            default_value: Some(DEFAULT_BASE_URL.to_string()),
            value_source: ConfigFieldValueSource::User,
            role: Some(ConfigFieldRole::ConnectionUrl),
            host_binding: None,
            options: vec![],
            help_text: Some("AnimeTosho.net JSON API base URL".to_string()),
            ..Default::default()
        },
        ConfigFieldDef {
            key: "site_url".to_string(),
            label: "Site URL".to_string(),
            field_type: ConfigFieldType::String,
            required: true,
            default_value: Some(DEFAULT_SITE_URL.to_string()),
            value_source: ConfigFieldValueSource::User,
            role: Some(ConfigFieldRole::ConnectionUrl),
            host_binding: None,
            options: vec![],
            help_text: Some("AnimeTosho.net web site URL used for subtitle links".to_string()),
            ..Default::default()
        },
        ConfigFieldDef {
            key: "api_key".to_string(),
            label: "API Key".to_string(),
            field_type: ConfigFieldType::Password,
            required: false,
            default_value: None,
            value_source: ConfigFieldValueSource::User,
            role: None,
            host_binding: None,
            options: vec![],
            help_text: Some("Leave empty for AnimeTosho.net".to_string()),
            ..Default::default()
        },
        ConfigFieldDef {
            key: "search_threshold".to_string(),
            label: "Search Threshold".to_string(),
            field_type: ConfigFieldType::Number,
            required: false,
            default_value: Some(DEFAULT_SEARCH_THRESHOLD.to_string()),
            value_source: ConfigFieldValueSource::User,
            role: None,
            host_binding: None,
            options: vec![],
            help_text: Some("Maximum AnimeTosho releases to inspect, from 1 to 15".to_string()),
            ..Default::default()
        },
    ]
}

async fn search_subtitles_impl(
    config: &AnimeToshoConfig,
    request: &SubtitlePluginSearchRequest,
) -> Result<Vec<SubtitlePluginCandidate>, String> {
    if request.media_kind != SubtitleQueryMediaKind::Episode
        || request.facet.as_deref() != Some("anime")
    {
        return Ok(Vec::new());
    }

    let releases = if let Some(anidb_episode_id) = external_id(request, "anidb_episode") {
        episode_releases(config, anidb_episode_id).await?
    } else {
        search_releases(config, request).await?
    };

    let mut seen = HashSet::new();
    let mut results = Vec::new();
    for release in releases.into_iter().take(config.search_threshold) {
        for link in release_subtitle_links(config, release.id).await? {
            if !requested_language_matches(&request.languages, &link.language) {
                continue;
            }
            let key = format!("{}:{}", release.id, link.subtitle_id);
            if !seen.insert(key) {
                continue;
            }
            results.push(candidate_for_link(request, &release, link)?);
        }
    }

    Ok(results)
}

async fn episode_releases(
    config: &AnimeToshoConfig,
    anidb_episode_id: &str,
) -> Result<Vec<ReleaseSummary>, String> {
    let path = format!("/json/v1/episodes/{}", url_encode(anidb_episode_id));
    let episode: EpisodeResponse = get_json(config, &path).await?;
    Ok(episode.releases)
}

async fn search_releases(
    config: &AnimeToshoConfig,
    request: &SubtitlePluginSearchRequest,
) -> Result<Vec<ReleaseSummary>, String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for query in search_queries(request).into_iter().take(6) {
        let path = format!(
            "/json/v1/search?q={}&limit={}",
            url_encode(&query),
            config.search_threshold
        );
        let releases: Vec<ReleaseSummary> = get_json(config, &path).await?;
        for release in releases {
            if release.is_multisub_release && seen.insert(release.id) {
                out.push(release);
            }
        }
        if out.len() >= config.search_threshold {
            break;
        }
    }
    Ok(out)
}

async fn release_subtitle_links(
    config: &AnimeToshoConfig,
    release_id: i64,
) -> Result<Vec<SubtitleLink>, String> {
    let url = format!(
        "{}/view/{release_id}",
        config.site_url.trim_end_matches('/')
    );
    let response: HttpResponse = http_get_follow(&url, "text/html, */*").await?;
    if response.status_code() >= 400 {
        return Err(http_error("AnimeTosho page", &response));
    }
    let html = String::from_utf8_lossy(response.body_bytes()).into_owned();
    Ok(parse_subtitle_links(
        &html,
        release_id,
        config.site_url.trim_end_matches('/'),
    ))
}

fn candidate_for_link(
    request: &SubtitlePluginSearchRequest,
    release: &ReleaseSummary,
    link: SubtitleLink,
) -> Result<SubtitlePluginCandidate, String> {
    let filename = subtitle_filename(release.id, &link);
    let provider_file_id = scryer_plugin_pdk::json::to_string(&AnimeToshoDownloadRef {
        url: link.url.clone(),
        filename,
        language: link.language.clone(),
        format: link.format.clone(),
    })
    .map_err(|error| format!("failed to encode AnimeTosho download ref: {error}"))?;

    Ok(SubtitlePluginCandidate {
        provider_file_id,
        language: link.language.clone(),
        release_info: release
            .title
            .clone()
            .map(|title| format!("{title} - {}", link.label))
            .or(Some(link.label.clone())),
        hearing_impaired: false,
        forced: false,
        ai_translated: false,
        machine_translated: false,
        uploader: None,
        download_count: None,
        match_hints: vec![
            SubtitleMatchHint {
                kind: SubtitleMatchHintKind::ExternalId,
                value: external_id(request, "anidb_episode")
                    .map(|value| format!("anidb_episode:{value}")),
            },
            SubtitleMatchHint {
                kind: SubtitleMatchHintKind::AbsoluteEpisode,
                value: request.absolute_episode.map(|episode| episode.to_string()),
            },
            SubtitleMatchHint {
                kind: SubtitleMatchHintKind::SeasonEpisode,
                value: request
                    .season
                    .zip(request.episode)
                    .map(|(season, episode)| format!("S{season:02}E{episode:02}")),
            },
            SubtitleMatchHint {
                kind: SubtitleMatchHintKind::Language,
                value: Some(link.language),
            },
        ],
    })
}

async fn download_subtitle_impl(
    config: &AnimeToshoConfig,
    reference: &AnimeToshoDownloadRef,
) -> Result<SubtitlePluginDownloadResponse, PluginError> {
    let url = migrate_animetosho_url(&reference.url);
    let site_prefix = format!("{}/download/", config.site_url.trim_end_matches('/'));
    let storage_prefix = format!("{STORAGE_BASE_URL}/releases/");
    if !url.starts_with(&site_prefix) && !url.starts_with(&storage_prefix) {
        return Err(classify_error(
            "invalid AnimeTosho subtitle download URL".to_string(),
        ));
    }

    let response: HeldResponse = http_get_follow(&url, "application/octet-stream, */*").await?;
    check_download_status(
        AnswerSummary::new(
            response.status,
            response.header("content-type"),
            usize::try_from(response.body.len()).unwrap_or(usize::MAX),
        ),
        retry_after_seconds(&response),
    )?;
    let start = response.body.read(0, XZ_MAGIC.len()).map_err(not_held)?;
    if start != XZ_MAGIC {
        return Err(classify_error(
            "AnimeTosho subtitle is not an XZ stream".to_string(),
        ));
    }

    let content_type = response
        .header("content-type")
        .map(ToString::to_string)
        .or_else(|| Some("application/x-xz".to_string()));
    Ok(SubtitlePluginDownloadResponse {
        content_base64: String::new(),
        held_content: Some(response.body.into_reply()),
        format: reference.format.clone(),
        filename: Some(reference.filename.clone()),
        content_type,
    })
}

/// The subtitle download's answer status, as the download's failure.
///
/// A 404 means AnimeTosho no longer has the attachment the search offered, so
/// it is `item_not_found` and the host stops asking for it. Every other error
/// status, 410 included, keeps the classification it always had.
fn check_download_status(
    answer: AnswerSummary<'_>,
    retry_after: Option<u64>,
) -> Result<(), PluginError> {
    let status = answer.status;
    if status == 404 {
        return Err(plugin_error(
            codes::ITEM_NOT_FOUND,
            "The AnimeTosho subtitle file no longer exists.",
        )
        .debug(format_args!(
            "AnimeTosho subtitle download returned {}",
            answer.describe()
        ))
        .build());
    }
    if status >= 400 {
        return Err(classify_error(describe_http_failure(
            "AnimeTosho subtitle",
            answer,
            retry_after,
        )));
    }
    Ok(())
}

async fn get_json<T: for<'de> Deserialize<'de>>(
    config: &AnimeToshoConfig,
    path: &str,
) -> Result<T, String> {
    let url = api_url(config, path);
    let response: HttpResponse = http_get_follow(&url, "application/json").await?;
    if response.status_code() >= 400 {
        return Err(http_error("AnimeTosho JSON API", &response));
    }
    let envelope: ApiEnvelope<T> = scryer_plugin_pdk::json::from_slice(response.body_bytes())
        .map_err(|error| format!("AnimeTosho JSON parse error: {error}"))?;
    Ok(envelope.data)
}

fn api_url(config: &AnimeToshoConfig, path: &str) -> String {
    let mut url = format!(
        "{}/{}",
        config.base_url.trim_end_matches('/'),
        path.trim_start_matches('/')
    );
    if !config.api_key.is_empty() {
        if url.contains('?') {
            url.push('&');
        } else {
            url.push('?');
        }
        url.push_str("apikey=");
        url.push_str(&url_encode(&config.api_key));
    }
    url
}

/// Why a request got no answer.
#[derive(Debug)]
enum NoAnswer {
    /// Text [`classify_error`] reads.
    Described(String),
    /// The host's own cause, classified.
    Classified(PluginError),
}

impl From<String> for NoAnswer {
    fn from(error: String) -> Self {
        Self::Described(error)
    }
}

impl From<NoAnswer> for String {
    fn from(error: NoAnswer) -> Self {
        match error {
            NoAnswer::Described(error) => error,
            NoAnswer::Classified(error) => error.public_message,
        }
    }
}

impl From<NoAnswer> for PluginError {
    fn from(error: NoAnswer) -> Self {
        match error {
            NoAnswer::Described(error) => classify_error(error),
            NoAnswer::Classified(error) => error,
        }
    }
}

/// A file the host did not hand over, by the host's own cause.
fn not_held(error: impl Into<scryer_plugin_pdk::Error>) -> PluginError {
    let error = error.into();
    let code = scryer_plugin_pdk::error::plugin_error_from(&error).code;
    let public = if code == PluginErrorCode::UpstreamUnavailable {
        "AnimeTosho could not be reached."
    } else {
        "The AnimeTosho file could not be fetched."
    };
    plugin_error(code, public)
        .debug(format!("AnimeTosho download failed: {error}"))
        .build()
}

/// A response in the plugin's memory, or with its body left on the host.
trait Answer: Sized {
    async fn fetch(request: &HttpRequest) -> Result<Self, NoAnswer>;
    fn status(&self) -> u16;
    fn field(&self, name: &str) -> Option<&str>;
}

impl Answer for HttpResponse {
    async fn fetch(request: &HttpRequest) -> Result<Self, NoAnswer> {
        http::request::<Vec<u8>>(request, None).map_err(|error| {
            let tls = scryer_plugin_pdk::error::plugin_error_from(&error).code
                == PluginErrorCode::from(codes::TLS_ERROR);
            if tls {
                NoAnswer::Described(format!("AnimeTosho {TLS_FAILED}: {error}"))
            } else {
                NoAnswer::Described(format!("AnimeTosho request failed: {error}"))
            }
        })
    }

    fn status(&self) -> u16 {
        self.status_code()
    }

    fn field(&self, name: &str) -> Option<&str> {
        self.header(name)
    }
}

impl Answer for HeldResponse {
    async fn fetch(request: &HttpRequest) -> Result<Self, NoAnswer> {
        held::http(request, HeldBody::new(), None)
            .await
            .map_err(|error| NoAnswer::Classified(not_held(error)))
    }

    fn status(&self) -> u16 {
        self.status
    }

    fn field(&self, name: &str) -> Option<&str> {
        self.header(name)
    }
}

async fn http_get_follow<A: Answer>(url: &str, accept: &str) -> Result<A, NoAnswer> {
    let mut current = migrate_animetosho_url(url);
    for _ in 0..=MAX_REDIRECTS {
        let response = http_get_with_rate_limit_retry::<A>(&current, accept).await?;
        if !matches!(response.status(), 300..=399) {
            return Ok(response);
        }
        let Some(location) = response.field("location") else {
            return Ok(response);
        };
        current = migrate_animetosho_url(&resolve_location(&current, location)?);
        runtime::sleep(100).await;
    }
    Err("AnimeTosho request exceeded redirect limit"
        .to_string()
        .into())
}

async fn http_get_with_rate_limit_retry<A: Answer>(url: &str, accept: &str) -> Result<A, NoAnswer> {
    let mut next_delay = 0_u64;
    let fallback_delay = RATE_LIMIT_BACKOFF_SECONDS.last().copied().unwrap_or(1);
    for (attempt, default_delay) in RATE_LIMIT_BACKOFF_SECONDS
        .iter()
        .copied()
        .map(Some)
        .chain(std::iter::once(None))
        .enumerate()
    {
        if next_delay > 0 {
            runtime::sleep(next_delay.saturating_mul(1_000)).await;
        }

        let request = HttpRequest::new(url)
            .with_method("GET")
            .with_header("Accept", accept)
            .with_header("Accept-Language", "en-US,en;q=0.9")
            .with_header("User-Agent", USER_AGENT);
        let response = A::fetch(&request).await?;
        if response.status() != 429 {
            return Ok(response);
        }
        if attempt >= RATE_LIMIT_BACKOFF_SECONDS.len() {
            return Ok(response);
        }

        next_delay = match retry_after_seconds(&response) {
            Some(seconds) if seconds > MAX_RATE_LIMIT_WAIT_SECONDS => return Ok(response),
            Some(seconds) => seconds.max(1),
            None => default_delay.unwrap_or(fallback_delay),
        };
    }

    Err("AnimeTosho request exhausted retries".to_string().into())
}

fn http_error(provider: &str, response: &HttpResponse) -> String {
    describe_http_failure(
        provider,
        AnswerSummary::new(
            response.status_code(),
            content_type(response.headers()),
            response.body_len(),
        ),
        retry_after_seconds(response),
    )
}

fn describe_http_failure(
    provider: &str,
    answer: AnswerSummary<'_>,
    retry_after: Option<u64>,
) -> String {
    let status = answer.status;
    let described = answer.describe();
    if status == 429 {
        return format!(
            "{provider} rate limited; retry after {}s",
            retry_after.unwrap_or(1)
        );
    }
    if matches!(status, 401 | 403) {
        return format!("{provider} {AUTH_REJECTED}: {described}");
    }
    if status >= 500 {
        return format!("{provider} returned {described} ({SERVER_ERROR})");
    }
    format!("{provider} returned {described}")
}

fn retry_after_seconds(response: &impl Answer) -> Option<u64> {
    response
        .field("retry-after")
        .or_else(|| response.field("x-retry-after"))
        .and_then(|value| value.parse::<u64>().ok())
}

fn resolve_location(current: &str, location: &str) -> Result<String, String> {
    if location.starts_with("http://") || location.starts_with("https://") {
        return Ok(location.to_string());
    }
    if !location.starts_with('/') {
        return Err(format!(
            "unsupported relative redirect location: {location}"
        ));
    }
    let scheme_end = current
        .find("://")
        .ok_or_else(|| format!("invalid redirect base URL: {current}"))?
        + 3;
    let host_end = current[scheme_end..]
        .find('/')
        .map(|offset| scheme_end + offset)
        .unwrap_or(current.len());
    Ok(format!("{}{}", &current[..host_end], location))
}

fn parse_subtitle_links(html: &str, release_id: i64, site_url: &str) -> Vec<SubtitleLink> {
    let needle = format!("href=\"/download/{release_id}/subs/file/");
    let mut links = Vec::new();
    let mut cursor = 0;
    while let Some(offset) = html[cursor..].find(&needle) {
        let href_start = cursor + offset + "href=\"".len();
        let Some(href_end_offset) = html[href_start..].find('"') else {
            break;
        };
        let href_end = href_start + href_end_offset;
        let href = &html[href_start..href_end];
        let Some(text_start_offset) = html[href_end..].find('>') else {
            break;
        };
        let text_start = href_end + text_start_offset + 1;
        let Some(text_end_offset) = html[text_start..].find("</a>") else {
            break;
        };
        let text_end = text_start + text_end_offset;
        let label = html_unescape(&html[text_start..text_end]);
        if let Some((language, format)) = parse_subtitle_label(&label) {
            links.push(SubtitleLink {
                url: format!("{}{}", site_url.trim_end_matches('/'), href),
                subtitle_id: href.rsplit('/').next().unwrap_or_default().to_string(),
                label,
                language,
                format,
            });
        }
        cursor = text_end + "</a>".len();
    }
    links
}

fn parse_subtitle_label(label: &str) -> Option<(String, String)> {
    let start = label.rfind('[')?;
    let end = label[start..].find(']').map(|offset| start + offset)?;
    let metadata = &label[start + 1..end];
    let mut parts = metadata.split(',').map(str::trim);
    let language = normalize_language(parts.next()?, Some(label));
    let format = parts
        .next()
        .map(|value| value.to_ascii_lowercase())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "ass".to_string());
    Some((language, format))
}

fn subtitle_filename(release_id: i64, link: &SubtitleLink) -> String {
    let mut base = sanitize_filename(&format!(
        "animetosho-xyz-{release_id}-{}-{}.{}",
        link.subtitle_id, link.language, link.format
    ));
    if !base.ends_with(".xz") {
        base.push_str(".xz");
    }
    base
}

fn search_queries(request: &SubtitlePluginSearchRequest) -> Vec<String> {
    let mut titles = Vec::new();
    titles.push(request.title.clone());
    titles.extend(request.title_candidates.clone());
    titles.extend(request.title_aliases.clone());

    let mut out = Vec::new();
    for title in titles {
        let title = strip_query_context(&title);
        if title.is_empty() {
            continue;
        }
        if let Some(episode) = request.absolute_episode.or(request.episode) {
            out.push(format!("{title} {episode:02}"));
            if let Some(season) = request.season {
                out.push(format!("{title} S{season:02}E{episode:02}"));
            }
        }
        out.push(title);
    }
    dedupe(out)
}

fn external_id<'a>(request: &'a SubtitlePluginSearchRequest, key: &str) -> Option<&'a str> {
    request
        .external_ids
        .get(key)
        .and_then(|values| values.iter().find(|value| !value.trim().is_empty()))
        .map(String::as_str)
}

fn requested_language_matches(requested: &[String], language: &str) -> bool {
    requested.is_empty()
        || requested
            .iter()
            .any(|candidate| normalize_language(candidate, None) == language)
}

fn normalize_language(language: &str, label: Option<&str>) -> String {
    let language = language.trim().to_ascii_lowercase();
    let normalized = match language.as_str() {
        "ar" | "ara" | "arabic" => "ara",
        "de" | "deu" | "ger" | "german" => "deu",
        "en" | "eng" | "english" => "eng",
        "fr" | "fra" | "fre" | "french" => "fra",
        "it" | "ita" | "italian" => "ita",
        "ja" | "jpn" | "jp" | "japanese" => "jpn",
        "pt" | "por" | "portuguese" => "por",
        "ru" | "rus" | "russian" => "rus",
        "es" | "spa" | "spanish" => "spa",
        "zh" | "zho" | "chi" | "chinese" => "zho",
        other if other.len() == 3 => other,
        _ => "eng",
    };

    if normalized == "por"
        && label
            .map(|value| {
                let lower = value.to_ascii_lowercase();
                lower.contains("[br]") || lower.contains("brazil")
            })
            .unwrap_or(false)
    {
        "pob".to_string()
    } else {
        normalized.to_string()
    }
}

fn strip_query_context(query: &str) -> String {
    let tokens: Vec<&str> = query.split_whitespace().collect();
    if tokens.is_empty() {
        return query.trim().to_string();
    }

    let mut start = tokens.len();
    for index in (0..tokens.len()).rev() {
        if looks_like_context_token(tokens[index]) {
            start = index;
        } else if start != tokens.len() {
            break;
        }
    }

    if start == tokens.len() {
        query.trim().to_string()
    } else {
        query[..query.rfind(tokens[start]).unwrap_or(query.len())]
            .trim()
            .to_string()
    }
}

fn looks_like_context_token(token: &str) -> bool {
    let trimmed = token.trim_matches(|ch: char| !ch.is_ascii_alphanumeric());
    if trimmed.is_empty() {
        return false;
    }
    let upper = trimmed.to_ascii_uppercase();
    if let Some(rest) = upper.strip_prefix('S') {
        return rest.chars().all(|ch| ch.is_ascii_digit())
            || rest.split_once('E').is_some_and(|(season, episode)| {
                !season.is_empty()
                    && !episode.is_empty()
                    && season.chars().all(|ch| ch.is_ascii_digit())
                    && episode.chars().all(|ch| ch.is_ascii_digit())
            });
    }
    trimmed.chars().all(|ch| ch.is_ascii_digit())
}

fn dedupe(values: Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    for value in values {
        if !value.trim().is_empty()
            && out
                .iter()
                .all(|existing: &String| !existing.eq_ignore_ascii_case(&value))
        {
            out.push(value);
        }
    }
    out
}

fn sanitize_filename(value: &str) -> String {
    value
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("animetosho-xyz-subtitle")
        .trim()
        .chars()
        .map(|ch| {
            if ch.is_control() || matches!(ch, ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                '_'
            } else {
                ch
            }
        })
        .collect::<String>()
}

fn html_unescape(value: &str) -> String {
    value
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
}

fn config_string(key: &str) -> Result<Option<String>, String> {
    Ok(config::get(key)
        .map_err(|error| format!("failed to read config {key}: {error}"))?
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty()))
}

fn url_encode(input: &str) -> String {
    let mut output = String::with_capacity(input.len() * 2);
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                output.push(byte as char)
            }
            b' ' => output.push_str("%20"),
            _ => {
                output.push('%');
                output.push_str(&format!("{byte:02X}"));
            }
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_that_was_not_fetched_keeps_the_host_s_cause() {
        use scryer_plugin_pdk::held::HeldHttpError;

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

    fn answer(status: u16, body: &str) -> AnswerSummary<'static> {
        AnswerSummary::new(status, Some("text/html"), body.len())
    }

    #[test]
    fn a_download_animetosho_no_longer_has_is_item_not_found() {
        let status = 404;
        let error =
            check_download_status(answer(status, "fixture upstream text"), None).unwrap_err();
        assert_eq!(error.code, PluginErrorCode::from(codes::ITEM_NOT_FOUND));
        assert!(!error.public_message.contains("fixture upstream text"));
        let debug = error.debug_message.as_deref().unwrap();
        assert!(debug.contains(&format!("HTTP {status}")));
        assert!(!debug.contains("fixture upstream text"), "{debug}");
    }

    #[test]
    fn other_download_failures_are_not_item_not_found() {
        for status in [401, 403, 410, 429, 500, 503] {
            let error = check_download_status(answer(status, "busy"), None).unwrap_err();
            assert_ne!(
                error.code,
                PluginErrorCode::from(codes::ITEM_NOT_FOUND),
                "HTTP {status}"
            );
        }
        assert_eq!(
            check_download_status(answer(500, "busy"), None)
                .unwrap_err()
                .code,
            PluginErrorCode::UpstreamUnavailable
        );
        assert_eq!(
            check_download_status(answer(410, "busy"), None)
                .unwrap_err()
                .code,
            PluginErrorCode::Temporary
        );
        assert!(check_download_status(answer(200, ""), None).is_ok());
    }

    #[test]
    fn http_failures_carry_their_codes_without_upstream_text() {
        let refused = classify_error(describe_http_failure(
            "AnimeTosho JSON API",
            answer(403, "fixture upstream text"),
            None,
        ));
        assert_eq!(refused.code, PluginErrorCode::AuthFailed);
        assert!(!refused.public_message.contains("fixture upstream text"));
        assert!(
            !refused
                .debug_message
                .as_deref()
                .unwrap()
                .contains("fixture upstream text")
        );

        let limited = classify_error(describe_http_failure(
            "AnimeTosho",
            answer(429, ""),
            Some(40),
        ));
        assert_eq!(limited.code, PluginErrorCode::RateLimited);
        assert_eq!(limited.retry_after_seconds, Some(40));

        assert_eq!(
            classify_error(describe_http_failure("AnimeTosho", answer(502, ""), None)).code,
            PluginErrorCode::UpstreamUnavailable
        );
        assert_eq!(
            classify_error("AnimeTosho JSON parse error: expected value".to_string()).code,
            PluginErrorCode::from(codes::INVALID_RESPONSE)
        );
    }
    use std::collections::BTreeMap;

    #[test]
    fn descriptor_allows_empty_api_key() {
        let descriptor = descriptor();
        let ProviderDescriptor::Subtitle(provider) = descriptor.provider else {
            panic!("expected subtitle provider");
        };
        let api_key = provider
            .config_fields
            .iter()
            .find(|field| field.key == "api_key")
            .expect("api key field");
        assert!(!api_key.required);
        assert_eq!(provider.provider_type, "animetosho-xyz");
    }

    #[test]
    fn configuration_accepts_missing_and_blank_api_keys() {
        for key in [None, Some(""), Some("   ")] {
            let config = AnimeToshoConfig::from_config(|name| {
                Ok(if name == "api_key" {
                    key.map(str::to_string)
                } else {
                    None
                })
            })
            .expect("API key is optional");
            assert!(config.api_key.is_empty());
            for path in ["/json/v1/search?q=test", "/json/v1/torrent/42"] {
                assert_eq!(api_url(&config, path), format!("{DEFAULT_BASE_URL}{path}"));
            }
        }
    }

    #[test]
    fn parses_release_page_subtitle_links() {
        let html = r#"
          <a href="/download/619135/subs/all">All Attachments</a> |
          <a href="/download/619135/subs/file/94001">English [eng, ASS]</a>,
          <a href="/download/619135/subs/file/94006">Portuguese[BR] [por, ASS]</a>,
          <a href="/download/619135/subs/file/94009">Spanish [spa, ASS]</a>
        "#;

        let links = parse_subtitle_links(html, 619135, DEFAULT_SITE_URL);

        assert_eq!(links.len(), 3);
        assert_eq!(links[0].subtitle_id, "94001");
        assert_eq!(links[0].language, "eng");
        assert_eq!(links[0].format, "ass");
        assert_eq!(links[1].language, "pob");
        assert_eq!(
            links[2].url,
            "https://animetosho.net/download/619135/subs/file/94009"
        );
    }

    #[test]
    fn requested_language_matching_normalizes_codes() {
        assert!(requested_language_matches(&["english".to_string()], "eng"));
        assert!(requested_language_matches(&["chi".to_string()], "zho"));
        assert!(requested_language_matches(&["pt".to_string()], "por"));
        assert!(!requested_language_matches(&["jpn".to_string()], "eng"));
    }

    #[test]
    fn builds_episode_search_queries() {
        let request = SubtitlePluginSearchRequest {
            media_kind: SubtitleQueryMediaKind::Episode,
            community_entry: None,
            facet: Some("anime".to_string()),
            file_hash: None,
            imdb_id: None,
            series_imdb_id: None,
            title: "Wistoria Wand and Sword S02E12".to_string(),
            title_aliases: vec![],
            title_candidates: vec![],
            year: None,
            season: Some(2),
            episode: Some(12),
            absolute_episode: Some(12),
            external_ids: BTreeMap::new(),
            languages: vec![],
            release_group: None,
            source: None,
            video_codec: None,
            audio_codec: None,
            resolution: None,
            hearing_impaired: None,
            include_ai_translated: false,
            include_machine_translated: false,
        };

        let queries = search_queries(&request);

        assert!(queries.contains(&"Wistoria Wand and Sword 12".to_string()));
        assert!(queries.contains(&"Wistoria Wand and Sword S02E12".to_string()));
    }
}

// Rewrite only the URL hostname, never credentials, paths, or lookalike domains.
fn migrate_animetosho_url(value: &str) -> String {
    let value = value.trim();
    let Some((scheme, rest)) = value.split_once("://") else {
        return value.to_string();
    };
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return value.to_string();
    }
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let host_start = authority.rfind('@').map_or(0, |index| index + 1);
    let host_end = authority[host_start..]
        .find(':')
        .map_or(authority.len(), |index| host_start + index);
    let hostname = authority[host_start..host_end]
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if hostname != "animetosho.xyz" && !hostname.ends_with(".animetosho.xyz") {
        return value.to_string();
    }
    let hostname = format!("{}.net", hostname.strip_suffix(".xyz").unwrap());
    format!(
        "{scheme}://{}{hostname}{}{}",
        &authority[..host_start],
        &authority[host_end..],
        &rest[authority_end..]
    )
}

#[cfg(test)]
mod legacy_url_tests {
    use super::*;
    #[test]
    fn descriptor_authorizes_the_migration_domain() {
        let descriptor = descriptor();
        let hosts = descriptor.allowed_hosts();
        assert!(hosts.iter().any(|host| host == "animetosho.net"));
        assert!(hosts.iter().any(|host| host == "*.animetosho.net"));
        assert!(!hosts.iter().any(|host| host == "*"));
    }

    #[test]
    fn migrates_only_legacy_hostnames() {
        for (before, after) in [
            ("https://feed.animetosho.xyz", "https://feed.animetosho.net"),
            (
                " http://FEED.ANIMETOSHO.XYZ:8080/api?q=1#part ",
                "http://feed.animetosho.net:8080/api?q=1#part",
            ),
            (
                "https://animetosho.xyz./download/42",
                "https://animetosho.net/download/42",
            ),
            (
                "https://storage.animetosho.xyz/releases/42.xz",
                "https://storage.animetosho.net/releases/42.xz",
            ),
            (
                "https://user:pass@feed.animetosho.xyz/api",
                "https://user:pass@feed.animetosho.net/api",
            ),
        ] {
            assert_eq!(migrate_animetosho_url(before), after);
        }
        for custom in [
            "https://feed.animetosho.xyz.example.test/path",
            "https://notanimetosho.xyz/",
            "https://feed.animetosho.xyz@example.test/path",
            "https://example.test/?url=https://animetosho.xyz",
            "https://example.test/animetosho.xyz",
            "https://feed.animetosho.net/",
            "http://[::1]:8080/",
        ] {
            assert_eq!(migrate_animetosho_url(custom), custom);
        }
    }
}

#[cfg(test)]
mod legacy_config_tests {
    use super::*;
    #[test]
    fn saved_configuration_uses_net_for_search_and_download() {
        let config = AnimeToshoConfig::from_config(|key| {
            Ok(match key {
                "base_url" => Some("https://feed.animetosho.xyz/".into()),
                "site_url" => Some("https://animetosho.xyz".into()),
                "api_key" => Some("test-key".into()),
                _ => None,
            })
        })
        .unwrap();
        assert_eq!(
            api_url(&config, "/json/v1/search?q=test"),
            "https://feed.animetosho.net/json/v1/search?q=test&apikey=test-key"
        );
        let links = parse_subtitle_links(
            r#"<a href="/download/42/subs/file/7">English [eng, ASS]</a>"#,
            42,
            &config.site_url,
        );
        assert_eq!(
            links[0].url,
            "https://animetosho.net/download/42/subs/file/7"
        );
    }
}
