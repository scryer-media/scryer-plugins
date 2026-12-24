//! Subdl subtitles, as a WASI Preview 2 component.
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
//! Provider behaviour is unchanged — the same query construction, the same
//! TMDB fallback, the same season-pack unpack-file expansion, the same retry
//! policy and match hints.
//!
//! ## [`Failure`] finally reaches the host
//!
//! This provider already classified every failure ([`FailureKind`]) and used
//! that classification for `validate_config`. Before the move the other two
//! operations threw the classification away and reported a bare message as a
//! host-visible fault. The typed [`PluginResult::Err`] channel carries it, so
//! `search` and `download` now report the same kind of problem
//! `validate_config` always did — including the retry hint on a rate limit.
//!
//! ## No host archive extraction here
//!
//! Subdl serves zipped subtitles, and this provider has never opened one: it
//! forwards the container and lets Scryer's own extraction step deal with it.
//! There is therefore nothing to extract, and the file never leaves the host.

use std::collections::BTreeSet;
use std::time::Duration;

use scryer_plugin_pdk::held::{self, HeldBody, HeldResponse};
use scryer_plugin_pdk::json::{AnswerSummary, content_type};
use scryer_plugin_pdk::sdk::command::{PluginSubtitleCommand, PluginSubtitleCommandResult};
use scryer_plugin_pdk::{HttpRequest, HttpResponse, codes, config, http, plugin_error, runtime};
use scryer_plugin_sdk::current_sdk_constraint;
use scryer_plugin_sdk::{
    ConfigFieldDef, ConfigFieldType, ConfigFieldValueSource, PluginDescriptor, PluginError,
    PluginErrorCode, PluginResult, ProviderDescriptor, SDK_VERSION, SubtitleCapabilities,
    SubtitleDescriptor, SubtitleMatchHint, SubtitleMatchHintKind, SubtitlePluginCandidate,
    SubtitlePluginDownloadRequest, SubtitlePluginDownloadResponse, SubtitlePluginSearchRequest,
    SubtitlePluginSearchResponse, SubtitlePluginValidateConfigRequest,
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

const API_BASE: &str = "https://api.subdl.com/api/v1";
const DOWNLOAD_BASE: &str = "https://dl.subdl.com";
const PAGE_BASE: &str = "https://subdl.com";
const USER_AGENT: &str = concat!(env!("CARGO_PKG_NAME"), " v", env!("CARGO_PKG_VERSION"));
/// The most of a refusal that is read for the daily limit.
const MAX_REFUSAL_BYTES: usize = 64 * 1024;
const RETRY_AMOUNT: usize = 3;
const RETRY_TIMEOUT_SECS: u64 = 5;
const MAX_RATE_LIMIT_WAIT_SECONDS: i64 = 10;
const VALIDATION_PROBE_TITLE: &str = "Inception";
const SUBS_PER_PAGE: &str = "30";

#[derive(Clone)]
struct SubdlConfig {
    api_key: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FailureKind {
    InvalidConfig,
    AuthFailed,
    RateLimited,
    Unreachable,
    Unsupported,
    Provider,
}

#[derive(Debug, Clone)]
struct Failure {
    kind: FailureKind,
    message: String,
    retry_after_seconds: Option<i64>,
    /// A PDK code more specific than the kind's own.
    code: Option<PluginErrorCode>,
}

#[derive(Debug, Clone)]
struct SubdlQuery {
    movie_title: Option<String>,
    imdb_id: Option<String>,
    tmdb_id: Option<String>,
    year: Option<i32>,
    languages: Vec<String>,
    media_kind: SubtitleQueryMediaKind,
    season: Option<i32>,
    episode: Option<i32>,
}

#[derive(Debug, Clone)]
struct SearchContext {
    imdb_hint: bool,
    series_imdb_hint: bool,
    external_id_hints: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct SubdlDownloadRef {
    download_url: String,
    filename: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    content_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    page_url: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SubdlSearchResponse {
    #[serde(default)]
    status: Option<bool>,
    #[serde(default)]
    success: Option<bool>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    results: Vec<SubdlResult>,
    #[serde(default)]
    subtitles: Vec<SubdlSubtitleItem>,
}

#[derive(Debug, Deserialize)]
struct SubdlResult {
    #[serde(default)]
    imdb_id: Option<String>,
    #[serde(default)]
    tmdb_id: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Deserialize)]
struct SubdlSubtitleItem {
    language: String,
    #[serde(default)]
    comment: String,
    #[serde(default)]
    hi: bool,
    url: String,
    #[serde(default, alias = "subtitlePage")]
    subtitle_page: Option<String>,
    #[serde(default)]
    name: String,
    #[serde(default)]
    releases: Vec<String>,
    #[serde(default)]
    author: Option<String>,
    #[serde(default)]
    season: Option<i32>,
    #[serde(default)]
    episode: Option<i32>,
    #[serde(default)]
    episode_from: Option<i32>,
    #[serde(default)]
    episode_end: Option<i32>,
    #[serde(default)]
    unpack_files: Vec<SubdlUnpackFile>,
}

#[derive(Debug, Clone, Deserialize)]
struct SubdlUnpackFile {
    #[serde(default)]
    name: String,
    #[serde(default)]
    release_name: Option<String>,
    #[serde(default)]
    season: Option<i32>,
    #[serde(default)]
    episode: Option<i32>,
    language: String,
    #[serde(default)]
    hi: bool,
    #[serde(default)]
    format: Option<String>,
    url: String,
}

/// What the answer said about the file.
#[derive(Debug)]
struct DownloadArtifact {
    content_type: Option<String>,
    filename: Option<String>,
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
        // Subdl is a catalog provider: it serves subtitles that already exist
        // upstream and has no generator. The host reads
        // `SubtitleCapabilities::mode` and never routes a generate here, so
        // this arm answers in-band rather than trapping.
        PluginSubtitleCommand::Generate(_) => {
            PluginSubtitleCommandResult::Generate(PluginResult::Err(
                plugin_error(
                    PluginErrorCode::Unsupported,
                    "Subdl is a catalog subtitle provider and cannot generate subtitles",
                )
                .debug("SubtitleProviderMode::Catalog advertises no generate capability")
                .build(),
            ))
        }
        // Alignment moved into this envelope when the subtitle-sync plugin
        // migrated off its own transport, so every subtitle provider now sees
        // the operation whether or not it can serve one. Subdl cannot: it has
        // no audio decoder and advertises no `sync` capability. Same in-band
        // refusal as `Generate`, for the same reason.
        PluginSubtitleCommand::Sync(_) => PluginSubtitleCommandResult::Sync(PluginResult::Err(
            plugin_error(PluginErrorCode::Unsupported, "Subdl cannot align subtitles")
                .debug("SubtitleCapabilities::sync is None for this provider")
                .build(),
        )),
        PluginSubtitleCommand::Cleanup(_) => {
            PluginSubtitleCommandResult::Cleanup(PluginResult::Err(
                plugin_error(
                    PluginErrorCode::Unsupported,
                    "Subdl cannot repair subtitles",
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
    match SubdlConfig::from_host() {
        Ok(config) => match validate_config_impl(&config) {
            Ok(()) => SubtitlePluginValidateConfigResponse {
                status: SubtitleValidateConfigStatus::Valid,
                message: None,
                retry_after_seconds: None,
            },
            Err(failure) => validation_error_response(&failure),
        },
        Err(failure) => validation_error_response(&failure),
    }
}

fn search(request: &SubtitlePluginSearchRequest) -> PluginResult<SubtitlePluginSearchResponse> {
    let config = match SubdlConfig::from_host() {
        Ok(config) => config,
        Err(failure) => return PluginResult::Err(failure.into_plugin_error()),
    };
    match search_subtitles_impl(&config, request) {
        Ok(results) => PluginResult::Ok(SubtitlePluginSearchResponse { results }),
        Err(failure) => PluginResult::Err(failure.into_plugin_error()),
    }
}

async fn download(
    request: &SubtitlePluginDownloadRequest,
) -> PluginResult<SubtitlePluginDownloadResponse> {
    let config = match SubdlConfig::from_host() {
        Ok(config) => config,
        Err(failure) => return PluginResult::Err(failure.into_plugin_error()),
    };
    let reference: SubdlDownloadRef =
        match scryer_plugin_pdk::json::from_str(&request.provider_file_id) {
            Ok(reference) => reference,
            Err(error) => {
                return PluginResult::Err(
                    Failure::new(
                        FailureKind::Unsupported,
                        format!("Subdl subtitle reference is not valid: {error}"),
                    )
                    .into_plugin_error(),
                );
            }
        };
    match download_subtitle_impl(&config, &reference).await {
        Ok(response) => PluginResult::Ok(response),
        Err(failure) => PluginResult::Err(failure.into_plugin_error()),
    }
}

impl Failure {
    /// The typed counterpart of [`validation_error_response`].
    ///
    /// Both read the same [`FailureKind`], so a `search` or `download` failure
    /// and a `validate_config` failure describe the same problem the same way.
    /// A specific code, where one was recorded, refines the kind's code. The
    /// message can carry Subdl's own text, so it goes to the debug detail;
    /// configuration messages are the plugin's own wording and stay public.
    fn into_plugin_error(self) -> PluginError {
        let code: PluginErrorCode = match (self.code.clone(), self.kind) {
            (Some(code), _) => code,
            (None, FailureKind::InvalidConfig) => PluginErrorCode::InvalidConfig,
            (None, FailureKind::AuthFailed) => PluginErrorCode::AuthFailed,
            (None, FailureKind::RateLimited) => PluginErrorCode::RateLimited,
            (None, FailureKind::Unreachable) => PluginErrorCode::UpstreamUnavailable,
            (None, FailureKind::Unsupported | FailureKind::Provider) => PluginErrorCode::Temporary,
        };
        if self.kind == FailureKind::InvalidConfig {
            return plugin_error(code, self.message).build();
        }
        let mut builder = plugin_error(code.clone(), public_message(&code)).debug(self.message);
        if let Some(seconds) = self.retry_after_seconds {
            builder = builder.retry_after_seconds(seconds);
        }
        builder.build()
    }

    /// The operator-facing sentence for this failure.
    fn public_message(&self) -> String {
        if self.kind == FailureKind::InvalidConfig {
            return self.message.clone();
        }
        self.clone().into_plugin_error().public_message
    }
}

fn public_message(code: &PluginErrorCode) -> &'static str {
    match code {
        code if *code == PluginErrorCode::from(codes::INVALID_API_KEY) => {
            "Subdl rejected the API key."
        }
        code if *code == PluginErrorCode::from(codes::QUOTA_EXCEEDED) => {
            "The Subdl daily download limit is used up."
        }
        code if *code == PluginErrorCode::from(codes::ITEM_NOT_FOUND) => {
            "The Subdl subtitle file no longer exists."
        }
        code if *code == PluginErrorCode::from(codes::INVALID_RESPONSE) => {
            "Subdl returned a response Scryer could not read."
        }
        code if *code == PluginErrorCode::from(codes::TLS_ERROR) => {
            "A secure connection to Subdl could not be established."
        }
        PluginErrorCode::AuthFailed => "Subdl rejected the credentials.",
        PluginErrorCode::RateLimited => "Subdl is rate limiting requests.",
        PluginErrorCode::UpstreamUnavailable => {
            "Subdl could not be reached or answered with a server error."
        }
        _ => "The Subdl request could not be completed.",
    }
}

impl SubdlConfig {
    fn from_host() -> Result<Self, Failure> {
        Ok(Self {
            api_key: config_required_string("api_key")?,
        })
    }
}

impl Failure {
    fn new(kind: FailureKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            retry_after_seconds: None,
            code: None,
        }
    }

    fn with_code(mut self, code: impl Into<PluginErrorCode>) -> Self {
        self.code = Some(code.into());
        self
    }

    fn with_retry_after(mut self, retry_after_seconds: Option<i64>) -> Self {
        self.retry_after_seconds = retry_after_seconds;
        self
    }
}

fn descriptor() -> PluginDescriptor {
    PluginDescriptor {
        id: "subdl".to_string(),
        name: "Subdl".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        sdk_version: SDK_VERSION.to_string(),
        sdk_constraint: current_sdk_constraint(),
        socket_permissions: vec![],
        settings: vec![],
        provider: ProviderDescriptor::Subtitle(SubtitleDescriptor {
            provider_type: "subdl".to_string(),
            provider_aliases: vec![],
            config_fields: vec![ConfigFieldDef {
                key: "api_key".to_string(),
                label: "Subdl API Key".to_string(),
                field_type: ConfigFieldType::Password,
                required: true,
                default_value: None,
                value_source: ConfigFieldValueSource::User,
                role: None,
                host_binding: None,
                options: vec![],
                help_text: Some("API key from your Subdl account.".to_string()),
                ..Default::default()
            }],
            default_base_url: Some(API_BASE.to_string()),
            allowed_hosts: vec![
                "api.subdl.com".to_string(),
                "dl.subdl.com".to_string(),
                "subdl.com".to_string(),
            ],
            capabilities: SubtitleCapabilities {
                mode: SubtitleProviderMode::Catalog,
                supported_media_kinds: vec![
                    SubtitleQueryMediaKind::Movie,
                    SubtitleQueryMediaKind::Episode,
                ],
                recommended_facets: vec!["movie".to_string(), "series".to_string()],
                supports_hash_lookup: false,
                supports_forced: true,
                supports_hearing_impaired: true,
                supports_ai_translated: false,
                supports_machine_translated: false,
                supported_languages: supported_languages(),
                ..SubtitleCapabilities::default()
            },
        }),
    }
}

fn supported_languages() -> Vec<String> {
    language_mappings()
        .iter()
        .map(|(_, code)| (*code).to_string())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn validate_config_impl(config: &SubdlConfig) -> Result<(), Failure> {
    let query = SubdlQuery {
        movie_title: Some(VALIDATION_PROBE_TITLE.to_string()),
        imdb_id: None,
        tmdb_id: None,
        year: None,
        languages: vec!["EN".to_string()],
        media_kind: SubtitleQueryMediaKind::Movie,
        season: None,
        episode: None,
    };
    match execute_search_request(config, &query) {
        Ok(_) => Ok(()),
        Err(failure) if looks_like_not_found(&failure.message) => Ok(()),
        Err(failure) => Err(failure),
    }
}

fn search_subtitles_impl(
    config: &SubdlConfig,
    request: &SubtitlePluginSearchRequest,
) -> Result<Vec<SubtitlePluginCandidate>, Failure> {
    let Some(query) = build_query(request) else {
        return Ok(Vec::new());
    };

    let primary_context = SearchContext::from_response_hint(request, None);
    let response = execute_search_request(config, &query)?;
    let mut results = response_to_candidates(request, &response, &primary_context);

    if request.media_kind == SubtitleQueryMediaKind::Movie
        && should_try_tmdb_fallback(&query, &response)
    {
        let fallback_query = SubdlQuery {
            movie_title: None,
            imdb_id: None,
            tmdb_id: query.tmdb_id.clone(),
            year: query.year,
            languages: query.languages.clone(),
            media_kind: SubtitleQueryMediaKind::Movie,
            season: None,
            episode: None,
        };
        let tmdb_response = execute_search_request(config, &fallback_query)?;
        let context = SearchContext::from_response_hint(request, tmdb_response.results.first());
        results = response_to_candidates(request, &tmdb_response, &context);
    }

    Ok(results)
}

fn build_query(request: &SubtitlePluginSearchRequest) -> Option<SubdlQuery> {
    let languages = requested_languages(request)?;
    let movie_title = match request.media_kind {
        SubtitleQueryMediaKind::Movie => title_for_search(request),
        SubtitleQueryMediaKind::Episode => title_for_search(request),
    };

    let imdb_id = match request.media_kind {
        SubtitleQueryMediaKind::Episode => request.series_imdb_id.clone(),
        SubtitleQueryMediaKind::Movie => request.imdb_id.clone(),
    }
    .filter(|value| !value.trim().is_empty());

    let tmdb_id = if request.media_kind == SubtitleQueryMediaKind::Movie {
        first_external_id(request, "tmdb")
    } else {
        None
    };

    Some(SubdlQuery {
        movie_title: if imdb_id.is_some() { None } else { movie_title },
        imdb_id,
        tmdb_id,
        year: request.year,
        languages,
        media_kind: request.media_kind,
        season: request.season,
        episode: request.episode,
    })
}

fn requested_languages(request: &SubtitlePluginSearchRequest) -> Option<Vec<String>> {
    let mapped = request
        .languages
        .iter()
        .filter_map(|language| to_subdl_language(language))
        .collect::<BTreeSet<_>>();
    (!mapped.is_empty()).then(|| mapped.into_iter().collect())
}

fn title_for_search(request: &SubtitlePluginSearchRequest) -> Option<String> {
    request
        .title_candidates
        .iter()
        .chain(std::iter::once(&request.title))
        .chain(request.title_aliases.iter())
        .find_map(|candidate| normalize_non_empty(candidate))
}

fn first_external_id(request: &SubtitlePluginSearchRequest, source: &str) -> Option<String> {
    request
        .external_ids
        .get(source)
        .and_then(|values| values.iter().find_map(|value| normalize_non_empty(value)))
}

fn execute_search_request(
    config: &SubdlConfig,
    query: &SubdlQuery,
) -> Result<SubdlSearchResponse, Failure> {
    let url = search_url(config, query);
    retry_request(|| http_get_json(&url), RETRY_AMOUNT, RETRY_TIMEOUT_SECS)
}

fn should_try_tmdb_fallback(query: &SubdlQuery, response: &SubdlSearchResponse) -> bool {
    query.tmdb_id.is_some() && !response.success_flag()
}

fn search_url(config: &SubdlConfig, query: &SubdlQuery) -> String {
    let mut params = vec![
        ("api_key", config.api_key.clone()),
        ("languages", query.languages.join(",")),
        ("subs_per_page", SUBS_PER_PAGE.to_string()),
        ("comment", "1".to_string()),
        ("releases", "1".to_string()),
        ("hi", "1".to_string()),
        ("bazarr", "1".to_string()),
    ];

    match query.media_kind {
        SubtitleQueryMediaKind::Episode => {
            params.push(("type", "tv".to_string()));
            params.push(("full_season", "1".to_string()));
            params.push(("unpack", "1".to_string()));
            if let Some(episode) = query.episode {
                params.push(("episode_number", episode.to_string()));
            }
            if let Some(season) = query.season {
                params.push(("season_number", season.to_string()));
            }
        }
        SubtitleQueryMediaKind::Movie => {
            params.push(("type", "movie".to_string()));
        }
    }

    if let Some(title) = query.movie_title.as_ref() {
        params.push(("film_name", title.clone()));
    }
    if let Some(imdb_id) = query.imdb_id.as_ref() {
        params.push(("imdb_id", imdb_id.clone()));
    }
    if let Some(tmdb_id) = query.tmdb_id.as_ref() {
        params.push(("tmdb_id", tmdb_id.clone()));
    }
    if let Some(year) = query.year {
        params.push(("year", year.to_string()));
    }

    format!(
        "{}/subtitles?{}",
        API_BASE.trim_end_matches('/'),
        encode_query(&params)
    )
}

fn response_to_candidates(
    request: &SubtitlePluginSearchRequest,
    response: &SubdlSearchResponse,
    context: &SearchContext,
) -> Vec<SubtitlePluginCandidate> {
    response
        .subtitles
        .iter()
        .flat_map(|item| subtitle_item_to_candidates(request, item, context))
        .collect()
}

fn subtitle_item_to_candidates(
    request: &SubtitlePluginSearchRequest,
    item: &SubdlSubtitleItem,
    context: &SearchContext,
) -> Vec<SubtitlePluginCandidate> {
    if request.media_kind == SubtitleQueryMediaKind::Episode
        && is_season_pack(item, request.media_kind)
    {
        let unpacked = item
            .unpack_files
            .iter()
            .filter(|file| unpack_file_matches_request(file, request))
            .filter_map(|file| unpack_file_to_candidate(request, item, file, context))
            .collect::<Vec<_>>();
        if !unpacked.is_empty() {
            return unpacked;
        }
    }

    subtitle_item_to_candidate(request, item, context)
        .into_iter()
        .collect()
}

fn subtitle_item_to_candidate(
    request: &SubtitlePluginSearchRequest,
    item: &SubdlSubtitleItem,
    context: &SearchContext,
) -> Option<SubtitlePluginCandidate> {
    let language = from_subdl_language(&item.language)?;
    if !requested_language_matches(&request.languages, &language) {
        return None;
    }

    let forced = is_forced(item);
    let hearing_impaired = item.hi || is_hi(item);
    let filename = subtitle_filename(item);
    let download_url = absolute_url(DOWNLOAD_BASE, item.url.as_str());
    let page_url = item
        .subtitle_page
        .as_deref()
        .map(|url| absolute_url(PAGE_BASE, url));
    let provider_file_id = provider_file_id(
        download_url,
        filename,
        infer_content_type_from_filename(&subtitle_filename(item)),
        page_url,
    )?;

    let match_hints = build_match_hints(
        request,
        context,
        &language,
        item.season,
        episode_hint_for_item(request, item),
        item.releases.iter().map(String::as_str),
    );

    Some(SubtitlePluginCandidate {
        provider_file_id,
        language,
        release_info: (!item.releases.is_empty()).then(|| item.releases.join(", ")),
        hearing_impaired,
        forced,
        ai_translated: false,
        machine_translated: false,
        uploader: normalize_non_empty(item.author.as_deref().unwrap_or_default()),
        download_count: None,
        match_hints,
    })
}

fn unpack_file_to_candidate(
    request: &SubtitlePluginSearchRequest,
    item: &SubdlSubtitleItem,
    unpack: &SubdlUnpackFile,
    context: &SearchContext,
) -> Option<SubtitlePluginCandidate> {
    let language = from_subdl_language(&unpack.language)?;
    if !requested_language_matches(&request.languages, &language) {
        return None;
    }

    let filename = unpacked_filename(unpack)?;
    let release_info = unpack
        .release_name
        .as_deref()
        .and_then(normalize_non_empty)
        .or_else(|| (!item.releases.is_empty()).then(|| item.releases.join(", ")));
    let provider_file_id = provider_file_id(
        absolute_url(DOWNLOAD_BASE, unpack.url.as_str()),
        filename.clone(),
        infer_content_type_from_filename(filename.as_str()),
        item.subtitle_page
            .as_deref()
            .map(|url| absolute_url(PAGE_BASE, url)),
    )?;

    let release_hints = unpack
        .release_name
        .iter()
        .map(String::as_str)
        .chain(item.releases.iter().map(String::as_str));
    let match_hints = build_match_hints(
        request,
        context,
        &language,
        unpack.season.or(item.season),
        unpack.episode,
        release_hints,
    );

    Some(SubtitlePluginCandidate {
        provider_file_id,
        language,
        release_info,
        hearing_impaired: unpack.hi || item.hi || is_hi(item),
        forced: is_forced(item),
        ai_translated: false,
        machine_translated: false,
        uploader: normalize_non_empty(item.author.as_deref().unwrap_or_default()),
        download_count: None,
        match_hints,
    })
}

async fn download_subtitle_impl(
    _config: &SubdlConfig,
    reference: &SubdlDownloadRef,
) -> Result<SubtitlePluginDownloadResponse, Failure> {
    let mut attempt = 1;
    let response = loop {
        match fetch_file(reference.download_url.as_str()).await {
            Err(failure) if attempt < RETRY_AMOUNT && failure.is_retryable() => {
                attempt += 1;
                runtime::sleep(RETRY_TIMEOUT_SECS * 1_000).await;
            }
            result => break result?,
        }
    };
    let artifact = DownloadArtifact {
        content_type: response
            .header("content-type")
            .and_then(normalize_non_empty),
        filename: response
            .header("content-disposition")
            .and_then(content_disposition_filename),
    };
    Ok(SubtitlePluginDownloadResponse {
        held_content: Some(response.body.into_reply()),
        ..download_response_from_artifact(reference, artifact)
    })
}

fn download_response_from_artifact(
    reference: &SubdlDownloadRef,
    artifact: DownloadArtifact,
) -> SubtitlePluginDownloadResponse {
    let filename = artifact
        .filename
        .or_else(|| normalize_non_empty(reference.filename.as_str()))
        .or_else(|| filename_from_url(reference.download_url.as_str()))
        .unwrap_or_else(|| "subdl.bin".to_string());
    let format = file_extension(filename.as_str())
        .or_else(|| format_from_content_type(reference.content_type.as_deref()))
        .or_else(|| format_from_content_type(artifact.content_type.as_deref()))
        .unwrap_or("zip")
        .to_string();
    let content_type = artifact
        .content_type
        .or(reference.content_type.clone())
        .or_else(|| infer_content_type_from_filename(filename.as_str()));

    SubtitlePluginDownloadResponse {
        content_base64: String::new(),
        held_content: None,
        format,
        filename: Some(filename),
        content_type,
    }
}

fn http_get_json(url: &str) -> Result<SubdlSearchResponse, Failure> {
    let request = HttpRequest::new(url)
        .with_method("GET")
        .with_header("Accept", "application/json")
        .with_header("User-Agent", USER_AGENT);
    let response = http::request::<Vec<u8>>(&request, None)
        .map_err(|error| transport_failure("Subdl request failed", &error))?;

    map_http_status("Subdl search", &response)?;
    let parsed: SubdlSearchResponse = scryer_plugin_pdk::json::from_slice(response.body_bytes())
        .map_err(|error| {
            Failure::new(
                FailureKind::Unsupported,
                format!("Subdl JSON parse error: {error}"),
            )
            .with_code(codes::INVALID_RESPONSE)
        })?;
    if !parsed.success_flag() {
        let error = parsed
            .error
            .clone()
            .unwrap_or_else(|| "Subdl search failed".to_string());
        if looks_like_not_found(&error) {
            return Ok(parsed);
        }
        if names_api_key(&error) {
            return Err(
                Failure::new(FailureKind::AuthFailed, error).with_code(codes::INVALID_API_KEY)
            );
        }
        return Err(Failure::new(FailureKind::Provider, error));
    }
    Ok(parsed)
}

/// Fetch a file and leave it on the host.
async fn fetch_file(url: &str) -> Result<HeldResponse, Failure> {
    let request = HttpRequest::new(url)
        .with_method("GET")
        .with_header("Accept", "*/*")
        .with_header("User-Agent", USER_AGENT);
    let response = held::http(&request, HeldBody::new(), None)
        .await
        .map_err(not_held)?;

    if response.status != 200 {
        let body = response
            .body
            .read_all(MAX_REFUSAL_BYTES)
            .unwrap_or_default();
        download_status_failure(
            AnswerSummary::new(
                response.status,
                response.header("content-type"),
                usize::try_from(response.body.len()).unwrap_or(usize::MAX),
            ),
            &body,
            parse_retry_after(|name| response.header(name)),
        )?;
    }
    Ok(response)
}

/// The subtitle download's answer status, as the download's failure.
///
/// A 404 or 410 means Subdl no longer has the file the search offered, so it
/// is `item_not_found` and the host stops asking for it. The daily limit and
/// every other error status keep the classification they always had.
fn download_status_failure(
    answer: AnswerSummary<'_>,
    body: &[u8],
    retry_after_seconds: Option<i64>,
) -> Result<(), Failure> {
    let status = answer.status;
    if is_download_rate_limited(status, body) {
        return Err(download_failure(status, retry_after_seconds));
    }
    if matches!(status, 404 | 410) {
        return Err(Failure::new(
            FailureKind::Provider,
            format!("Subdl download returned {}", answer.describe()),
        )
        .with_code(codes::ITEM_NOT_FOUND));
    }
    map_http_status_details("Subdl download", answer, retry_after_seconds)
}

/// A file the host did not hand over, by the host's own cause.
fn not_held(error: impl Into<scryer_plugin_pdk::Error>) -> Failure {
    let error = error.into();
    let code = scryer_plugin_pdk::error::plugin_error_from(&error).code;
    // Only a failure that can pass is worth another address or attempt.
    let kind = match code {
        PluginErrorCode::UpstreamUnavailable | PluginErrorCode::Temporary => {
            FailureKind::Unreachable
        }
        _ => FailureKind::Unsupported,
    };
    Failure::new(kind, format!("Subdl download request failed: {error}")).with_code(code)
}

fn transport_failure(label: &str, error: &scryer_plugin_pdk::Error) -> Failure {
    let failure = Failure::new(FailureKind::Unreachable, format!("{label}: {error}"));
    if scryer_plugin_pdk::error::plugin_error_from(error).code
        == PluginErrorCode::from(codes::TLS_ERROR)
    {
        failure.with_code(codes::TLS_ERROR)
    } else {
        failure
    }
}

fn map_http_status(label: &str, response: &HttpResponse) -> Result<(), Failure> {
    // Only a refused answer is described.
    if response.status_code() == 200 {
        return Ok(());
    }
    map_http_status_details(
        label,
        AnswerSummary::new(
            response.status_code(),
            content_type(response.headers()),
            response.body_len(),
        ),
        retry_after_seconds(response),
    )
}

fn map_http_status_details(
    label: &str,
    answer: AnswerSummary<'_>,
    retry_after_seconds: Option<i64>,
) -> Result<(), Failure> {
    match answer.status {
        200 => Ok(()),
        403 => Err(Failure::new(
            FailureKind::AuthFailed,
            format!("{label} authentication failed: {}", answer.describe()),
        )
        .with_code(codes::INVALID_API_KEY)),
        429 => {
            let message = match retry_after_seconds {
                Some(seconds) if seconds > 0 => {
                    format!("{label} rate limited — retry after {seconds}s")
                }
                _ => format!("{label} rate limited — try again later"),
            };
            Err(Failure::new(FailureKind::RateLimited, message)
                .with_retry_after(retry_after_seconds))
        }
        status if status >= 500 => Err(Failure::new(
            FailureKind::Unsupported,
            format!("{label} returned {}", answer.describe()),
        )
        .with_code(PluginErrorCode::UpstreamUnavailable)),
        _ => Err(Failure::new(
            FailureKind::Unsupported,
            format!("{label} returned {}", answer.describe()),
        )),
    }
}

impl Failure {
    fn is_retryable(&self) -> bool {
        matches!(
            self.kind,
            FailureKind::RateLimited | FailureKind::Unreachable
        )
    }
}

fn retry_request<T, F>(mut f: F, amount: usize, retry_timeout_secs: u64) -> Result<T, Failure>
where
    F: FnMut() -> Result<T, Failure>,
{
    let mut last_error = None;
    for attempt in 0..amount {
        match f() {
            Ok(value) => return Ok(value),
            Err(error) => {
                if !error.is_retryable() || attempt + 1 >= amount {
                    return Err(error);
                }
                last_error = Some(error);
                std::thread::sleep(Duration::from_secs(retry_timeout_secs));
            }
        }
    }

    Err(last_error
        .unwrap_or_else(|| Failure::new(FailureKind::Unsupported, "Subdl request failed")))
}

fn validation_error_response(failure: &Failure) -> SubtitlePluginValidateConfigResponse {
    let status = match failure.kind {
        FailureKind::InvalidConfig => SubtitleValidateConfigStatus::InvalidConfig,
        FailureKind::AuthFailed => SubtitleValidateConfigStatus::AuthFailed,
        FailureKind::RateLimited => SubtitleValidateConfigStatus::RateLimited,
        FailureKind::Unreachable => SubtitleValidateConfigStatus::Unreachable,
        FailureKind::Unsupported | FailureKind::Provider => {
            SubtitleValidateConfigStatus::Unsupported
        }
    };
    SubtitlePluginValidateConfigResponse {
        status,
        message: Some(failure.public_message()),
        retry_after_seconds: failure.retry_after_seconds,
    }
}

fn config_required_string(key: &str) -> Result<String, Failure> {
    match config::get(key) {
        Ok(Some(value)) => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                Err(Failure::new(
                    FailureKind::InvalidConfig,
                    format!("missing required config value '{key}'"),
                ))
            } else {
                Ok(trimmed.to_string())
            }
        }
        Ok(None) => Err(Failure::new(
            FailureKind::InvalidConfig,
            format!("missing required config value '{key}'"),
        )),
        Err(error) => Err(Failure::new(
            FailureKind::InvalidConfig,
            format!("failed to read config value '{key}': {error}"),
        )),
    }
}

fn retry_after_seconds(response: &HttpResponse) -> Option<i64> {
    parse_retry_after(|name| response.headers().get(name).map(String::as_str))
}

fn parse_retry_after<'a>(header: impl Fn(&str) -> Option<&'a str>) -> Option<i64> {
    header("retry-after")
        .or_else(|| header("x-ratelimit-reset"))
        .and_then(|value| value.parse::<i64>().ok())
        .filter(|seconds| *seconds > 0 && *seconds <= MAX_RATE_LIMIT_WAIT_SECONDS)
}

fn is_download_rate_limited(status: u16, body: &[u8]) -> bool {
    status == 429 || (status == 500 && body.trim_ascii() == b"Download limit exceeded")
}

fn download_rate_limited_failure(retry_after_seconds: Option<i64>) -> Failure {
    Failure::new(
        FailureKind::RateLimited,
        "Subdl rate limited — daily download limit exceeded",
    )
    .with_retry_after(retry_after_seconds)
}

/// Subdl's answer once the daily download allowance is spent: HTTP 500 with
/// this literal body. A 429 is ordinary throttling.
fn download_failure(status: u16, retry_after_seconds: Option<i64>) -> Failure {
    let failure = download_rate_limited_failure(retry_after_seconds);
    if status == 429 {
        failure
    } else {
        failure.with_code(codes::QUOTA_EXCEEDED)
    }
}

/// Subdl answers a bad key in its JSON envelope (`{"status": false, "error":
/// "..."}`), so the text is the only signal.
fn names_api_key(error: &str) -> bool {
    let lowered = error.to_ascii_lowercase();
    lowered.contains("api key") || lowered.contains("api_key") || lowered.contains("apikey")
}

fn normalize_non_empty(value: &str) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn absolute_url(base: &str, path: &str) -> String {
    let trimmed = path.trim();
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_string()
    } else {
        format!(
            "{}/{}",
            base.trim_end_matches('/'),
            trimmed.trim_start_matches('/')
        )
    }
}

fn is_season_pack(item: &SubdlSubtitleItem, media_kind: SubtitleQueryMediaKind) -> bool {
    media_kind == SubtitleQueryMediaKind::Episode && item.episode_from != item.episode_end
}

fn unpack_file_matches_request(
    unpack: &SubdlUnpackFile,
    request: &SubtitlePluginSearchRequest,
) -> bool {
    request
        .season
        .is_none_or(|season| unpack.season.is_none_or(|value| value == season))
        && request
            .episode
            .is_none_or(|episode| unpack.episode.is_some_and(|value| value == episode))
}

fn episode_hint_for_item(
    request: &SubtitlePluginSearchRequest,
    item: &SubdlSubtitleItem,
) -> Option<i32> {
    if request.media_kind != SubtitleQueryMediaKind::Episode {
        return None;
    }
    let episode = request.episode?;
    if item.episode == Some(episode)
        || item
            .episode_from
            .zip(item.episode_end)
            .is_some_and(|(start, end)| start <= episode && episode <= end)
    {
        Some(episode)
    } else {
        None
    }
}

fn build_match_hints<'a>(
    request: &SubtitlePluginSearchRequest,
    context: &SearchContext,
    language: &str,
    season: Option<i32>,
    episode: Option<i32>,
    releases: impl IntoIterator<Item = &'a str>,
) -> Vec<SubtitleMatchHint> {
    let mut match_hints = vec![
        SubtitleMatchHint {
            kind: SubtitleMatchHintKind::Title,
            value: None,
        },
        SubtitleMatchHint {
            kind: SubtitleMatchHintKind::Language,
            value: Some(language.to_string()),
        },
    ];
    if context.imdb_hint {
        match_hints.push(SubtitleMatchHint {
            kind: SubtitleMatchHintKind::ImdbId,
            value: None,
        });
    }
    if context.series_imdb_hint {
        match_hints.push(SubtitleMatchHint {
            kind: SubtitleMatchHintKind::SeriesImdbId,
            value: None,
        });
    }
    if request.media_kind == SubtitleQueryMediaKind::Episode
        && request.season == season
        && request.episode == episode
    {
        match_hints.push(SubtitleMatchHint {
            kind: SubtitleMatchHintKind::SeasonEpisode,
            value: None,
        });
    }
    for external_id in &context.external_id_hints {
        match_hints.push(SubtitleMatchHint {
            kind: SubtitleMatchHintKind::ExternalId,
            value: Some(external_id.clone()),
        });
    }
    for release in releases {
        if let Some(release) = normalize_non_empty(release) {
            match_hints.push(SubtitleMatchHint {
                kind: SubtitleMatchHintKind::Release,
                value: Some(release),
            });
        }
    }
    match_hints
}

fn provider_file_id(
    download_url: String,
    filename: String,
    content_type: Option<String>,
    page_url: Option<String>,
) -> Option<String> {
    scryer_plugin_pdk::json::to_string(&SubdlDownloadRef {
        download_url,
        filename,
        content_type,
        page_url,
    })
    .ok()
}

fn unpacked_filename(unpack: &SubdlUnpackFile) -> Option<String> {
    let filename = normalize_non_empty(unpack.name.as_str())
        .or_else(|| filename_from_url(unpack.url.as_str()))
        .or_else(|| {
            unpack
                .format
                .as_deref()
                .and_then(normalize_non_empty)
                .map(|format| format!("subdl.{format}"))
        })?;
    Some(ensure_filename_extension(
        filename,
        unpack.format.as_deref(),
    ))
}

fn ensure_filename_extension(filename: String, format: Option<&str>) -> String {
    let Some(format) = format.and_then(normalize_non_empty) else {
        return filename;
    };
    if file_extension(filename.as_str()).is_some() {
        filename
    } else {
        format!("{filename}.{format}")
    }
}

fn content_disposition_filename(value: &str) -> Option<String> {
    for part in value.split(';').skip(1) {
        let trimmed = part.trim();
        if let Some(encoded) = trimmed.strip_prefix("filename*=") {
            let encoded = encoded.trim().trim_matches('"');
            let encoded = encoded
                .strip_prefix("UTF-8''")
                .or_else(|| encoded.strip_prefix("utf-8''"))
                .unwrap_or(encoded);
            if let Some(decoded) = percent_decode(encoded) {
                return normalize_non_empty(decoded.as_str());
            }
        }
        if let Some(raw) = trimmed.strip_prefix("filename=") {
            return normalize_non_empty(raw.trim().trim_matches('"'));
        }
    }
    None
}

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0usize;
    while index < bytes.len() {
        match bytes[index] {
            b'%' if index + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).ok()?;
                let value = u8::from_str_radix(hex, 16).ok()?;
                output.push(value);
                index += 3;
            }
            b'+' => {
                output.push(b' ');
                index += 1;
            }
            byte => {
                output.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8(output).ok()
}

fn infer_content_type_from_filename(filename: &str) -> Option<String> {
    let format = file_extension(filename)?.to_ascii_lowercase();
    let content_type = match format.as_str() {
        "srt" => "application/x-subrip",
        "ass" | "ssa" | "sub" | "idx" => "text/plain",
        "vtt" => "text/vtt",
        "zip" => "application/zip",
        "tar" => "application/x-tar",
        "7z" => "application/x-7z-compressed",
        "rar" => "application/vnd.rar",
        "gz" => "application/gzip",
        "zst" => "application/zstd",
        "xz" => "application/x-xz",
        _ => return None,
    };
    Some(content_type.to_string())
}

fn format_from_content_type(content_type: Option<&str>) -> Option<&'static str> {
    let lower = content_type?.to_ascii_lowercase();
    if lower.contains("zip") {
        Some("zip")
    } else if lower.contains("x-tar") || lower.contains("tar") {
        Some("tar")
    } else if lower.contains("7z") {
        Some("7z")
    } else if lower.contains("rar") {
        Some("rar")
    } else if lower.contains("gzip") || lower.contains("x-gzip") {
        Some("gz")
    } else if lower.contains("zstd") || lower.contains("zst") {
        Some("zst")
    } else if lower.contains("xz") || lower.contains("lzma") {
        Some("xz")
    } else if lower.contains("subrip") {
        Some("srt")
    } else if lower.contains("text/vtt") {
        Some("vtt")
    } else if lower.contains("text/plain") {
        Some("srt")
    } else {
        None
    }
}

fn is_hi(item: &SubdlSubtitleItem) -> bool {
    let comment = item.comment.to_ascii_lowercase();
    for tag in [
        "hi remove",
        "non hi",
        "nonhi",
        "non-hi",
        "non-sdh",
        "non sdh",
        "nonsdh",
        "sdh remove",
    ] {
        if comment.contains(tag) {
            return false;
        }
    }

    if item.name.to_ascii_lowercase().contains("_hi_") {
        return true;
    }

    for tag in ["_hi_", " hi ", ".hi.", "hi ", " hi", "sdh", "𝓢𝓓𝓗"] {
        if comment.contains(tag) {
            return true;
        }
    }

    let lowered_releases = item
        .releases
        .iter()
        .map(|release| release.to_ascii_lowercase())
        .collect::<Vec<_>>();
    for tag in ["_hi_", " hi ", ".hi.", "hi ", " hi", "sdh", "𝓢𝓓𝓗"] {
        if lowered_releases.iter().any(|release| release == tag) {
            return true;
        }
    }

    false
}

fn is_forced(item: &SubdlSubtitleItem) -> bool {
    let comment = item.comment.to_ascii_lowercase();
    ["forced", "foreign"]
        .iter()
        .any(|tag| comment.contains(tag))
}

fn looks_like_not_found(error: &str) -> bool {
    error.to_ascii_lowercase().contains("can't find")
}

fn subtitle_filename(item: &SubdlSubtitleItem) -> String {
    normalize_non_empty(&item.name)
        .or_else(|| filename_from_url(item.url.as_str()))
        .unwrap_or_else(|| "subdl.zip".to_string())
}

fn filename_from_url(url: &str) -> Option<String> {
    let trimmed = url.trim_end_matches('/');
    trimmed.rsplit('/').next().and_then(normalize_non_empty)
}

fn file_extension(filename: &str) -> Option<&str> {
    filename.rsplit_once('.').map(|(_, ext)| ext)
}

fn requested_language_matches(requested_languages: &[String], candidate_language: &str) -> bool {
    let Some(candidate_provider_code) = to_subdl_language(candidate_language) else {
        return false;
    };
    requested_languages
        .iter()
        .filter_map(|language| to_subdl_language(language))
        .any(|provider_code| provider_code.eq_ignore_ascii_case(&candidate_provider_code))
}

impl SearchContext {
    fn from_response_hint(
        request: &SubtitlePluginSearchRequest,
        result: Option<&SubdlResult>,
    ) -> Self {
        let imdb_hint = request.media_kind == SubtitleQueryMediaKind::Movie
            && request.imdb_id.is_some()
            && result
                .and_then(|result| result.imdb_id.as_ref())
                .is_none_or(|imdb| request.imdb_id.as_deref() == Some(imdb.as_str()));
        let series_imdb_hint = request.media_kind == SubtitleQueryMediaKind::Episode
            && request.series_imdb_id.is_some()
            && result
                .and_then(|result| result.imdb_id.as_ref())
                .is_none_or(|imdb| request.series_imdb_id.as_deref() == Some(imdb.as_str()));

        let mut external_id_hints = Vec::new();
        if let Some(tmdb_id) = result
            .and_then(|result| result.tmdb_id.as_ref())
            .and_then(tmdb_id_as_string)
            && request
                .external_ids
                .get("tmdb")
                .is_some_and(|values| values.iter().any(|value| value == &tmdb_id))
        {
            external_id_hints.push(format!("tmdb:{tmdb_id}"));
        }

        Self {
            imdb_hint,
            series_imdb_hint,
            external_id_hints,
        }
    }
}

fn tmdb_id_as_string(value: &serde_json::Value) -> Option<String> {
    match value {
        serde_json::Value::String(value) => normalize_non_empty(value),
        serde_json::Value::Number(value) => Some(value.to_string()),
        _ => None,
    }
}

impl SubdlSearchResponse {
    fn success_flag(&self) -> bool {
        self.success.or(self.status).unwrap_or(true)
    }
}

fn language_mappings() -> &'static [(&'static str, &'static str)] {
    &[
        ("AR", "ara"),
        ("DA", "dan"),
        ("NL", "nld"),
        ("EN", "eng"),
        ("FA", "fas"),
        ("FI", "fin"),
        ("FR", "fra"),
        ("ID", "ind"),
        ("IT", "ita"),
        ("NO", "nor"),
        ("RO", "ron"),
        ("ES", "spa"),
        ("SV", "swe"),
        ("VI", "vie"),
        ("SQ", "sqi"),
        ("AZ", "aze"),
        ("BE", "bel"),
        ("BN", "ben"),
        ("BS", "bos"),
        ("BG", "bul"),
        ("MY", "mya"),
        ("CA", "cat"),
        ("ZH", "zho"),
        ("HR", "hrv"),
        ("CS", "ces"),
        ("EO", "epo"),
        ("ET", "est"),
        ("KA", "kat"),
        ("DE", "deu"),
        ("EL", "ell"),
        ("KL", "kal"),
        ("HE", "heb"),
        ("HI", "hin"),
        ("HU", "hun"),
        ("IS", "isl"),
        ("JA", "jpn"),
        ("KO", "kor"),
        ("KU", "kur"),
        ("LV", "lav"),
        ("LT", "lit"),
        ("MK", "mkd"),
        ("MS", "msa"),
        ("ML", "mal"),
        ("PL", "pol"),
        ("PT", "por"),
        ("RU", "rus"),
        ("SR", "srp"),
        ("SI", "sin"),
        ("SK", "slk"),
        ("SL", "slv"),
        ("TL", "tgl"),
        ("TA", "tam"),
        ("TE", "tel"),
        ("TH", "tha"),
        ("TR", "tur"),
        ("UK", "ukr"),
        ("UR", "urd"),
        ("BR_PT", "pob"),
        ("ZH_BG", "zht"),
    ]
}

fn from_subdl_language(code: &str) -> Option<String> {
    let upper = code.trim().to_ascii_uppercase();
    language_mappings()
        .iter()
        .find_map(|(subdl_code, scryer_code)| {
            (*subdl_code == upper).then(|| (*scryer_code).to_string())
        })
}

fn to_subdl_language(code: &str) -> Option<String> {
    let upper = code.trim().replace('_', "-").to_ascii_uppercase();
    let normalized = match upper.as_str() {
        "ARA" | "AR" => Some("ara"),
        "DAN" | "DA" => Some("dan"),
        "NLD" | "NL" | "DUT" => Some("nld"),
        "ENG" | "EN" => Some("eng"),
        "FAS" | "FA" | "PER" => Some("fas"),
        "FIN" | "FI" => Some("fin"),
        "FRA" | "FR" | "FRE" => Some("fra"),
        "IND" | "ID" => Some("ind"),
        "ITA" | "IT" => Some("ita"),
        "NOR" | "NO" | "NB" | "NN" => Some("nor"),
        "RON" | "RO" | "RUM" => Some("ron"),
        "SPA" | "ES" => Some("spa"),
        "SWE" | "SV" => Some("swe"),
        "VIE" | "VI" => Some("vie"),
        "SQI" | "SQ" | "ALB" => Some("sqi"),
        "AZE" | "AZ" => Some("aze"),
        "BEL" | "BE" => Some("bel"),
        "BEN" | "BN" => Some("ben"),
        "BOS" | "BS" => Some("bos"),
        "BUL" | "BG" => Some("bul"),
        "MYA" | "MY" | "BUR" => Some("mya"),
        "CAT" | "CA" => Some("cat"),
        "ZHO" | "ZH" | "ZH-CN" => Some("zho"),
        "HRV" | "HR" => Some("hrv"),
        "CES" | "CS" | "CZE" => Some("ces"),
        "EPO" | "EO" => Some("epo"),
        "EST" | "ET" => Some("est"),
        "KAT" | "KA" | "GEO" => Some("kat"),
        "DEU" | "DE" | "GER" => Some("deu"),
        "ELL" | "EL" | "GRE" => Some("ell"),
        "KAL" | "KL" => Some("kal"),
        "HEB" | "HE" | "IW" => Some("heb"),
        "HIN" | "HI" => Some("hin"),
        "HUN" | "HU" => Some("hun"),
        "ISL" | "IS" | "ICE" => Some("isl"),
        "JPN" | "JA" | "JP" => Some("jpn"),
        "KOR" | "KO" => Some("kor"),
        "KUR" | "KU" => Some("kur"),
        "LAV" | "LV" => Some("lav"),
        "LIT" | "LT" => Some("lit"),
        "MKD" | "MK" | "MAC" => Some("mkd"),
        "MSA" | "MS" | "MAY" => Some("msa"),
        "MAL" | "ML" => Some("mal"),
        "POL" | "PL" => Some("pol"),
        "POR" | "PT" | "PT-PT" => Some("por"),
        "RUS" | "RU" => Some("rus"),
        "SRP" | "SR" | "SCC" => Some("srp"),
        "SIN" | "SI" => Some("sin"),
        "SLK" | "SK" | "SLO" => Some("slk"),
        "SLV" | "SL" => Some("slv"),
        "TGL" | "TL" => Some("tgl"),
        "TAM" | "TA" => Some("tam"),
        "TEL" | "TE" => Some("tel"),
        "THA" | "TH" => Some("tha"),
        "TUR" | "TR" => Some("tur"),
        "UKR" | "UK" => Some("ukr"),
        "URD" | "UR" => Some("urd"),
        "POB" | "PT-BR" | "PB" => Some("pob"),
        "ZHT" | "ZH-TW" | "CHT" | "BIG5" | "HANT" => Some("zht"),
        _ => None,
    };

    let normalized = normalized?;
    language_mappings()
        .iter()
        .find_map(|(subdl_code, scryer_code)| {
            (*scryer_code == normalized).then(|| (*subdl_code).to_string())
        })
}

fn encode_query(params: &[(&str, String)]) -> String {
    params
        .iter()
        .map(|(key, value)| format!("{key}={}", url_encode(value)))
        .collect::<Vec<_>>()
        .join("&")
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
            assert_eq!(not_held(cause).into_plugin_error().code, code, "{cause:?}");
        }
    }

    use std::collections::BTreeMap;

    fn movie_request() -> SubtitlePluginSearchRequest {
        let mut external_ids = BTreeMap::new();
        external_ids.insert("tmdb".to_string(), vec!["438631".to_string()]);
        SubtitlePluginSearchRequest {
            media_kind: SubtitleQueryMediaKind::Movie,
            community_entry: None,
            facet: Some("movie".to_string()),
            file_hash: None,
            imdb_id: Some("tt1160419".to_string()),
            series_imdb_id: None,
            title: "Dune".to_string(),
            title_aliases: vec![],
            title_candidates: vec![],
            year: Some(2021),
            season: None,
            episode: None,
            absolute_episode: None,
            external_ids,
            languages: vec!["eng".to_string(), "pob".to_string()],
            release_group: None,
            source: None,
            video_codec: None,
            audio_codec: None,
            resolution: None,
            hearing_impaired: None,
            include_ai_translated: false,
            include_machine_translated: false,
        }
    }

    fn movie_request_without_imdb() -> SubtitlePluginSearchRequest {
        let mut request = movie_request();
        request.imdb_id = None;
        request
    }

    fn episode_request() -> SubtitlePluginSearchRequest {
        SubtitlePluginSearchRequest {
            media_kind: SubtitleQueryMediaKind::Episode,
            community_entry: None,
            facet: Some("series".to_string()),
            file_hash: None,
            imdb_id: None,
            series_imdb_id: Some("tt0903747".to_string()),
            title: "Breaking Bad".to_string(),
            title_aliases: vec![],
            title_candidates: vec![],
            year: Some(2008),
            season: Some(1),
            episode: Some(1),
            absolute_episode: None,
            external_ids: BTreeMap::new(),
            languages: vec!["eng".to_string()],
            release_group: Some("NTb".to_string()),
            source: Some("Web".to_string()),
            video_codec: Some("x265".to_string()),
            audio_codec: None,
            resolution: Some("720p".to_string()),
            hearing_impaired: Some(false),
            include_ai_translated: false,
            include_machine_translated: false,
        }
    }

    fn pack_item() -> SubdlSubtitleItem {
        SubdlSubtitleItem {
            language: "EN".to_string(),
            comment: "Forced SDH".to_string(),
            hi: false,
            url: "/subtitle/3197651-3213944.zip".to_string(),
            subtitle_page: Some("/s/info/pack".to_string()),
            name: "Season.Pack.zip".to_string(),
            releases: vec!["Season Pack".to_string()],
            author: Some("pack-uploader".to_string()),
            season: Some(1),
            episode: Some(1),
            episode_from: Some(1),
            episode_end: Some(10),
            unpack_files: vec![],
        }
    }

    fn answer(status: u16, body: &str) -> AnswerSummary<'static> {
        AnswerSummary::new(status, Some("text/html"), body.len())
    }

    #[test]
    fn descriptor_declares_expected_config_and_capabilities() {
        let descriptor = descriptor();
        let ProviderDescriptor::Subtitle(subtitle) = &descriptor.provider else {
            panic!("subtitle descriptor");
        };
        assert_eq!(descriptor.id, "subdl");
        assert_eq!(subtitle.provider_type, "subdl");
        assert_eq!(subtitle.config_fields.len(), 1);
        let field = &subtitle.config_fields[0];
        assert_eq!(field.key, "api_key");
        assert_eq!(field.field_type, ConfigFieldType::Password);
        assert!(field.required);
        assert_eq!(
            subtitle.capabilities.supported_media_kinds,
            vec![
                SubtitleQueryMediaKind::Movie,
                SubtitleQueryMediaKind::Episode
            ]
        );
        assert_eq!(
            subtitle.capabilities.recommended_facets,
            vec!["movie".to_string(), "series".to_string()]
        );
        assert!(subtitle.capabilities.supports_hearing_impaired);
        assert!(subtitle.capabilities.supports_forced);
        assert!(!subtitle.capabilities.supports_hash_lookup);
    }

    #[test]
    fn build_movie_query_uses_imdb_and_tmdb_fallback_inputs() {
        let request = movie_request();
        let query = build_query(&request).expect("query");
        assert_eq!(query.imdb_id.as_deref(), Some("tt1160419"));
        assert_eq!(query.tmdb_id.as_deref(), Some("438631"));
        assert_eq!(query.year, Some(2021));
        assert_eq!(query.movie_title, None);
        assert_eq!(query.languages, vec!["BR_PT".to_string(), "EN".to_string()]);
    }

    #[test]
    fn build_episode_query_uses_series_imdb_and_episode_numbers() {
        let request = episode_request();
        let query = build_query(&request).expect("query");
        assert_eq!(query.imdb_id.as_deref(), Some("tt0903747"));
        assert_eq!(query.season, Some(1));
        assert_eq!(query.episode, Some(1));
        assert_eq!(query.year, Some(2008));
        assert_eq!(query.media_kind, SubtitleQueryMediaKind::Episode);
    }

    #[test]
    fn movie_search_url_includes_expected_provider_flags() {
        let config = SubdlConfig {
            api_key: "token".to_string(),
        };
        let url = search_url(
            &config,
            &SubdlQuery {
                movie_title: Some("Dune".to_string()),
                imdb_id: None,
                tmdb_id: None,
                year: Some(2021),
                languages: vec!["EN".to_string()],
                media_kind: SubtitleQueryMediaKind::Movie,
                season: None,
                episode: None,
            },
        );
        assert!(url.contains("api_key=token"));
        assert!(url.contains("film_name=Dune"));
        assert!(url.contains("languages=EN"));
        assert!(url.contains("type=movie"));
        assert!(url.contains("year=2021"));
        assert!(url.contains("comment=1"));
        assert!(url.contains("releases=1"));
        assert!(url.contains("hi=1"));
        assert!(url.contains("bazarr=1"));
    }

    #[test]
    fn episode_search_url_requests_pack_expansion() {
        let config = SubdlConfig {
            api_key: "token".to_string(),
        };
        let query = build_query(&episode_request()).expect("query");
        let url = search_url(&config, &query);

        assert!(url.contains("type=tv"));
        assert!(url.contains("season_number=1"));
        assert!(url.contains("episode_number=1"));
        assert!(url.contains("full_season=1"));
        assert!(url.contains("unpack=1"));
        assert!(url.contains("hi=1"));
    }

    #[test]
    fn language_round_trip_matches_provider_converter() {
        assert_eq!(to_subdl_language("eng").as_deref(), Some("EN"));
        assert_eq!(to_subdl_language("pob").as_deref(), Some("BR_PT"));
        assert_eq!(to_subdl_language("zht").as_deref(), Some("ZH_BG"));
        assert_eq!(from_subdl_language("EN").as_deref(), Some("eng"));
        assert_eq!(from_subdl_language("BR_PT").as_deref(), Some("pob"));
        assert_eq!(from_subdl_language("ZH_BG").as_deref(), Some("zht"));
    }

    #[test]
    fn season_pack_detection_matches_provider_shape() {
        let item = pack_item();
        assert!(is_season_pack(&item, SubtitleQueryMediaKind::Episode));
        assert!(!is_season_pack(&item, SubtitleQueryMediaKind::Movie));
    }

    #[test]
    fn hi_detection_matches_provider_heuristics() {
        let mut item = SubdlSubtitleItem {
            language: "EN".to_string(),
            comment: "English SDH release".to_string(),
            hi: false,
            url: "/subtitle/file.zip".to_string(),
            subtitle_page: None,
            name: "show.zip".to_string(),
            releases: vec!["WEB".to_string()],
            author: None,
            season: Some(1),
            episode: Some(1),
            episode_from: Some(1),
            episode_end: Some(1),
            unpack_files: vec![],
        };
        assert!(is_hi(&item));
        item.comment = "non hi cleaned".to_string();
        assert!(!is_hi(&item));
        item.comment.clear();
        item.name = "show_HI_release.zip".to_string();
        assert!(is_hi(&item));
    }

    #[test]
    fn forced_detection_matches_provider_heuristics() {
        let item = SubdlSubtitleItem {
            language: "EN".to_string(),
            comment: "Forced foreign parts only".to_string(),
            hi: false,
            url: "/subtitle/file.zip".to_string(),
            subtitle_page: None,
            name: "show.zip".to_string(),
            releases: vec![],
            author: None,
            season: Some(1),
            episode: Some(1),
            episode_from: Some(1),
            episode_end: Some(1),
            unpack_files: vec![],
        };
        assert!(is_forced(&item));
    }

    #[test]
    fn movie_search_results_keep_requested_languages_only() {
        let mut request = movie_request();
        request.languages = vec!["eng".to_string()];
        let response = SubdlSearchResponse {
            status: Some(true),
            success: None,
            error: None,
            results: vec![],
            subtitles: vec![
                SubdlSubtitleItem {
                    language: "EN".to_string(),
                    comment: String::new(),
                    hi: false,
                    url: "/subtitle/en.zip".to_string(),
                    subtitle_page: None,
                    name: "movie.en.zip".to_string(),
                    releases: vec!["English".to_string()],
                    author: None,
                    season: None,
                    episode: None,
                    episode_from: None,
                    episode_end: None,
                    unpack_files: vec![],
                },
                SubdlSubtitleItem {
                    language: "FR".to_string(),
                    comment: String::new(),
                    hi: false,
                    url: "/subtitle/fr.zip".to_string(),
                    subtitle_page: None,
                    name: "movie.fr.zip".to_string(),
                    releases: vec!["French".to_string()],
                    author: None,
                    season: None,
                    episode: None,
                    episode_from: None,
                    episode_end: None,
                    unpack_files: vec![],
                },
            ],
        };

        let candidates = response_to_candidates(
            &request,
            &response,
            &SearchContext::from_response_hint(&request, None),
        );
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].language, "eng");
    }

    #[test]
    fn movie_candidate_mapping_flattens_release_names_and_preserves_metadata() {
        let request = movie_request();
        let response = SubdlSearchResponse {
            status: Some(true),
            success: None,
            error: None,
            results: vec![SubdlResult {
                imdb_id: Some("tt1160419".to_string()),
                tmdb_id: Some(serde_json::Value::String("438631".to_string())),
            }],
            subtitles: vec![SubdlSubtitleItem {
                language: "EN".to_string(),
                comment: "Forced SDH".to_string(),
                hi: false,
                url: "/subtitle/2808552-2770424.zip".to_string(),
                subtitle_page: Some("/s/info/ebC6BrLCOC".to_string()),
                name: "dune-2021-2770424.zip".to_string(),
                releases: vec!["Dune Part 1 WebDl".to_string()],
                author: Some("makoto77".to_string()),
                season: Some(0),
                episode: None,
                episode_from: Some(0),
                episode_end: Some(0),
                unpack_files: vec![],
            }],
        };
        let context = SearchContext::from_response_hint(&request, response.results.first());
        let candidate = response_to_candidates(&request, &response, &context)
            .into_iter()
            .next()
            .expect("candidate");
        assert_eq!(candidate.language, "eng");
        assert_eq!(candidate.release_info.as_deref(), Some("Dune Part 1 WebDl"));
        assert_eq!(candidate.uploader.as_deref(), Some("makoto77"));
        assert!(candidate.forced);
        assert!(candidate.hearing_impaired);
        let download_ref: SubdlDownloadRef =
            serde_json::from_str(&candidate.provider_file_id).expect("download ref");
        assert_eq!(
            download_ref.download_url,
            "https://dl.subdl.com/subtitle/2808552-2770424.zip"
        );
        assert_eq!(download_ref.filename, "dune-2021-2770424.zip");
        assert_eq!(
            download_ref.content_type.as_deref(),
            Some("application/zip")
        );
    }

    #[test]
    fn tmdb_fallback_triggers_without_imdb_id_when_tmdb_is_available() {
        let query = build_query(&movie_request_without_imdb()).expect("query");
        let response = SubdlSearchResponse {
            status: Some(false),
            success: None,
            error: Some("can't find".to_string()),
            results: vec![],
            subtitles: vec![],
        };

        assert!(should_try_tmdb_fallback(&query, &response));
    }

    #[test]
    fn season_pack_candidates_expand_to_direct_episode_files() {
        let request = episode_request();
        let mut item = pack_item();
        item.unpack_files = vec![
            SubdlUnpackFile {
                name: "Episode.One.srt".to_string(),
                release_name: Some("Episode One".to_string()),
                season: Some(1),
                episode: Some(1),
                language: "EN".to_string(),
                hi: false,
                format: Some("srt".to_string()),
                url: "/subtitle/3197651/file123".to_string(),
            },
            SubdlUnpackFile {
                name: "Episode.Two.srt".to_string(),
                release_name: Some("Episode Two".to_string()),
                season: Some(1),
                episode: Some(2),
                language: "EN".to_string(),
                hi: false,
                format: Some("srt".to_string()),
                url: "/subtitle/3197651/file456".to_string(),
            },
        ];

        let candidates = subtitle_item_to_candidates(
            &request,
            &item,
            &SearchContext::from_response_hint(&request, None),
        );
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].release_info.as_deref(), Some("Episode One"));
        let download_ref: SubdlDownloadRef =
            serde_json::from_str(&candidates[0].provider_file_id).expect("download ref");
        assert_eq!(
            download_ref.download_url,
            "https://dl.subdl.com/subtitle/3197651/file123"
        );
        assert_eq!(download_ref.filename, "Episode.One.srt");
        assert_eq!(
            download_ref.content_type.as_deref(),
            Some("application/x-subrip")
        );
    }

    #[test]
    fn season_pack_candidates_fall_back_to_archive_download_when_needed() {
        let request = episode_request();
        let mut item = pack_item();
        item.unpack_files = vec![SubdlUnpackFile {
            name: "Episode.Two.srt".to_string(),
            release_name: Some("Episode Two".to_string()),
            season: Some(1),
            episode: Some(2),
            language: "EN".to_string(),
            hi: false,
            format: Some("srt".to_string()),
            url: "/subtitle/3197651/file456".to_string(),
        }];

        let candidates = subtitle_item_to_candidates(
            &request,
            &item,
            &SearchContext::from_response_hint(&request, None),
        );
        assert_eq!(candidates.len(), 1);
        let download_ref: SubdlDownloadRef =
            serde_json::from_str(&candidates[0].provider_file_id).expect("download ref");
        assert_eq!(
            download_ref.download_url,
            "https://dl.subdl.com/subtitle/3197651-3213944.zip"
        );
        assert_eq!(download_ref.filename, "Season.Pack.zip");
    }

    #[test]
    fn adapted_download_case_preserves_zip_artifact_for_host_normalization() {
        let reference = SubdlDownloadRef {
            download_url: "https://dl.subdl.com/subtitle/2808552-2770424.zip".to_string(),
            filename: "dune-2021-2770424.zip".to_string(),
            content_type: Some("application/zip".to_string()),
            page_url: Some("https://subdl.com/s/info/ebC6BrLCOC".to_string()),
        };
        let response = download_response_from_artifact(
            &reference,
            DownloadArtifact {
                content_type: None,
                filename: None,
            },
        );

        assert_eq!(response.format, "zip");
        assert_eq!(response.filename.as_deref(), Some("dune-2021-2770424.zip"));
        assert_eq!(response.content_type.as_deref(), Some("application/zip"));
    }

    #[test]
    fn unpacked_download_preserves_raw_subtitle_metadata() {
        let reference = SubdlDownloadRef {
            download_url: "https://dl.subdl.com/subtitle/3197651/file123".to_string(),
            filename: "Episode.One.srt".to_string(),
            content_type: None,
            page_url: None,
        };
        let response = download_response_from_artifact(
            &reference,
            DownloadArtifact {
                content_type: None,
                filename: None,
            },
        );

        assert_eq!(response.format, "srt");
        assert_eq!(response.filename.as_deref(), Some("Episode.One.srt"));
        assert_eq!(
            response.content_type.as_deref(),
            Some("application/x-subrip")
        );
    }

    #[test]
    fn download_limit_and_auth_errors_map_cleanly() {
        let auth = map_http_status_details("Subdl download", answer(403, "forbidden"), None)
            .expect_err("auth error");
        assert_eq!(auth.kind, FailureKind::AuthFailed);

        let rate = http_download_failure_for_test(500, "Download limit exceeded", None);
        assert_eq!(rate.kind, FailureKind::RateLimited);

        let throttled = http_download_failure_for_test(429, "Too many requests", Some(30));
        assert_eq!(throttled.kind, FailureKind::RateLimited);
        assert_eq!(throttled.retry_after_seconds, Some(30));
    }

    #[test]
    fn a_rejected_api_key_reports_invalid_api_key_without_subdls_text() {
        let failure =
            map_http_status_details("Subdl search", answer(403, "fixture upstream text"), None)
                .expect_err("auth error")
                .into_plugin_error();
        assert_eq!(
            failure.code,
            PluginErrorCode::from(scryer_plugin_pdk::codes::INVALID_API_KEY)
        );
        assert!(!failure.public_message.contains("fixture upstream text"));
        assert!(
            !failure
                .debug_message
                .as_deref()
                .unwrap()
                .contains("fixture upstream text")
        );
        assert!(names_api_key("Invalid API key"));
        assert!(!names_api_key("can't find movie"));
    }

    #[test]
    fn the_daily_download_limit_is_a_quota_and_429_is_a_rate_limit() {
        let quota = http_download_failure_for_test(500, "Download limit exceeded", None)
            .into_plugin_error();
        assert_eq!(
            quota.code,
            PluginErrorCode::from(scryer_plugin_pdk::codes::QUOTA_EXCEEDED)
        );
        let throttled =
            http_download_failure_for_test(429, "Too many requests", Some(30)).into_plugin_error();
        assert_eq!(throttled.code, PluginErrorCode::RateLimited);
        assert_eq!(throttled.retry_after_seconds, Some(30));
        assert_eq!(
            map_http_status_details("Subdl search", answer(502, "bad gateway"), None)
                .expect_err("server error")
                .into_plugin_error()
                .code,
            PluginErrorCode::UpstreamUnavailable
        );
    }

    #[test]
    fn validation_error_response_preserves_retry_after() {
        let failure =
            Failure::new(FailureKind::RateLimited, "too many requests").with_retry_after(Some(12));
        let response = validation_error_response(&failure);
        assert_eq!(response.status, SubtitleValidateConfigStatus::RateLimited);
        assert_eq!(response.retry_after_seconds, Some(12));
    }

    fn http_download_failure_for_test(
        status: u16,
        body_text: &str,
        retry_after_seconds: Option<i64>,
    ) -> Failure {
        download_status_failure(
            answer(status, body_text),
            body_text.as_bytes(),
            retry_after_seconds,
        )
        .expect_err("failure")
    }

    #[test]
    fn a_download_subdl_no_longer_has_is_item_not_found() {
        for status in [404, 410] {
            let error = http_download_failure_for_test(status, "fixture upstream text", None)
                .into_plugin_error();
            assert_eq!(
                error.code,
                PluginErrorCode::from(scryer_plugin_pdk::codes::ITEM_NOT_FOUND)
            );
            assert!(!error.public_message.contains("fixture upstream text"));
            let debug = error.debug_message.as_deref().unwrap();
            assert!(debug.contains(&format!("HTTP {status}")));
            assert!(!debug.contains("fixture upstream text"), "{debug}");
        }
    }

    #[test]
    fn other_download_failures_are_not_item_not_found() {
        for status in [401, 403, 429, 500, 503] {
            let error = http_download_failure_for_test(status, "busy", None).into_plugin_error();
            assert_ne!(
                error.code,
                PluginErrorCode::from(scryer_plugin_pdk::codes::ITEM_NOT_FOUND),
                "HTTP {status}"
            );
        }
        assert_eq!(
            http_download_failure_for_test(500, "busy", None)
                .into_plugin_error()
                .code,
            PluginErrorCode::UpstreamUnavailable
        );
        assert!(download_status_failure(answer(200, ""), b"", None).is_ok());
    }
}
