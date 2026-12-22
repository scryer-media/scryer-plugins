//! SubSource subtitles, as a WASI Preview 2 component.
//!
//! SubSource's API needs a personal API key, sent in the `X-API-Key` header.
//! The plugin implements `scryer:subtitle/subtitle-provider@1.2.0` and uses
//! three endpoints under `https://api.subsource.net/api/v1/`:
//!
//! * `GET movies/search` finds SubSource's id for a movie, or for one season
//!   of a series, by IMDb id (`searchType=imdb`) or by name
//!   (`searchType=text`);
//! * `GET subtitles` lists the subtitles for that id in the wanted
//!   languages, narrowed to an episode, a page of up to 100 at a time;
//! * `GET subtitles/{id}/download` returns the subtitle as a zip or rar
//!   archive, which goes to Scryer unopened.
//!
//! SubSource enforces per-minute, hourly and daily windows per key and reports
//! the window in effect on every response through `X-RateLimit-Remaining` and
//! `X-RateLimit-Reset` (an ISO 8601 instant). The plugin keeps a start-rate
//! gate, waits out an exhausted window when it resets within a minute, and
//! otherwise reports the limit to Scryer with the delay SubSource gave.
//!
//! Every failure reaches Scryer as a typed [`PluginError`], decided from HTTP
//! status codes and parsed fields, never from response text.

use std::borrow::Cow;
use std::collections::BTreeSet;

use scryer_plugin_pdk::held::{self, HeldBody, HeldResponse};
use scryer_plugin_pdk::json::JsonError;
use scryer_plugin_pdk::json::describe_body;
use scryer_plugin_pdk::json::loose::Loose;
use scryer_plugin_pdk::json::shape::ObjectOr;
use scryer_plugin_pdk::sdk::command::{PluginSubtitleCommand, PluginSubtitleCommandResult};
use scryer_plugin_pdk::{HttpRequest, HttpResponse, codes, config, http, plugin_error, runtime};
use scryer_plugin_sdk::current_sdk_constraint;
use scryer_plugin_sdk::{
    ConfigFieldDef, ConfigFieldType, ConfigFieldValueSource, PluginDescriptor, PluginError,
    PluginErrorCode, PluginResult, ProviderDescriptor, SDK_VERSION, SubtitleCapabilities,
    SubtitleDescriptor, SubtitleMatchHint, SubtitleMatchHintKind, SubtitlePluginCandidate,
    SubtitlePluginDownloadRequest, SubtitlePluginDownloadResponse, SubtitlePluginSearchRequest,
    SubtitlePluginSearchResponse, SubtitlePluginValidateConfigResponse, SubtitleProviderMode,
    SubtitleQueryMediaKind, SubtitleValidateConfigStatus,
};
use serde::Deserialize;

wit_bindgen::generate!({
    world: "scryer:subtitle/subtitle-provider@1.2.0",
    path: [
        "../../pdk/scryer-plugin-pdk/wit/host-v1.0.0",
        "../../pdk/scryer-plugin-pdk/wit/runtime-v1.0.0",
        "../../pdk/scryer-plugin-pdk/wit/payload-v1.0.0",
        "../../pdk/scryer-plugin-pdk/wit/subtitle-v1.2.0",
    ],
    generate_all,
});

scryer_plugin_pdk::scryer_subtitle_v1_2_component_main!(
    descriptor = descriptor,
    handler = handle_subtitle_command,
);

const PROVIDER_TYPE: &str = "subsource";
const API_HOST: &str = "api.subsource.net";
const API_BASE: &str = "https://api.subsource.net/api/v1";
const API_KEY_FIELD: &str = "api_key";
/// Enough of a file for [`archive_format`] to recognise an archive.
const SIGNATURE_BYTES: usize = 8;
/// The most of a refusal that is read for its retry delay.
const MAX_REFUSAL_BYTES: usize = 64 * 1024;
const USER_AGENT: &str = concat!("Scryer-SubSource/", env!("CARGO_PKG_VERSION"));

/// The title the validation probe searches for.
const PROBE_TITLE: &str = "inception";

/// A floor between request starts, below any per-minute window SubSource
/// has published in its rate-limit headers.
const REQUEST_START_INTERVAL_MS: u64 = 1_000;
const REQUEST_GATE_KEY: &str = "subsource.request-start";
const COOLDOWN_KEY: &str = "subsource.cooldown";
/// A refusal that resets within this many seconds is the per-minute window:
/// the plugin waits it out once. A longer one is an hourly or daily quota.
const MAX_INLINE_WAIT_SECONDS: i64 = 60;
/// The cooldown after a `429` that states no delay.
const DEFAULT_RATE_LIMIT_SECONDS: i64 = 60;
const MAX_RATE_LIMIT_SECONDS: i64 = 86_400;

/// SubSource's page size ceiling.
const PAGE_SIZE: u32 = 100;
/// Pages read for one search at most. SubSource's own `pagination.pages`
/// decides; only a broken or hostile answer reaches this.
const MAX_PAGES: u32 = 50;
const MAX_REFERENCE_CHARS: usize = 20;

async fn handle_subtitle_command(command: PluginSubtitleCommand) -> PluginSubtitleCommandResult {
    match command {
        PluginSubtitleCommand::ValidateConfig(_) => {
            PluginSubtitleCommandResult::ValidateConfig(PluginResult::Ok(validate_config().await))
        }
        PluginSubtitleCommand::Search(request) => {
            PluginSubtitleCommandResult::Search(match search(&request).await {
                Ok(results) => PluginResult::Ok(SubtitlePluginSearchResponse { results }),
                Err(failure) => PluginResult::Err(failure.into_plugin_error()),
            })
        }
        PluginSubtitleCommand::Download(request) => {
            PluginSubtitleCommandResult::Download(match download(&request).await {
                Ok(response) => PluginResult::Ok(response),
                Err(failure) => PluginResult::Err(failure.into_plugin_error()),
            })
        }
        PluginSubtitleCommand::Generate(_) => {
            PluginSubtitleCommandResult::Generate(PluginResult::Err(
                plugin_error(
                    PluginErrorCode::Unsupported,
                    "SubSource is a catalog subtitle provider and cannot generate subtitles",
                )
                .debug("SubtitleProviderMode::Catalog advertises no generate capability")
                .build(),
            ))
        }
        PluginSubtitleCommand::Sync(_) => PluginSubtitleCommandResult::Sync(PluginResult::Err(
            plugin_error(
                PluginErrorCode::Unsupported,
                "SubSource cannot align subtitles",
            )
            .debug("SubtitleCapabilities::sync is None for this provider")
            .build(),
        )),
        PluginSubtitleCommand::Cleanup(_) => {
            PluginSubtitleCommandResult::Cleanup(PluginResult::Err(
                plugin_error(
                    PluginErrorCode::Unsupported,
                    "SubSource cannot repair subtitles",
                )
                .debug("SubtitleCapabilities::supports_text_cleanup is false for this provider")
                .build(),
            ))
        }
    }
}

fn descriptor() -> PluginDescriptor {
    PluginDescriptor {
        id: PROVIDER_TYPE.to_string(),
        name: "SubSource".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        sdk_version: SDK_VERSION.to_string(),
        sdk_constraint: current_sdk_constraint(),
        socket_permissions: vec![],
        settings: vec![],
        provider: ProviderDescriptor::Subtitle(SubtitleDescriptor {
            provider_type: PROVIDER_TYPE.to_string(),
            provider_aliases: vec![],
            config_fields: vec![ConfigFieldDef {
                key: API_KEY_FIELD.to_string(),
                label: "SubSource API Key".to_string(),
                field_type: ConfigFieldType::Password,
                required: true,
                default_value: None,
                value_source: ConfigFieldValueSource::User,
                role: None,
                host_binding: None,
                options: vec![],
                help_text: Some("API key from your SubSource account.".to_string()),
                ..Default::default()
            }],
            default_base_url: Some(API_BASE.to_string()),
            allowed_hosts: vec![API_HOST.to_string()],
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

// ---------------------------------------------------------------------------
// Failures
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
enum Failure {
    /// No API key is configured.
    MissingApiKey,
    Transport {
        tls: bool,
        detail: String,
    },
    /// The host did not hand the file over, for a reason other than an
    /// unreachable service.
    NotFetched {
        code: PluginErrorCode,
        detail: String,
    },
    /// `401`: the key is missing or wrong.
    Unauthorized,
    /// `403`: the key may not use this resource.
    Forbidden,
    /// A `429` or exhausted window that resets within a minute.
    RateLimited {
        retry_after_seconds: i64,
    },
    /// A `429` for an hourly or daily quota.
    QuotaExceeded {
        retry_after_seconds: i64,
    },
    /// The plugin's own pacing cannot start a request before the deadline.
    Deferred {
        retry_after_seconds: i64,
    },
    /// `404` or `410` for a download.
    NotFound {
        detail: String,
    },
    Upstream {
        status: u16,
        detail: String,
    },
    UnexpectedStatus {
        status: u16,
        detail: String,
    },
    /// A `200` whose body says `"success": false`.
    Unsuccessful {
        detail: String,
    },
    InvalidResponse {
        detail: String,
    },
    InvalidReference,
}

impl Failure {
    fn into_plugin_error(self) -> PluginError {
        match self {
            Self::MissingApiKey => plugin_error(
                PluginErrorCode::InvalidConfig,
                "A SubSource API key is required.",
            )
            .build(),
            Self::Transport { tls: true, detail } => plugin_error(
                codes::TLS_ERROR,
                "A secure connection to SubSource could not be established.",
            )
            .debug(detail)
            .build(),
            Self::Transport { tls: false, detail } => plugin_error(
                PluginErrorCode::UpstreamUnavailable,
                "SubSource could not be reached.",
            )
            .debug(detail)
            .build(),
            Self::NotFetched { code, detail } => {
                plugin_error(code, "The SubSource file could not be fetched.")
                    .debug(detail)
                    .build()
            }
            Self::Unauthorized => {
                plugin_error(codes::INVALID_API_KEY, "SubSource rejected the API key.").build()
            }
            Self::Forbidden => plugin_error(
                PluginErrorCode::AuthFailed,
                "SubSource refused access with this API key.",
            )
            .debug("SubSource answered HTTP 403")
            .build(),
            Self::RateLimited {
                retry_after_seconds,
            }
            | Self::Deferred {
                retry_after_seconds,
            } => plugin_error(
                PluginErrorCode::RateLimited,
                "SubSource is rate limiting requests.",
            )
            .retry_after_seconds(retry_after_seconds)
            .build(),
            Self::QuotaExceeded {
                retry_after_seconds,
            } => plugin_error(
                codes::QUOTA_EXCEEDED,
                "The SubSource request quota for this API key is used up.",
            )
            .retry_after_seconds(retry_after_seconds)
            .build(),
            Self::NotFound { detail } => plugin_error(
                codes::ITEM_NOT_FOUND,
                "The SubSource subtitle no longer exists.",
            )
            .debug(detail)
            .build(),
            Self::Upstream { status, detail } => plugin_error(
                PluginErrorCode::UpstreamUnavailable,
                "SubSource answered with a server error.",
            )
            .debug(format!("HTTP {status}: {detail}"))
            .build(),
            Self::UnexpectedStatus { status, detail } => plugin_error(
                PluginErrorCode::Temporary,
                "The SubSource request could not be completed.",
            )
            .debug(format!("HTTP {status}: {detail}"))
            .build(),
            Self::Unsuccessful { detail } => plugin_error(
                PluginErrorCode::Temporary,
                "SubSource could not complete the request.",
            )
            .debug(detail)
            .build(),
            Self::InvalidResponse { detail } => plugin_error(
                codes::INVALID_RESPONSE,
                "SubSource returned a response Scryer could not read.",
            )
            .debug(detail)
            .build(),
            Self::InvalidReference => plugin_error(
                codes::ITEM_NOT_FOUND,
                "The SubSource subtitle reference is not valid.",
            )
            .build(),
        }
    }

    fn validation_status(&self) -> SubtitleValidateConfigStatus {
        match self {
            Self::MissingApiKey => SubtitleValidateConfigStatus::InvalidConfig,
            Self::Unauthorized | Self::Forbidden => SubtitleValidateConfigStatus::AuthFailed,
            Self::RateLimited { .. } | Self::QuotaExceeded { .. } | Self::Deferred { .. } => {
                SubtitleValidateConfigStatus::RateLimited
            }
            Self::Transport { .. } | Self::NotFetched { .. } | Self::Upstream { .. } => {
                SubtitleValidateConfigStatus::Unreachable
            }
            Self::NotFound { .. }
            | Self::UnexpectedStatus { .. }
            | Self::Unsuccessful { .. }
            | Self::InvalidResponse { .. }
            | Self::InvalidReference => SubtitleValidateConfigStatus::Unsupported,
        }
    }

    fn retry_after_seconds(&self) -> Option<i64> {
        match self {
            Self::RateLimited {
                retry_after_seconds,
            }
            | Self::QuotaExceeded {
                retry_after_seconds,
            }
            | Self::Deferred {
                retry_after_seconds,
            } => Some(*retry_after_seconds),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// Validate
// ---------------------------------------------------------------------------

async fn validate_config() -> SubtitlePluginValidateConfigResponse {
    let outcome = match api_key() {
        Ok(key) => {
            let url = format!(
                "{API_BASE}/movies/search?{}",
                encode_query(&[("searchType", "text"), ("q", PROBE_TITLE)])
            );
            check_answer(&key, &url).await
        }
        Err(failure) => Err(failure),
    };
    match outcome {
        Ok(()) => SubtitlePluginValidateConfigResponse {
            status: SubtitleValidateConfigStatus::Valid,
            message: None,
            retry_after_seconds: None,
        },
        Err(failure) => {
            let status = failure.validation_status();
            let retry_after_seconds = failure.retry_after_seconds();
            SubtitlePluginValidateConfigResponse {
                status,
                message: Some(failure.into_plugin_error().public_message),
                retry_after_seconds,
            }
        }
    }
}

fn api_key() -> Result<String, Failure> {
    match config::get(API_KEY_FIELD) {
        Ok(Some(value)) if !value.trim().is_empty() => Ok(value.trim().to_string()),
        _ => Err(Failure::MissingApiKey),
    }
}

// ---------------------------------------------------------------------------
// Search
// ---------------------------------------------------------------------------

/// Whether SubSource itself calls an answer a success. Any value other than
/// `false` counts as one, whatever its JSON type.
#[derive(Debug, Deserialize)]
struct Verdict {
    #[serde(default, deserialize_with = "loose_flag")]
    success: Option<bool>,
}

fn loose_flag<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<bool>, D::Error> {
    Loose::deserialize(deserializer).map(|value| value.as_bool())
}

#[derive(Debug, Deserialize)]
struct Envelope<T> {
    #[serde(default, deserialize_with = "loose_flag")]
    success: Option<bool>,
    #[serde(default = "Vec::new")]
    data: Vec<T>,
    #[serde(default)]
    pagination: Option<Pagination>,
}

#[derive(Debug, Deserialize)]
struct Pagination {
    #[serde(default)]
    page: Option<u32>,
    #[serde(default)]
    pages: Option<u32>,
}

/// The page to read after `requested`, or `None` when the listing is done:
/// the page was empty, it was the last one SubSource reported, the answer
/// was for another page than the one asked for, or the cap is reached.
fn next_page(requested: u32, pagination: Option<&Pagination>, empty: bool) -> Option<u32> {
    if empty || requested >= MAX_PAGES {
        return None;
    }
    let answered = pagination.and_then(|pagination| pagination.page);
    if answered.is_some_and(|answered| answered != requested) {
        return None;
    }
    let pages = pagination
        .and_then(|pagination| pagination.pages)
        .unwrap_or(1);
    (requested < pages).then_some(requested + 1)
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TitleResult {
    movie_id: serde_json::Value,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    alternate_title: Option<String>,
    #[serde(default)]
    release_year: Option<serde_json::Value>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SubtitleItem {
    subtitle_id: serde_json::Value,
    #[serde(default)]
    language: Option<String>,
    #[serde(default)]
    release_info: Vec<String>,
    #[serde(default)]
    hearing_impaired: Option<bool>,
    #[serde(default)]
    foreign_parts: Option<bool>,
    #[serde(default)]
    uploader_id: Option<serde_json::Value>,
    #[serde(default)]
    contributors: Vec<Contributor>,
    #[serde(default)]
    downloads: Option<i64>,
}

#[derive(Clone, Debug, Deserialize)]
struct Contributor {
    #[serde(default)]
    id: Option<serde_json::Value>,
    #[serde(default)]
    displayname: Option<String>,
}

/// How SubSource's id was found, carried into each candidate's hints.
#[derive(Clone, Debug, PartialEq, Eq)]
enum TitleMatch {
    Imdb(String),
    Title(String),
}

async fn search(
    request: &SubtitlePluginSearchRequest,
) -> Result<Vec<SubtitlePluginCandidate>, Failure> {
    let key = api_key()?;
    let languages = requested_languages(request);
    if languages.is_empty() {
        return Ok(Vec::new());
    }
    let episode = match request.media_kind {
        SubtitleQueryMediaKind::Episode => match (request.season, request.episode) {
            (Some(season), Some(episode)) if season >= 0 && episode >= 0 => {
                Some((season as u32, episode as u32))
            }
            _ => return Ok(Vec::new()),
        },
        SubtitleQueryMediaKind::Movie => None,
    };
    let Some((movie_id, matched_by)) = find_title(&key, request, episode.map(|(s, _)| s)).await?
    else {
        return Ok(Vec::new());
    };

    let language_param = languages
        .iter()
        .map(|language| language.name)
        .collect::<Vec<_>>()
        .join(",");
    let mut candidates = Vec::new();
    let mut page = 1;
    loop {
        // Every page goes through the same pacing and rate-limit handling.
        let url = subtitles_url(&movie_id, &language_param, page, episode);
        let envelope = get_json::<SubtitleItem>(&key, &url).await?;
        let next = next_page(page, envelope.pagination.as_ref(), envelope.data.is_empty());
        candidates.extend(
            envelope.data.into_iter().filter_map(|item| {
                item_to_candidate(item, request, &languages, episode, &matched_by)
            }),
        );
        match next {
            Some(following) => page = following,
            None => break,
        }
    }
    Ok(candidates)
}

fn subtitles_url(
    movie_id: &str,
    languages: &str,
    page: u32,
    episode: Option<(u32, u32)>,
) -> String {
    let limit = PAGE_SIZE.to_string();
    let page = page.to_string();
    let mut params = vec![
        ("language", languages.to_string()),
        ("limit", limit),
        ("page", page),
        ("movieId", movie_id.to_string()),
    ];
    if let Some((season, episode)) = episode {
        params.push(("seasonNumber", season.to_string()));
        params.push(("episodeNumber", episode.to_string()));
    }
    let pairs: Vec<(&str, &str)> = params.iter().map(|(k, v)| (*k, v.as_str())).collect();
    format!("{API_BASE}/subtitles?{}", encode_query(&pairs))
}

/// SubSource's id for the movie, or for the requested season of a series.
///
/// The IMDb id is tried first; when SubSource has nothing under it, or the
/// request has none, the name search runs instead.
async fn find_title(
    key: &str,
    request: &SubtitlePluginSearchRequest,
    season: Option<u32>,
) -> Result<Option<(String, TitleMatch)>, Failure> {
    let imdb = match request.media_kind {
        SubtitleQueryMediaKind::Episode => request.series_imdb_id.as_deref(),
        SubtitleQueryMediaKind::Movie => request.imdb_id.as_deref(),
    }
    .and_then(normalize_imdb_id);

    if let Some(imdb) = &imdb {
        let mut params = vec![("searchType", "imdb".to_string()), ("imdb", imdb.clone())];
        if let Some(season) = season {
            params.push(("season", season.to_string()));
        }
        let results = title_search(key, &params).await?;
        if !results.is_empty() {
            return Ok(select_title(&results, request, true)
                .map(|id| (id, TitleMatch::Imdb(imdb.clone()))));
        }
    }

    let Some(name) = non_empty(&request.title).map(str::to_lowercase) else {
        return Ok(None);
    };
    let mut params = vec![("searchType", "text".to_string()), ("q", name)];
    if let Some(season) = season {
        params.push(("season", season.to_string()));
    }
    let results = title_search(key, &params).await?;
    Ok(select_title(&results, request, false)
        .map(|id| (id, TitleMatch::Title(request.title.trim().to_string()))))
}

async fn title_search(key: &str, params: &[(&str, String)]) -> Result<Vec<TitleResult>, Failure> {
    let pairs: Vec<(&str, &str)> = params.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let url = format!("{API_BASE}/movies/search?{}", encode_query(&pairs));
    Ok(get_json::<TitleResult>(key, &url).await?.data)
}

/// The SubSource id whose title or alternate title is one of the requested
/// titles. A movie also has to match the requested year.
///
/// A text search answers with every title sharing a word, so only the exact
/// name is taken there: "Synthetic Harbor Returns" is not "Synthetic Harbor".
/// An IMDb search already names the title, so a result that merely contains
/// the requested name is taken, and so is a lone result with a localized one.
fn select_title(
    results: &[TitleResult],
    request: &SubtitlePluginSearchRequest,
    by_imdb: bool,
) -> Option<String> {
    let wanted: Vec<String> = std::iter::once(&request.title)
        .chain(request.title_aliases.iter())
        .chain(request.title_candidates.iter())
        .map(|title| normalize_title(title))
        .filter(|title| !title.is_empty())
        .collect();
    let year_ok = |result: &TitleResult| {
        request.media_kind != SubtitleQueryMediaKind::Movie
            || request.year.is_none()
            || json_i64(result.release_year.as_ref()) == request.year.map(i64::from)
    };

    let names = |result: &TitleResult| -> Vec<String> {
        [result.title.as_deref(), result.alternate_title.as_deref()]
            .into_iter()
            .flatten()
            .map(normalize_title)
            .filter(|name| !name.is_empty())
            .collect()
    };
    let find = |fits: &dyn Fn(&str, &str) -> bool| {
        results.iter().find(|result| {
            let names = names(result);
            year_ok(result)
                && wanted
                    .iter()
                    .any(|title| names.iter().any(|name| fits(name, title)))
        })
    };
    let exact = find(&|name, title| name == title);
    let matched = match exact {
        Some(result) => Some(result),
        None if by_imdb => find(&|name, title| contains_words(name, title)),
        None => None,
    };
    let chosen = match (matched, results) {
        (Some(result), _) => Some(result),
        (None, [only]) if by_imdb => Some(only),
        _ => None,
    };
    chosen.and_then(|result| json_id(&result.movie_id))
}

/// `haystack` holds `needle` as whole words.
fn contains_words(haystack: &str, needle: &str) -> bool {
    format!(" {haystack} ").contains(&format!(" {needle} "))
}

fn normalize_title(title: &str) -> String {
    let mut normalized = String::with_capacity(title.len());
    let mut pending_space = false;
    for ch in title.chars().flat_map(char::to_lowercase) {
        if ch.is_alphanumeric() {
            if pending_space && !normalized.is_empty() {
                normalized.push(' ');
            }
            pending_space = false;
            normalized.push(ch);
        } else if ch == '\'' || ch == '\u{2019}' {
        } else {
            pending_space = true;
        }
    }
    normalized
}

fn normalize_imdb_id(value: &str) -> Option<String> {
    let digits = value.trim().trim_start_matches("tt");
    (!digits.is_empty() && digits.len() <= 10 && digits.bytes().all(|b| b.is_ascii_digit()))
        .then(|| format!("tt{digits}"))
}

fn item_to_candidate(
    item: SubtitleItem,
    request: &SubtitlePluginSearchRequest,
    languages: &[Language],
    episode: Option<(u32, u32)>,
    matched_by: &TitleMatch,
) -> Option<SubtitlePluginCandidate> {
    let reference = json_id(&item.subtitle_id).filter(|id| is_valid_reference(id))?;
    // A response can mix languages; each item names its own.
    let language = item
        .language
        .as_deref()
        .and_then(language_from_subsource)
        .filter(|language| languages.contains(language))?;

    let releases: Vec<String> = item
        .release_info
        .iter()
        .filter_map(|release| non_empty(release))
        .map(str::to_string)
        .collect();

    let mut season_episode_hint = None;
    if let Some((season, wanted_episode)) = episode {
        // SubSource files a subtitle under a season; its release names say
        // which episode, or none for a season pack.
        let found = releases.iter().find_map(|release| season_episode(release));
        match found {
            Some((found_season, found_episodes))
                if found_season == season
                    && (found_episodes.is_empty() || found_episodes.contains(&wanted_episode)) =>
            {
                season_episode_hint = Some(format!("S{season:02}E{wanted_episode:02}"));
            }
            _ => return None,
        }
    }

    let hearing_impaired = item.hearing_impaired.unwrap_or(false);
    let forced = item.foreign_parts.unwrap_or(false);
    if request.hearing_impaired == Some(false) && hearing_impaired {
        return None;
    }

    let uploader = item.uploader_id.as_ref().and_then(|uploader| {
        item.contributors
            .iter()
            .find(|contributor| contributor.id.as_ref() == Some(uploader))
            .and_then(|contributor| contributor.displayname.as_deref())
            .and_then(non_empty)
            .map(str::to_string)
    });

    let mut match_hints = vec![
        match matched_by {
            TitleMatch::Imdb(id) => SubtitleMatchHint {
                kind: match request.media_kind {
                    SubtitleQueryMediaKind::Episode => SubtitleMatchHintKind::SeriesImdbId,
                    SubtitleQueryMediaKind::Movie => SubtitleMatchHintKind::ImdbId,
                },
                value: Some(id.clone()),
            },
            TitleMatch::Title(title) => SubtitleMatchHint {
                kind: SubtitleMatchHintKind::Title,
                value: Some(title.clone()),
            },
        },
        SubtitleMatchHint {
            kind: SubtitleMatchHintKind::Language,
            value: Some(language.scryer.to_string()),
        },
    ];
    if let Some(value) = season_episode_hint {
        match_hints.push(SubtitleMatchHint {
            kind: SubtitleMatchHintKind::SeasonEpisode,
            value: Some(value),
        });
    }
    for release in &releases {
        match_hints.push(SubtitleMatchHint {
            kind: SubtitleMatchHintKind::Release,
            value: Some(release.clone()),
        });
    }

    Some(SubtitlePluginCandidate {
        provider_file_id: reference,
        language: language.scryer.to_string(),
        release_info: (!releases.is_empty()).then(|| releases.join(", ")),
        hearing_impaired,
        forced,
        ai_translated: false,
        machine_translated: false,
        uploader,
        download_count: item.downloads,
        match_hints,
    })
}

/// The season and, unless it is a season pack, the episodes a release name
/// carries: `S01E02` and `1x02` give one, `S01E02E03` and `S01E02-E03` give
/// each episode named, and `S01` alone gives the season with none.
fn season_episode(release: &str) -> Option<(u32, Vec<u32>)> {
    let lower = release.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let digits_at = |start: usize| -> (Option<u32>, usize) {
        let end = bytes[start..]
            .iter()
            .position(|b| !b.is_ascii_digit())
            .map_or(bytes.len(), |offset| start + offset);
        let value = (end > start && end - start <= 4)
            .then(|| lower[start..end].parse().ok())
            .flatten();
        (value, end)
    };
    let boundary = |index: usize| index == 0 || !bytes[index - 1].is_ascii_alphanumeric();

    let mut season_only = None;
    for index in 0..bytes.len() {
        if bytes[index] == b's' && boundary(index) {
            let (season, end) = digits_at(index + 1);
            let Some(season) = season else { continue };
            if bytes.get(end) == Some(&b'e')
                && let (Some(episode), mut after) = digits_at(end + 1)
            {
                let mut episodes = vec![episode];
                loop {
                    let next = match bytes.get(after) {
                        Some(b'e') => after + 1,
                        Some(b'-') if bytes.get(after + 1) == Some(&b'e') => after + 2,
                        _ => break,
                    };
                    let (Some(more), end) = digits_at(next) else {
                        break;
                    };
                    episodes.push(more);
                    after = end;
                }
                return Some((season, episodes));
            }
            if end == bytes.len() || !bytes[end].is_ascii_alphanumeric() {
                season_only.get_or_insert(season);
            }
        } else if bytes[index].is_ascii_digit() && boundary(index) {
            let (season, end) = digits_at(index);
            if let (Some(season), Some(b'x')) = (season, bytes.get(end))
                && let (Some(episode), after) = digits_at(end + 1)
                && (after == bytes.len() || !bytes[after].is_ascii_alphanumeric())
            {
                return Some((season, vec![episode]));
            }
        }
    }
    season_only.map(|season| (season, Vec::new()))
}

// ---------------------------------------------------------------------------
// Download
// ---------------------------------------------------------------------------

async fn download(
    request: &SubtitlePluginDownloadRequest,
) -> Result<SubtitlePluginDownloadResponse, Failure> {
    let reference = request.provider_file_id.trim();
    if !is_valid_reference(reference) {
        return Err(Failure::InvalidReference);
    }
    let key = api_key()?;
    let url = format!("{API_BASE}/subtitles/{reference}/download");
    let response: HeldResponse = get(&key, &url, "*/*").await?;
    classify_status(&response)?;
    download_response(reference, response)
}

fn download_response(
    reference: &str,
    response: HeldResponse,
) -> Result<SubtitlePluginDownloadResponse, Failure> {
    let content_type = response
        .header("content-type")
        .map(|value| {
            value
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
        })
        .filter(|value| !value.is_empty());
    let filename = response
        .header("content-disposition")
        .and_then(content_disposition_filename);
    let start = response.body.read(0, SIGNATURE_BYTES).map_err(not_held)?;
    let format = archive_format(&start, filename.as_deref());
    let filename = filename.unwrap_or_else(|| format!("subsource-{reference}.{format}"));
    Ok(SubtitlePluginDownloadResponse {
        content_base64: String::new(),
        held_content: Some(response.body.into_reply()),
        format: format.to_string(),
        filename: Some(filename),
        content_type,
    })
}

/// SubSource serves zip and rar archives; the bytes decide which.
fn archive_format(body: &[u8], filename: Option<&str>) -> &'static str {
    if body.starts_with(b"Rar!\x1a\x07") {
        return "rar";
    }
    if body.starts_with(b"PK\x03\x04") || body.starts_with(b"PK\x05\x06") {
        return "zip";
    }
    match filename
        .and_then(|name| name.rsplit_once('.'))
        .map(|(_, extension)| extension.to_ascii_lowercase())
        .as_deref()
    {
        Some("rar") => "rar",
        Some("srt") => "srt",
        Some("ass") => "ass",
        Some("ssa") => "ssa",
        Some("vtt") => "vtt",
        Some("sub") => "sub",
        _ => "zip",
    }
}

fn content_disposition_filename(value: &str) -> Option<String> {
    let mut plain = None;
    let mut extended = None;
    for part in value.split(';').map(str::trim) {
        let Some((name, raw)) = part.split_once('=') else {
            continue;
        };
        match name.trim().to_ascii_lowercase().as_str() {
            "filename*" => {
                let raw = raw.trim();
                let encoded = raw.split_once("''").map_or(raw, |(_, rest)| rest);
                extended = percent_decode(encoded);
            }
            "filename" => plain = Some(raw.trim().trim_matches('"').to_string()),
            _ => {}
        }
    }
    extended
        .or(plain)
        .map(|name| {
            name.rsplit(['/', '\\'])
                .next()
                .unwrap_or_default()
                .trim()
                .to_string()
        })
        .filter(|name| !name.is_empty() && name != "." && name != "..")
}

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = input.get(index + 1..index + 3)?;
            decoded.push(u8::from_str_radix(hex, 16).ok()?);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).ok()
}

// ---------------------------------------------------------------------------
// HTTP and pacing
// ---------------------------------------------------------------------------

/// One paced GET. A refusal that resets within a minute is waited out and
/// the request sent once more; a longer one is returned.
/// A response in the plugin's memory, or with its body left on the host.
trait Answer: Sized {
    async fn fetch(request: &HttpRequest) -> Result<Self, Failure>;
    fn status(&self) -> u16;
    fn field(&self, name: &str) -> Option<&str>;
    fn length(&self) -> usize;
    /// The body of a refusal, which is short.
    fn refusal(&self) -> Option<Cow<'_, [u8]>>;
}

impl Answer for HttpResponse {
    async fn fetch(request: &HttpRequest) -> Result<Self, Failure> {
        http::request::<Vec<u8>>(request, None).map_err(|error| {
            let tls = scryer_plugin_pdk::error::plugin_error_from(&error).code
                == PluginErrorCode::from(codes::TLS_ERROR);
            Failure::Transport {
                tls,
                detail: error.to_string(),
            }
        })
    }

    fn status(&self) -> u16 {
        self.status_code()
    }

    fn field(&self, name: &str) -> Option<&str> {
        self.header(name)
    }

    fn length(&self) -> usize {
        self.body_len()
    }

    fn refusal(&self) -> Option<Cow<'_, [u8]>> {
        Some(Cow::Borrowed(self.body_bytes()))
    }
}

impl Answer for HeldResponse {
    async fn fetch(request: &HttpRequest) -> Result<Self, Failure> {
        held::http(request, HeldBody::new(), None)
            .await
            .map_err(not_held)
    }

    fn status(&self) -> u16 {
        self.status
    }

    fn field(&self, name: &str) -> Option<&str> {
        self.header(name)
    }

    fn length(&self) -> usize {
        usize::try_from(self.body.len()).unwrap_or(usize::MAX)
    }

    fn refusal(&self) -> Option<Cow<'_, [u8]>> {
        self.body.read_all(MAX_REFUSAL_BYTES).ok().map(Cow::Owned)
    }
}

fn not_held(error: impl Into<scryer_plugin_pdk::Error>) -> Failure {
    let error = error.into();
    let detail = error.to_string();
    match scryer_plugin_pdk::error::plugin_error_from(&error).code {
        PluginErrorCode::UpstreamUnavailable => Failure::Transport { tls: false, detail },
        code => Failure::NotFetched { code, detail },
    }
}

async fn get<A: Answer>(key: &str, url: &str, accept: &str) -> Result<A, Failure> {
    let mut retried = false;
    loop {
        pace().await?;
        let request = HttpRequest::new(url)
            .with_method("GET")
            .with_header("Accept", accept)
            .with_header("User-Agent", USER_AGENT)
            .with_header("X-API-Key", key);
        let response = A::fetch(&request).await?;
        let now_ms = runtime::wall_now_ms();
        let window = RateWindow::from_response(&response, now_ms);
        if response.status() != 429 {
            // A window spent by this request blocks the next one until it
            // resets.
            if let Some(RateWindow {
                remaining: Some(0),
                reset_in_seconds: Some(seconds),
            }) = window
            {
                cooldown(seconds);
            }
            return Ok(response);
        }

        let delay = window
            .and_then(|window| window.reset_in_seconds)
            .or_else(|| body_retry_after(&response))
            .unwrap_or(DEFAULT_RATE_LIMIT_SECONDS)
            .clamp(1, MAX_RATE_LIMIT_SECONDS);
        cooldown(delay);
        if delay > MAX_INLINE_WAIT_SECONDS {
            return Err(Failure::QuotaExceeded {
                retry_after_seconds: delay,
            });
        }
        if retried {
            return Err(Failure::RateLimited {
                retry_after_seconds: delay,
            });
        }
        retried = true;
    }
}

fn cooldown(seconds: i64) {
    runtime::CooldownGate::new(COOLDOWN_KEY)
        .defer_for(u64::try_from(seconds).unwrap_or(0).saturating_mul(1_000));
}

async fn pace() -> Result<(), Failure> {
    let deferred = |wait: runtime::DeadlineExceeded| Failure::Deferred {
        retry_after_seconds: i64::try_from(wait.retry_after_ms.div_ceil(1_000))
            .unwrap_or(MAX_RATE_LIMIT_SECONDS)
            .max(1),
    };
    runtime::CooldownGate::new(COOLDOWN_KEY)
        .wait()
        .await
        .map_err(deferred)?;
    runtime::StartRateGate::new(REQUEST_GATE_KEY, 1, REQUEST_START_INTERVAL_MS)
        .acquire()
        .await
        .map_err(deferred)
}

async fn get_json<T: serde::de::DeserializeOwned>(
    key: &str,
    url: &str,
) -> Result<Envelope<T>, Failure> {
    let response: HttpResponse = get(key, url, "application/json").await?;
    classify_status(&response)?;
    parse_payload(response.body_bytes())
}

/// One call whose answer only has to be a success.
async fn check_answer(key: &str, url: &str) -> Result<(), Failure> {
    let response: HttpResponse = get(key, url, "application/json").await?;
    classify_status(&response)?;
    parse_verdict(response.body_bytes())
}

/// A JSON answer, refused when SubSource says `"success": false`.
fn parse_payload<T: serde::de::DeserializeOwned>(body: &[u8]) -> Result<Envelope<T>, Failure> {
    match scryer_plugin_pdk::json::from_slice_last_wins::<Envelope<T>>(body) {
        Ok(envelope) if envelope.success == Some(false) => Err(unsuccessful(body)),
        Ok(envelope) => Ok(envelope),
        Err(error) => {
            // A refusal need not have the shape of a result.
            parse_verdict(body)?;
            Err(unreadable(&error))
        }
    }
}

fn parse_verdict(body: &[u8]) -> Result<(), Failure> {
    match scryer_plugin_pdk::json::from_slice_last_wins::<ObjectOr<Verdict>>(body) {
        Ok(ObjectOr::Object(Verdict {
            success: Some(false),
        })) => Err(unsuccessful(body)),
        Ok(_) => Ok(()),
        Err(error) => Err(unreadable(&error)),
    }
}

fn unsuccessful(body: &[u8]) -> Failure {
    Failure::Unsuccessful {
        detail: format!("{} bytes", body.len()),
    }
}

fn unreadable(error: &JsonError) -> Failure {
    Failure::InvalidResponse {
        detail: error.to_string(),
    }
}

fn classify_status(response: &impl Answer) -> Result<(), Failure> {
    status_failure(response.status(), || debug_body(response)).map_or(Ok(()), Err)
}

fn status_failure(status: u16, detail: impl FnOnce() -> String) -> Option<Failure> {
    match status {
        200..=299 => None,
        401 => Some(Failure::Unauthorized),
        403 => Some(Failure::Forbidden),
        404 | 410 => Some(Failure::NotFound { detail: detail() }),
        429 => Some(Failure::RateLimited {
            retry_after_seconds: DEFAULT_RATE_LIMIT_SECONDS,
        }),
        500..=599 => Some(Failure::Upstream {
            status,
            detail: detail(),
        }),
        _ => Some(Failure::UnexpectedStatus {
            status,
            detail: detail(),
        }),
    }
}

/// The window SubSource reported on a response.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RateWindow {
    remaining: Option<i64>,
    reset_in_seconds: Option<i64>,
}

impl RateWindow {
    fn from_response(response: &impl Answer, now_ms: u64) -> Option<Self> {
        Self::from_headers(
            response.field("x-ratelimit-remaining"),
            response.field("x-ratelimit-reset"),
            now_ms,
        )
    }

    fn from_headers(remaining: Option<&str>, reset: Option<&str>, now_ms: u64) -> Option<Self> {
        let remaining = remaining.and_then(|value| value.trim().parse::<i64>().ok());
        let reset_in_seconds = reset.and_then(parse_rfc3339_ms).map(|reset_ms| {
            let delta = reset_ms.saturating_sub(now_ms);
            // A reset already past still refuses: wait a second.
            i64::try_from(delta.div_ceil(1_000).max(1)).unwrap_or(i64::MAX)
        });
        (remaining.is_some() || reset_in_seconds.is_some()).then_some(Self {
            remaining,
            reset_in_seconds,
        })
    }
}

/// The `retryAfter` seconds a `429` body carries.
fn body_retry_after(response: &impl Answer) -> Option<i64> {
    let value: serde_json::Value =
        scryer_plugin_pdk::json::from_slice(&response.refusal()?).ok()?;
    let seconds = value.get("retryAfter")?.as_f64()?;
    (seconds.is_finite() && seconds > 0.0).then(|| seconds.ceil() as i64)
}

/// Milliseconds since the Unix epoch for an RFC 3339 instant such as
/// `2026-12-18T14:30:00.000Z` or `2026-12-18T14:30:00+01:00`.
fn parse_rfc3339_ms(value: &str) -> Option<u64> {
    let value = value.trim();
    let (date, time) = value.split_once(['T', 't', ' '])?;
    let mut date_parts = date.split('-');
    let year: i64 = date_parts.next()?.parse().ok()?;
    let month: u32 = date_parts.next()?.parse().ok()?;
    let day: u32 = date_parts.next()?.parse().ok()?;
    if date_parts.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }

    let (clock, offset_seconds) = if let Some(clock) = time.strip_suffix(['Z', 'z']) {
        (clock, 0i64)
    } else {
        let split = time.rfind(['+', '-'])?;
        let (clock, offset) = time.split_at(split);
        let sign = if offset.starts_with('-') { -1 } else { 1 };
        let (hours, minutes) = offset[1..].split_once(':')?;
        let hours: i64 = hours.parse().ok()?;
        let minutes: i64 = minutes.parse().ok()?;
        (clock, sign * (hours * 3_600 + minutes * 60))
    };
    let (whole, fraction) = clock.split_once('.').unwrap_or((clock, ""));
    let mut clock_parts = whole.split(':');
    let hour: i64 = clock_parts.next()?.parse().ok()?;
    let minute: i64 = clock_parts.next()?.parse().ok()?;
    let second: i64 = clock_parts.next()?.parse().ok()?;
    if clock_parts.next().is_some() || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let millis: i64 = if fraction.is_empty() {
        0
    } else {
        if !fraction.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let padded: String = fraction.chars().chain("000".chars()).take(3).collect();
        padded.parse().ok()?
    };

    let days = days_from_civil(year, month, day);
    let seconds = days * 86_400 + hour * 3_600 + minute * 60 + second - offset_seconds;
    u64::try_from(seconds * 1_000 + millis).ok()
}

/// Days from 1970-01-01 to a proleptic Gregorian date.
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let month = i64::from(month);
    let day_of_year =
        (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn debug_body(response: &impl Answer) -> String {
    describe_body(response.field("content-type"), response.length())
}

// ---------------------------------------------------------------------------
// Identifiers and encoding
// ---------------------------------------------------------------------------

/// SubSource subtitle ids are integers.
fn is_valid_reference(id: &str) -> bool {
    !id.is_empty() && id.len() <= MAX_REFERENCE_CHARS && id.bytes().all(|b| b.is_ascii_digit())
}

/// An id SubSource sends as a number or as a string of digits.
fn json_id(value: &serde_json::Value) -> Option<String> {
    let id = match value {
        serde_json::Value::Number(number) => number.as_u64()?.to_string(),
        serde_json::Value::String(text) => text.trim().to_string(),
        _ => return None,
    };
    is_valid_reference(&id).then_some(id)
}

fn json_i64(value: Option<&serde_json::Value>) -> Option<i64> {
    match value? {
        serde_json::Value::Number(number) => number.as_i64(),
        serde_json::Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

fn encode_query(params: &[(&str, &str)]) -> String {
    params
        .iter()
        .map(|(key, value)| format!("{}={}", encode_component(key), encode_component(value)))
        .collect::<Vec<_>>()
        .join("&")
}

fn encode_component(input: &str) -> String {
    let mut encoded = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

fn non_empty(value: &str) -> Option<&str> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then_some(trimmed)
}

// ---------------------------------------------------------------------------
// Languages
// ---------------------------------------------------------------------------

/// Scryer's language code and SubSource's language name, lowercase as the
/// API takes and returns it.
const LANGUAGES: &[(&str, &str)] = &[
    ("afr", "afrikaans"),
    ("amh", "amharic"),
    ("ara", "arabic"),
    ("aze", "azerbaijani"),
    ("bel", "belarusian"),
    ("ben", "bengali"),
    ("bos", "bosnian"),
    ("bul", "bulgarian"),
    ("cat", "catalan"),
    ("ces", "czech"),
    ("cym", "welsh"),
    ("dan", "danish"),
    ("deu", "german"),
    ("ell", "greek"),
    ("eng", "english"),
    ("est", "estonian"),
    ("eus", "basque"),
    ("fas", "farsi_persian"),
    ("fin", "finnish"),
    ("fra", "french"),
    ("gle", "irish"),
    ("heb", "hebrew"),
    ("hin", "hindi"),
    ("hrv", "croatian"),
    ("hun", "hungarian"),
    ("hye", "armenian"),
    ("ind", "indonesian"),
    ("isl", "icelandic"),
    ("ita", "italian"),
    ("jpn", "japanese"),
    ("kan", "kannada"),
    ("kat", "georgian"),
    ("kaz", "kazakh"),
    ("khm", "khmer"),
    ("kor", "korean"),
    ("kur", "kurdish"),
    ("lav", "latvian"),
    ("lit", "lithuanian"),
    ("mal", "malayalam"),
    ("mar", "marathi"),
    ("mkd", "macedonian"),
    ("mon", "mongolian"),
    ("msa", "malay"),
    ("mya", "burmese"),
    ("nep", "nepali"),
    ("nld", "dutch"),
    ("nor", "norwegian"),
    ("pob", "brazilian_portuguese"),
    ("pol", "polish"),
    ("por", "portuguese"),
    ("pus", "pushto"),
    ("ron", "romanian"),
    ("rus", "russian"),
    ("sin", "sinhala"),
    ("slk", "slovak"),
    ("slv", "slovenian"),
    ("som", "somali"),
    ("spa", "spanish"),
    ("sqi", "albanian"),
    ("srp", "serbian"),
    ("swa", "swahili"),
    ("swe", "swedish"),
    ("tam", "tamil"),
    ("tel", "telugu"),
    ("tgl", "tagalog"),
    ("tha", "thai"),
    ("tur", "turkish"),
    ("ukr", "ukrainian"),
    ("urd", "urdu"),
    ("uzb", "uzbek"),
    ("vie", "vietnamese"),
    // SubSource files every Chinese subtitle under this one name.
    ("zho", "chinese_bg_code"),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Language {
    scryer: &'static str,
    name: &'static str,
}

fn supported_languages() -> Vec<String> {
    LANGUAGES
        .iter()
        .map(|(scryer, _)| (*scryer).to_string())
        .collect()
}

fn requested_languages(request: &SubtitlePluginSearchRequest) -> Vec<Language> {
    let mut seen = BTreeSet::new();
    let mut languages: Vec<Language> = request
        .languages
        .iter()
        .filter_map(|code| language_for(code))
        .filter(|language| seen.insert(language.scryer))
        .collect();
    languages.sort_by_key(|language| language.name);
    languages
}

fn language_for(code: &str) -> Option<Language> {
    let canonical = canonical_language(code)?;
    LANGUAGES
        .iter()
        .find(|(scryer, _)| *scryer == canonical)
        .map(|(scryer, name)| Language { scryer, name })
}

fn language_from_subsource(name: &str) -> Option<Language> {
    let lower = name.trim().to_ascii_lowercase();
    LANGUAGES
        .iter()
        .find(|(_, known)| *known == lower)
        .map(|(scryer, name)| Language { scryer, name })
}

/// Scryer's code for a language code in any common spelling.
fn canonical_language(code: &str) -> Option<&'static str> {
    let lower = code.trim().replace('_', "-").to_ascii_lowercase();
    let alias = match lower.as_str() {
        "pb" | "pt-br" | "pob" => "pob",
        "pt" | "pt-pt" | "por" => "por",
        "zh" | "zh-cn" | "zh-tw" | "chi" | "zho" | "zhs" | "zht" => "zho",
        "en" => "eng",
        "fr" | "fre" => "fra",
        "de" | "ger" => "deu",
        "nl" | "dut" => "nld",
        "cs" | "cze" => "ces",
        "el" | "gre" => "ell",
        "ro" | "rum" => "ron",
        "sk" | "slo" => "slk",
        "fa" | "per" => "fas",
        "is" | "ice" => "isl",
        "mk" | "mac" => "mkd",
        "ms" | "may" => "msa",
        "sq" | "alb" => "sqi",
        "hy" | "arm" => "hye",
        "eu" | "baq" => "eus",
        "ka" | "geo" => "kat",
        "my" | "bur" => "mya",
        "cy" | "wel" => "cym",
        "nb" | "nn" | "no" => "nor",
        "sr" | "scc" => "srp",
        "he" | "iw" => "heb",
        "es" | "ea" | "es-mx" | "es-419" => "spa",
        "it" => "ita",
        "ja" => "jpn",
        "ko" => "kor",
        "ru" => "rus",
        "pl" => "pol",
        "sv" => "swe",
        "da" => "dan",
        "fi" => "fin",
        "hu" => "hun",
        "tr" => "tur",
        "uk" => "ukr",
        "vi" => "vie",
        "ar" => "ara",
        "id" => "ind",
        "th" => "tha",
        "hr" => "hrv",
        "bg" => "bul",
        "sl" => "slv",
        "hi" => "hin",
        other => {
            return LANGUAGES
                .iter()
                .find(|(scryer, _)| *scryer == other)
                .map(|(scryer, _)| *scryer);
        }
    };
    Some(alias)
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

    fn request(media_kind: SubtitleQueryMediaKind) -> SubtitlePluginSearchRequest {
        SubtitlePluginSearchRequest {
            media_kind,
            facet: None,
            file_hash: None,
            imdb_id: Some("tt0000001".to_string()),
            series_imdb_id: Some("tt0000002".to_string()),
            title: "Synthetic Harbor".to_string(),
            title_aliases: vec![],
            title_candidates: vec![],
            year: Some(2011),
            season: Some(2),
            episode: Some(7),
            absolute_episode: None,
            community_entry: None,
            external_ids: Default::default(),
            languages: vec!["eng".to_string(), "pt-BR".to_string()],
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

    fn title(id: u64, name: &str, alternate: Option<&str>, year: i64) -> TitleResult {
        TitleResult {
            movie_id: serde_json::json!(id),
            title: Some(name.to_string()),
            alternate_title: alternate.map(str::to_string),
            release_year: Some(serde_json::json!(year)),
        }
    }

    /// The shape of a `GET subtitles` answer as Bazarr reads it, with
    /// synthetic values.
    const SUBTITLES_FIXTURE: &str = r#"{
        "success": true,
        "data": [
            {"subtitleId": 101, "language": "english",
             "releaseInfo": ["Synthetic.Harbor.S02E07.1080p.WEB-SYNTH"],
             "hearingImpaired": false, "foreignParts": false,
             "uploaderId": 9, "contributors": [{"id": 9, "displayname": "synthetic-uploader"}],
             "link": "/subtitle/synthetic-harbor/english/101"},
            {"subtitleId": 102, "language": "brazilian_portuguese",
             "releaseInfo": ["Synthetic.Harbor.S02.COMPLETE.720p"],
             "hearingImpaired": true, "foreignParts": true,
             "uploaderId": 4, "contributors": []},
            {"subtitleId": 103, "language": "english",
             "releaseInfo": ["Synthetic.Harbor.S02E08.1080p"],
             "hearingImpaired": false, "contributors": []},
            {"subtitleId": 104, "language": "french",
             "releaseInfo": ["Synthetic.Harbor.S02E07"], "contributors": []},
            {"subtitleId": "not-a-number", "language": "english",
             "releaseInfo": ["Synthetic.Harbor.S02E07"], "contributors": []}
        ],
        "pagination": {"page": 1, "pages": 1, "total": 5}
    }"#;

    #[test]
    fn descriptor_asks_for_an_api_key_and_one_host() {
        let ProviderDescriptor::Subtitle(subtitle) = descriptor().provider else {
            panic!("a subtitle descriptor");
        };
        assert_eq!(subtitle.provider_type, "subsource");
        assert_eq!(subtitle.config_fields.len(), 1);
        assert_eq!(subtitle.config_fields[0].key, "api_key");
        assert!(subtitle.config_fields[0].required);
        assert_eq!(
            subtitle.allowed_hosts,
            vec!["api.subsource.net".to_string()]
        );
        assert!(subtitle.capabilities.supports_forced);
        assert!(subtitle.capabilities.supports_hearing_impaired);
    }

    #[test]
    fn languages_map_to_subsource_names_and_back() {
        for (input, scryer, name) in [
            ("eng", "eng", "english"),
            ("pt-BR", "pob", "brazilian_portuguese"),
            ("per", "fas", "farsi_persian"),
            ("zht", "zho", "chinese_bg_code"),
            ("ea", "spa", "spanish"),
            ("nb", "nor", "norwegian"),
        ] {
            let language = language_for(input).unwrap_or_else(|| panic!("{input} maps"));
            assert_eq!((language.scryer, language.name), (scryer, name), "{input}");
        }
        assert_eq!(
            language_from_subsource("Brazilian_portuguese").map(|l| l.scryer),
            Some("pob")
        );
        assert_eq!(language_from_subsource("klingon"), None);
        let request = request(SubtitleQueryMediaKind::Movie);
        let names: Vec<&str> = requested_languages(&request)
            .iter()
            .map(|l| l.name)
            .collect();
        assert_eq!(names, vec!["brazilian_portuguese", "english"]);
    }

    #[test]
    fn subtitle_urls_carry_every_parameter_bazarr_sends() {
        assert_eq!(
            subtitles_url("555", "english,french", 2, Some((2, 7))),
            "https://api.subsource.net/api/v1/subtitles?language=english%2Cfrench&limit=100&page=2&movieId=555&seasonNumber=2&episodeNumber=7"
        );
        assert_eq!(
            subtitles_url("555", "english", 1, None),
            "https://api.subsource.net/api/v1/subtitles?language=english&limit=100&page=1&movieId=555"
        );
    }

    #[test]
    fn title_selection_needs_a_title_and_a_movie_year() {
        let movie = request(SubtitleQueryMediaKind::Movie);
        let results = vec![
            title(1, "Synthetic Harbor Returns", None, 2011),
            title(2, "Other", Some("Synthetic Harbor"), 2011),
        ];
        // A text search takes the exact name only: "Synthetic Harbor Returns"
        // is another title, the alternate title of the second is this one.
        assert_eq!(select_title(&results, &movie, false).as_deref(), Some("2"));
        let sequel_only = vec![title(1, "Synthetic Harbor Returns", None, 2011)];
        assert_eq!(select_title(&sequel_only, &movie, false), None);
        // An IMDb search already names the title, so a longer name stands,
        // but the exact one is still preferred.
        let two_from_imdb = vec![
            title(1, "Synthetic Harbor Returns", None, 2011),
            title(6, "Unrelated", None, 2011),
        ];
        assert_eq!(
            select_title(&two_from_imdb, &movie, true).as_deref(),
            Some("1")
        );
        assert_eq!(select_title(&results, &movie, true).as_deref(), Some("2"));

        let wrong_year = vec![title(3, "Synthetic Harbor", None, 1999)];
        assert_eq!(select_title(&wrong_year, &movie, false), None);
        // An IMDb search's lone answer stands even when the year differs.
        assert_eq!(
            select_title(&wrong_year, &movie, true).as_deref(),
            Some("3")
        );

        // A season of a series keeps its own year, so series skip the check.
        let episode = request(SubtitleQueryMediaKind::Episode);
        assert_eq!(
            select_title(&wrong_year, &episode, false).as_deref(),
            Some("3")
        );

        let unrelated = vec![
            title(4, "Harbor", None, 2011),
            title(5, "Synthetic", None, 2011),
        ];
        assert_eq!(select_title(&unrelated, &movie, false), None);
        assert_eq!(select_title(&unrelated, &movie, true), None);
    }

    /// Walks a scripted listing the way `search` does and returns the pages
    /// requested.
    fn walk(answer: impl Fn(u32) -> &'static str) -> Vec<u32> {
        let mut requested = Vec::new();
        let mut page = 1;
        loop {
            requested.push(page);
            let envelope: Envelope<SubtitleItem> =
                parse_payload(answer(page).as_bytes()).expect("fixture parses");
            match next_page(page, envelope.pagination.as_ref(), envelope.data.is_empty()) {
                Some(following) => page = following,
                None => return requested,
            }
        }
    }

    #[test]
    fn listings_follow_every_reported_page() {
        let three_pages = |page: u32| match page {
            1 => r#"{"success":true,"data":[{"subtitleId":1}],"pagination":{"page":1,"pages":3}}"#,
            2 => r#"{"success":true,"data":[{"subtitleId":2}],"pagination":{"page":2,"pages":3}}"#,
            _ => r#"{"success":true,"data":[{"subtitleId":3}],"pagination":{"page":3,"pages":3}}"#,
        };
        assert_eq!(walk(three_pages), vec![1, 2, 3]);

        // No pagination block means one page.
        assert_eq!(
            walk(|_| r#"{"success":true,"data":[{"subtitleId":1}]}"#),
            vec![1]
        );
    }

    #[test]
    fn listings_stop_on_an_empty_or_repeated_page() {
        let empty_second = |page: u32| match page {
            1 => r#"{"success":true,"data":[{"subtitleId":1}],"pagination":{"page":1,"pages":9}}"#,
            _ => r#"{"success":true,"data":[],"pagination":{"page":2,"pages":9}}"#,
        };
        assert_eq!(walk(empty_second), vec![1, 2]);

        // A server that keeps answering page 1 does not loop.
        let stuck = |_: u32| r#"{"success":true,"data":[{"subtitleId":1}],"pagination":{"page":1,"pages":9}}"#;
        assert_eq!(walk(stuck), vec![1, 2]);
    }

    #[test]
    fn listings_stop_at_the_page_cap() {
        let endless =
            |_: u32| r#"{"success":true,"data":[{"subtitleId":1}],"pagination":{"pages":100000}}"#;
        let requested = walk(endless);
        assert_eq!(requested.len(), MAX_PAGES as usize);
        assert_eq!(requested.last(), Some(&50));
    }

    #[test]
    fn imdb_ids_are_normalized() {
        assert_eq!(normalize_imdb_id("tt0123").as_deref(), Some("tt0123"));
        assert_eq!(normalize_imdb_id("0123").as_deref(), Some("tt0123"));
        assert_eq!(normalize_imdb_id("tt12a"), None);
        assert_eq!(normalize_imdb_id(""), None);
    }

    #[test]
    fn episode_items_keep_the_episode_and_its_season_packs() {
        let envelope: Envelope<SubtitleItem> =
            serde_json::from_str(SUBTITLES_FIXTURE).expect("fixture parses");
        let request = request(SubtitleQueryMediaKind::Episode);
        let languages = requested_languages(&request);
        let matched = TitleMatch::Imdb("tt0000002".to_string());
        let candidates: Vec<SubtitlePluginCandidate> = envelope
            .data
            .into_iter()
            .filter_map(|item| {
                item_to_candidate(item, &request, &languages, Some((2, 7)), &matched)
            })
            .collect();
        let ids: Vec<&str> = candidates
            .iter()
            .map(|c| c.provider_file_id.as_str())
            .collect();
        // 103 is another episode, 104 an unrequested language, the last an
        // id that is not SubSource's.
        assert_eq!(ids, vec!["101", "102"]);

        let first = &candidates[0];
        assert_eq!(first.language, "eng");
        assert_eq!(first.uploader.as_deref(), Some("synthetic-uploader"));
        assert!(first.match_hints.iter().any(|hint| {
            hint.kind == SubtitleMatchHintKind::SeriesImdbId
                && hint.value.as_deref() == Some("tt0000002")
        }));
        assert!(first.match_hints.iter().any(|hint| {
            hint.kind == SubtitleMatchHintKind::SeasonEpisode
                && hint.value.as_deref() == Some("S02E07")
        }));

        let pack = &candidates[1];
        assert_eq!(pack.language, "pob");
        assert!(pack.hearing_impaired);
        assert!(pack.forced);
        assert_eq!(pack.uploader, None);
    }

    #[test]
    fn a_request_refusing_hearing_impaired_drops_those_files() {
        let envelope: Envelope<SubtitleItem> =
            serde_json::from_str(SUBTITLES_FIXTURE).expect("fixture parses");
        let mut request = request(SubtitleQueryMediaKind::Episode);
        request.hearing_impaired = Some(false);
        let languages = requested_languages(&request);
        let matched = TitleMatch::Title("Synthetic Harbor".to_string());
        let kept = envelope
            .data
            .into_iter()
            .filter_map(|item| {
                item_to_candidate(item, &request, &languages, Some((2, 7)), &matched)
            })
            .count();
        assert_eq!(kept, 1);
    }

    #[test]
    fn release_names_give_season_and_episode() {
        assert_eq!(season_episode("Show.S02E07.1080p"), Some((2, vec![7])));
        assert_eq!(season_episode("show s02e07e08"), Some((2, vec![7, 8])));
        assert_eq!(season_episode("Show.S02E07-E08.WEB"), Some((2, vec![7, 8])));
        assert_eq!(season_episode("Show.S02E07-1080p"), Some((2, vec![7])));
        assert_eq!(season_episode("Show.2x07.HDTV"), Some((2, vec![7])));
        assert_eq!(season_episode("Show.S02.COMPLETE"), Some((2, vec![])));
        assert_eq!(season_episode("Show.2011.1080p.x264"), None);
        assert_eq!(season_episode("Show.Season.Finale"), None);
    }

    #[test]
    fn rate_limit_headers_and_bodies_give_delays() {
        let now = parse_rfc3339_ms("2026-12-18T14:00:00Z").expect("parses");
        let window = RateWindow::from_headers(Some("0"), Some("2026-12-18T14:00:30.200Z"), now)
            .expect("a window");
        assert_eq!(window.remaining, Some(0));
        assert_eq!(window.reset_in_seconds, Some(31));
        let past =
            RateWindow::from_headers(None, Some("2026-12-18T13:00:00Z"), now).expect("a window");
        assert_eq!(past.reset_in_seconds, Some(1));
        assert_eq!(RateWindow::from_headers(None, Some("garbage"), now), None);

        assert_eq!(
            parse_rfc3339_ms("2026-12-18T15:00:00+01:00"),
            parse_rfc3339_ms("2026-12-18T14:00:00Z")
        );
        assert_eq!(parse_rfc3339_ms("1970-01-01T00:00:01Z"), Some(1_000));
        assert_eq!(parse_rfc3339_ms("2026-13-01T00:00:00Z"), None);
    }

    #[test]
    fn statuses_and_refusals_reach_the_host_as_codes() {
        let detail = || String::new();
        assert_eq!(status_failure(200, detail), None);
        assert_eq!(status_failure(401, detail), Some(Failure::Unauthorized));
        assert_eq!(status_failure(403, detail), Some(Failure::Forbidden));
        assert!(matches!(
            status_failure(404, detail),
            Some(Failure::NotFound { .. })
        ));
        assert!(matches!(
            status_failure(502, detail),
            Some(Failure::Upstream { status: 502, .. })
        ));

        assert_eq!(
            Failure::Unauthorized.into_plugin_error().code,
            PluginErrorCode::from(codes::INVALID_API_KEY)
        );
        assert_eq!(
            Failure::Forbidden.into_plugin_error().code,
            PluginErrorCode::AuthFailed
        );
        let quota = Failure::QuotaExceeded {
            retry_after_seconds: 3_000,
        }
        .into_plugin_error();
        assert_eq!(quota.code, PluginErrorCode::from(codes::QUOTA_EXCEEDED));
        assert_eq!(quota.retry_after_seconds, Some(3_000));
        let limited = Failure::RateLimited {
            retry_after_seconds: 20,
        }
        .into_plugin_error();
        assert_eq!(limited.code, PluginErrorCode::RateLimited);
        assert_eq!(limited.retry_after_seconds, Some(20));
        assert_eq!(
            Failure::MissingApiKey.into_plugin_error().code,
            PluginErrorCode::InvalidConfig
        );
        assert_eq!(
            Failure::Unauthorized.validation_status(),
            SubtitleValidateConfigStatus::AuthFailed
        );
        assert_eq!(
            Failure::MissingApiKey.validation_status(),
            SubtitleValidateConfigStatus::InvalidConfig
        );
    }

    #[test]
    fn unsuccessful_envelopes_are_not_results() {
        assert!(matches!(
            parse_payload::<TitleResult>(br#"{"success": false, "data": []}"#),
            Err(Failure::Unsuccessful { .. })
        ));
        // A refusal keeps its meaning when the rest of it is no result.
        assert!(matches!(
            parse_payload::<TitleResult>(br#"{"success": false, "data": "Invalid query"}"#),
            Err(Failure::Unsuccessful { .. })
        ));
        assert!(matches!(
            parse_payload::<TitleResult>(br#"{"success": true, "data": "Invalid query"}"#),
            Err(Failure::InvalidResponse { .. })
        ));
        assert_eq!(parse_verdict(br#"{"success": "false"}"#), Ok(()));
        assert_eq!(parse_verdict(br#"{"data": {"count": 1}}"#), Ok(()));
        assert_eq!(parse_verdict(b"[1]"), Ok(()));
        assert!(matches!(
            parse_verdict(br#"{"success": false}"#),
            Err(Failure::Unsuccessful { .. })
        ));
        assert!(matches!(
            parse_verdict(b"<html></html>"),
            Err(Failure::InvalidResponse { .. })
        ));
        let found = parse_payload::<TitleResult>(
            br#"{"success": true, "data": [{"movieId": 7, "title": "Synthetic Harbor"}]}"#,
        )
        .expect("parses");
        assert_eq!(found.data.len(), 1);
        assert!(matches!(
            parse_payload::<TitleResult>(b"not json"),
            Err(Failure::InvalidResponse { .. })
        ));
    }

    #[test]
    fn a_repeated_member_keeps_its_last_value() {
        let found = parse_payload::<TitleResult>(
            br#"{"success":false,"success":true,"data":[{"movieId":7,"title":"Old","title":"Synthetic Harbor"}]}"#,
        )
        .expect("parses");
        assert_eq!(found.data.len(), 1);
        assert_eq!(found.data[0].title.as_deref(), Some("Synthetic Harbor"));
        assert!(matches!(
            parse_payload::<TitleResult>(br#"{"success":true,"data":[],"success":false}"#),
            Err(Failure::Unsuccessful { .. })
        ));
    }

    #[test]
    fn downloads_are_archives_named_by_their_bytes() {
        assert_eq!(archive_format(b"PK\x03\x04rest", None), "zip");
        assert_eq!(
            archive_format(b"Rar!\x1a\x07\x00rest", Some("x.zip")),
            "rar"
        );
        assert_eq!(archive_format(b"1\n00:00", Some("Synthetic.srt")), "srt");
        assert_eq!(archive_format(b"??", None), "zip");
        assert_eq!(
            content_disposition_filename("attachment; filename=\"../Synthetic.Harbor.zip\"")
                .as_deref(),
            Some("Synthetic.Harbor.zip")
        );
    }

    #[test]
    fn references_are_integer_ids() {
        assert!(is_valid_reference("12345"));
        assert!(!is_valid_reference("12/45"));
        assert!(!is_valid_reference(""));
        assert_eq!(json_id(&serde_json::json!(77)).as_deref(), Some("77"));
        assert_eq!(json_id(&serde_json::json!("78")).as_deref(), Some("78"));
        assert_eq!(json_id(&serde_json::json!(-1)), None);
    }
}
