//! Subs.ro subtitles, as a WASI Preview 2 component.
//!
//! Subs.ro's API (`https://api.subs.ro/v1.0`) takes a key from a Subs.ro
//! account in the `X-Subs-Api-Key` header. Each key has a daily quota. The
//! plugin implements `scryer:subtitle/subtitle-provider@1.2.0` with:
//!
//! * `GET /search/imdbid/{id}` (or `/search/tmdbid/{id}` when there is no
//!   IMDb id) with `language`, once per requested language;
//! * `GET /subtitle/{id}/download`, whose archive goes to Scryer as served;
//! * `GET /quota` to validate the key.

use std::collections::BTreeSet;

use scryer_plugin_pdk::held::{self, HeldBody, HeldResponse};
use scryer_plugin_pdk::json::loose::Loose;
use scryer_plugin_pdk::json::shape::ObjectOr;
use scryer_plugin_pdk::json::{content_type, describe_body};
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

const PROVIDER_TYPE: &str = "subsro";
const API_HOST: &str = "api.subs.ro";
const API_BASE: &str = "https://api.subs.ro/v1.0";
const KEY_FIELD: &str = "api_key";
const KEY_HEADER: &str = "X-Subs-Api-Key";
/// Enough of a file for [`file_format`] to recognise an archive.
const SIGNATURE_BYTES: usize = 8;
const USER_AGENT: &str = concat!("Scryer-SubsRo/", env!("CARGO_PKG_VERSION"));

const REQUEST_GATE_KEY: &str = "subsro.request-start";
const COOLDOWN_KEY: &str = "subsro.cooldown";
const REQUEST_INTERVAL_MS: u64 = 1_000;
/// The quota is daily; without a Retry-After the plugin waits this long.
const RATE_LIMIT_SECONDS: i64 = 3_600;
const MAX_RATE_LIMIT_SECONDS: i64 = 86_400;
const MAX_REFERENCE_DIGITS: usize = 12;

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
                    "Subs.ro is a catalog subtitle provider and cannot generate subtitles",
                )
                .debug("SubtitleProviderMode::Catalog advertises no generate capability")
                .build(),
            ))
        }
        PluginSubtitleCommand::Sync(_) => PluginSubtitleCommandResult::Sync(PluginResult::Err(
            plugin_error(
                PluginErrorCode::Unsupported,
                "Subs.ro cannot align subtitles",
            )
            .debug("SubtitleCapabilities::sync is None for this provider")
            .build(),
        )),
        PluginSubtitleCommand::Cleanup(_) => {
            PluginSubtitleCommandResult::Cleanup(PluginResult::Err(
                plugin_error(
                    PluginErrorCode::Unsupported,
                    "Subs.ro cannot repair subtitles",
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
        name: "Subs.ro".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        sdk_version: SDK_VERSION.to_string(),
        sdk_constraint: current_sdk_constraint(),
        socket_permissions: vec![],
        settings: vec![],
        provider: ProviderDescriptor::Subtitle(SubtitleDescriptor {
            provider_type: PROVIDER_TYPE.to_string(),
            provider_aliases: vec![],
            config_fields: vec![ConfigFieldDef {
                key: KEY_FIELD.to_string(),
                label: "Subs.ro API Key".to_string(),
                field_type: ConfigFieldType::Password,
                required: true,
                default_value: None,
                value_source: ConfigFieldValueSource::User,
                role: None,
                host_binding: None,
                options: vec![],
                help_text: Some("API key from your Subs.ro account.".to_string()),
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
                recommended_facets: vec![
                    "movie".to_string(),
                    "series".to_string(),
                    "anime".to_string(),
                ],
                supports_hash_lookup: false,
                supports_forced: false,
                supports_hearing_impaired: false,
                supports_ai_translated: false,
                supports_machine_translated: false,
                supported_languages: LANGUAGES
                    .iter()
                    .map(|(scryer, _)| (*scryer).to_string())
                    .collect(),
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
    MissingKey,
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
    InvalidKey,
    RateLimited {
        retry_after_seconds: i64,
    },
    NotFound {
        detail: String,
    },
    BadRequest {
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
    InvalidResponse {
        detail: String,
    },
    InvalidReference,
}

impl Failure {
    fn into_plugin_error(self) -> PluginError {
        match self {
            Self::MissingKey => plugin_error(
                PluginErrorCode::InvalidConfig,
                "A Subs.ro API key is required.",
            )
            .build(),
            Self::Transport { tls: true, detail } => plugin_error(
                codes::TLS_ERROR,
                "A secure connection to Subs.ro could not be established.",
            )
            .debug(detail)
            .build(),
            Self::Transport { tls: false, detail } => plugin_error(
                PluginErrorCode::UpstreamUnavailable,
                "Subs.ro could not be reached.",
            )
            .debug(detail)
            .build(),
            Self::NotFetched { code, detail } => {
                plugin_error(code, "The Subs.ro file could not be fetched.")
                    .debug(detail)
                    .build()
            }
            Self::InvalidKey => {
                plugin_error(codes::INVALID_API_KEY, "Subs.ro rejected the API key.").build()
            }
            Self::RateLimited {
                retry_after_seconds,
            } => plugin_error(
                codes::QUOTA_EXCEEDED,
                "The Subs.ro request quota is used up for now.",
            )
            .retry_after_seconds(retry_after_seconds)
            .build(),
            Self::NotFound { detail } => plugin_error(
                codes::ITEM_NOT_FOUND,
                "The Subs.ro subtitle no longer exists.",
            )
            .debug(detail)
            .build(),
            Self::BadRequest { detail } => plugin_error(
                PluginErrorCode::Temporary,
                "Subs.ro could not complete the request.",
            )
            .debug(detail)
            .build(),
            Self::Upstream { status, detail } => plugin_error(
                PluginErrorCode::UpstreamUnavailable,
                "Subs.ro answered with a server error.",
            )
            .debug(format!("HTTP {status}: {detail}"))
            .build(),
            Self::UnexpectedStatus { status, detail } => plugin_error(
                PluginErrorCode::Temporary,
                "The Subs.ro request could not be completed.",
            )
            .debug(format!("HTTP {status}: {detail}"))
            .build(),
            Self::InvalidResponse { detail } => plugin_error(
                codes::INVALID_RESPONSE,
                "Subs.ro returned a response Scryer could not read.",
            )
            .debug(detail)
            .build(),
            Self::InvalidReference => plugin_error(
                codes::ITEM_NOT_FOUND,
                "The Subs.ro subtitle reference is not valid.",
            )
            .build(),
        }
    }

    fn validation_status(&self) -> SubtitleValidateConfigStatus {
        match self {
            Self::MissingKey => SubtitleValidateConfigStatus::InvalidConfig,
            Self::InvalidKey => SubtitleValidateConfigStatus::AuthFailed,
            Self::RateLimited { .. } => SubtitleValidateConfigStatus::RateLimited,
            Self::Transport { .. } | Self::NotFetched { .. } | Self::Upstream { .. } => {
                SubtitleValidateConfigStatus::Unreachable
            }
            Self::NotFound { .. }
            | Self::BadRequest { .. }
            | Self::UnexpectedStatus { .. }
            | Self::InvalidResponse { .. }
            | Self::InvalidReference => SubtitleValidateConfigStatus::Unsupported,
        }
    }

    fn retry_after_seconds(&self) -> Option<i64> {
        match self {
            Self::RateLimited {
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
        Ok(key) => get_json::<ObjectOr<StatusOnly>>(&key, &format!("{API_BASE}/quota"))
            .await
            .map(|_| ()),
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
    match config::get(KEY_FIELD) {
        Ok(Some(value)) if !value.trim().is_empty() => Ok(value.trim().to_string()),
        _ => Err(Failure::MissingKey),
    }
}

// ---------------------------------------------------------------------------
// Search
// ---------------------------------------------------------------------------

/// An answer whose body repeats the HTTP status.
trait StatusAnswer: serde::de::DeserializeOwned {
    fn body_status(&self) -> Option<u16>;
}

/// Any answer, read for its `status` alone.
#[derive(Debug, PartialEq, Eq, Deserialize)]
struct StatusOnly {
    #[serde(default, deserialize_with = "loose_status")]
    status: Option<u16>,
}

impl StatusAnswer for ObjectOr<StatusOnly> {
    fn body_status(&self) -> Option<u16> {
        match self {
            Self::Object(answer) => answer.status,
            Self::Other => None,
        }
    }
}

/// The body's `status` when it is a number that can be an HTTP status.
fn loose_status<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<u16>, D::Error> {
    Loose::deserialize(deserializer).map(|value| {
        value
            .as_number()
            .and_then(serde_json::Number::as_u64)
            .and_then(|status| u16::try_from(status).ok())
    })
}

#[derive(Debug, Default, Deserialize)]
struct SearchDto {
    #[serde(default, deserialize_with = "loose_status")]
    status: Option<u16>,
    #[serde(default)]
    items: Vec<ItemDto>,
}

impl StatusAnswer for SearchDto {
    fn body_status(&self) -> Option<u16> {
        self.status
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
struct ItemDto {
    #[serde(default)]
    id: Option<serde_json::Value>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    translator: Option<String>,
    #[serde(default, rename = "type")]
    kind: Option<String>,
}

/// Where a lookup id comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Lookup {
    Imdb(String),
    Tmdb(String),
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
            (Some(season), Some(episode)) if season >= 0 && episode > 0 => {
                Some((season.unsigned_abs(), episode.unsigned_abs()))
            }
            _ => return Ok(Vec::new()),
        },
        SubtitleQueryMediaKind::Movie => None,
    };
    let Some(lookup) = lookup(request) else {
        return Ok(Vec::new());
    };
    let path = match &lookup {
        Lookup::Imdb(id) => format!("imdbid/{id}"),
        Lookup::Tmdb(id) => format!("tmdbid/{id}"),
    };
    let identity = identity_hint(&lookup, request.media_kind);
    let mut candidates = Vec::new();
    for language in languages {
        let url = format!(
            "{API_BASE}/search/{path}?language={}",
            subsro_language(language)
        );
        let items = match get_json::<SearchDto>(&key, &url).await {
            Ok(dto) => dto.items,
            Err(Failure::NotFound { .. }) => Vec::new(),
            Err(failure) => return Err(failure),
        };
        candidates.extend(to_candidates(&items, language, episode, &identity));
    }
    Ok(candidates)
}

/// The IMDb id (digits only, as Subs.ro stores it) of the movie or series,
/// or else its TMDB id.
fn lookup(request: &SubtitlePluginSearchRequest) -> Option<Lookup> {
    let imdb = match request.media_kind {
        SubtitleQueryMediaKind::Episode => request.series_imdb_id.as_deref(),
        SubtitleQueryMediaKind::Movie => request.imdb_id.as_deref(),
    }
    .and_then(|raw| {
        let digits = raw.trim().trim_start_matches("tt");
        (!digits.is_empty() && digits.len() <= 10 && digits.bytes().all(|b| b.is_ascii_digit()))
            .then(|| digits.to_string())
    });
    if let Some(imdb) = imdb {
        return Some(Lookup::Imdb(imdb));
    }
    // The title's TMDB id is listed first: for an episode, that is the series.
    request
        .external_ids
        .get("tmdb")
        .and_then(|ids| ids.first())
        .map(|id| id.trim().to_string())
        .filter(|id| !id.is_empty() && id.len() <= 10 && id.bytes().all(|b| b.is_ascii_digit()))
        .map(Lookup::Tmdb)
}

/// The hint that states the id the search was made by: every answer to an
/// id search is that movie or series.
fn identity_hint(lookup: &Lookup, media_kind: SubtitleQueryMediaKind) -> SubtitleMatchHint {
    match lookup {
        Lookup::Imdb(digits) => SubtitleMatchHint {
            kind: match media_kind {
                SubtitleQueryMediaKind::Episode => SubtitleMatchHintKind::SeriesImdbId,
                SubtitleQueryMediaKind::Movie => SubtitleMatchHintKind::ImdbId,
            },
            value: Some(format!("tt{digits}")),
        },
        Lookup::Tmdb(id) => SubtitleMatchHint {
            kind: SubtitleMatchHintKind::ExternalId,
            value: Some(format!("tmdb:{id}")),
        },
    }
}

fn to_candidates(
    items: &[ItemDto],
    language: &'static str,
    episode: Option<(u32, u32)>,
    identity: &SubtitleMatchHint,
) -> Vec<SubtitlePluginCandidate> {
    let mut seen = BTreeSet::new();
    let mut candidates = Vec::new();
    for item in items {
        let Some(reference) = item.id.as_ref().and_then(json_id) else {
            continue;
        };
        let title = item.title.as_deref().map(str::trim).unwrap_or_default();
        let description = item
            .description
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty());
        let mut season_episode_hint = None;
        if let Some((season, number)) = episode {
            if item
                .kind
                .as_deref()
                .is_some_and(|kind| kind.eq_ignore_ascii_case("movie"))
            {
                continue;
            }
            let found = season_of(title).or_else(|| description.and_then(season_of));
            let found_episode = description.and_then(episode_of);
            match &found {
                Some((found_season, _)) if *found_season != season => continue,
                // A title that names episodes names this one or others.
                Some((_, found_numbers))
                    if !found_numbers.is_empty() && !found_numbers.contains(&number) =>
                {
                    continue;
                }
                _ => {}
            }
            if let Some((found_season, found_numbers)) = &found_episode
                && (*found_season != season || !found_numbers.contains(&number))
            {
                continue;
            }
            if found.is_some() || found_episode.is_some() {
                season_episode_hint = Some(format!("S{season:02}E{number:02}"));
            }
        }
        if !seen.insert(reference.clone()) {
            continue;
        }
        let mut match_hints = vec![
            SubtitleMatchHint {
                kind: SubtitleMatchHintKind::Language,
                value: Some(language.to_string()),
            },
            identity.clone(),
        ];
        if !title.is_empty() {
            match_hints.push(SubtitleMatchHint {
                kind: SubtitleMatchHintKind::Title,
                value: Some(title.to_string()),
            });
        }
        if let Some(value) = season_episode_hint {
            match_hints.push(SubtitleMatchHint {
                kind: SubtitleMatchHintKind::SeasonEpisode,
                value: Some(value),
            });
        }
        if let Some(description) = description {
            match_hints.push(SubtitleMatchHint {
                kind: SubtitleMatchHintKind::Release,
                value: Some(description.to_string()),
            });
        }
        candidates.push(SubtitlePluginCandidate {
            provider_file_id: reference,
            language: language.to_string(),
            release_info: description.map(str::to_string),
            hearing_impaired: false,
            forced: false,
            ai_translated: false,
            machine_translated: false,
            uploader: item
                .translator
                .as_deref()
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_string),
            download_count: None,
            match_hints,
        });
    }
    candidates
}

/// The season a Romanian or scene title names, with the episodes it names
/// if any: `S02E07` and `S02E07E08` first, then `Sezonul 2`, `Sezon 2` or
/// `S02`, which name none.
fn season_of(text: &str) -> Option<(u32, Vec<u32>)> {
    if let Some(found) = episode_of(text) {
        return Some(found);
    }
    let lower = text.to_lowercase();
    for marker in ["sezonul", "sezon"] {
        if let Some(index) = lower.find(marker) {
            let rest = lower[index + marker.len()..].trim_start();
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            if (1..=2).contains(&digits.len()) {
                return digits.parse().ok().map(|season| (season, Vec::new()));
            }
        }
    }
    scene_season(text).map(|season| (season, Vec::new()))
}

/// The season and every episode the first `SxxEyy`, `SxxEyyEzz` or
/// `SxxEyy-Ezz` in a release name names.
fn episode_of(text: &str) -> Option<(u32, Vec<u32>)> {
    scene_markers(text).find(|(_, episodes)| !episodes.is_empty())
}

/// A standalone `Sxx` in a release name, as a season pack names its season.
fn scene_season(text: &str) -> Option<u32> {
    scene_markers(text).find_map(|(season, episodes)| episodes.is_empty().then_some(season))
}

/// Every `Sxx` or `SxxEyy` that starts a word, in order, with the episodes
/// it names (`SxxEyyEzz` and `SxxEyy-Ezz` name each). A bare `Sxx` must also
/// end the word, so `S2000` or `Sxxabc` is no marker.
fn scene_markers(text: &str) -> impl Iterator<Item = (u32, Vec<u32>)> {
    let chars: Vec<char> = text.to_lowercase().chars().collect();
    let mut found = Vec::new();
    for index in 0..chars.len() {
        if chars[index] != 's' || (index > 0 && chars[index - 1].is_ascii_alphanumeric()) {
            continue;
        }
        let number = |start: usize| {
            let end = chars[start..]
                .iter()
                .position(|ch| !ch.is_ascii_digit())
                .map_or(chars.len(), |offset| start + offset);
            let digits: String = chars[start..end].iter().collect();
            ((1..=3).contains(&digits.len()))
                .then(|| digits.parse::<u32>().ok())
                .flatten()
                .map(|value| (value, end))
        };
        if let Some((season, end)) = number(index + 1) {
            if chars.get(end) == Some(&'e') {
                if let Some((episode, mut after)) = number(end + 1) {
                    let mut episodes = vec![episode];
                    loop {
                        let next = match chars.get(after) {
                            Some('e') => after + 1,
                            Some('-') if chars.get(after + 1) == Some(&'e') => after + 2,
                            _ => break,
                        };
                        let Some((more, end)) = number(next) else {
                            break;
                        };
                        episodes.push(more);
                        after = end;
                    }
                    found.push((season, episodes));
                }
            } else if chars.get(end).is_none_or(|ch| !ch.is_alphanumeric()) {
                found.push((season, Vec::new()));
            }
        }
    }
    found.into_iter()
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
    let response = fetch_file(&key, &format!("{API_BASE}/subtitle/{reference}/download")).await?;
    if let Some(failure) = http_failure(
        response.status,
        response.header("content-type"),
        usize::try_from(response.body.len()).unwrap_or(usize::MAX),
    ) {
        return Err(failure);
    }
    if response.body.is_empty() {
        return Err(Failure::NotFound {
            detail: "empty file".to_string(),
        });
    }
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
    let format = file_format(&start, filename.as_deref());
    let filename = filename.unwrap_or_else(|| format!("subsro-{reference}.{format}"));
    Ok(SubtitlePluginDownloadResponse {
        content_base64: String::new(),
        held_content: Some(response.body.into_reply()),
        format: format.to_string(),
        filename: Some(filename),
        content_type,
    })
}

fn content_disposition_filename(value: &str) -> Option<String> {
    let name = value.split(';').map(str::trim).find_map(|part| {
        let (key, value) = part.split_once('=')?;
        key.trim()
            .eq_ignore_ascii_case("filename")
            .then(|| value.trim().trim_matches('"').to_string())
    })?;
    let name = name.rsplit(['/', '\\']).next().unwrap_or_default().trim();
    (!name.is_empty() && name != "." && name != "..").then(|| name.to_string())
}

fn file_format(body: &[u8], filename: Option<&str>) -> &'static str {
    if body.starts_with(b"PK\x03\x04") || body.starts_with(b"PK\x05\x06") {
        return "zip";
    }
    if body.starts_with(b"Rar!\x1a\x07") {
        return "rar";
    }
    if body.starts_with(b"7z\xbc\xaf\x27\x1c") {
        return "7z";
    }
    match filename
        .and_then(|name| name.rsplit_once('.'))
        .map(|(_, extension)| extension.to_ascii_lowercase())
        .as_deref()
    {
        Some("ass") => "ass",
        Some("ssa") => "ssa",
        Some("vtt") => "vtt",
        Some("sub") => "sub",
        _ => "srt",
    }
}

// ---------------------------------------------------------------------------
// HTTP and pacing
// ---------------------------------------------------------------------------

fn get_request(key: &str, url: &str) -> HttpRequest {
    HttpRequest::new(url)
        .with_method("GET")
        .with_header("Accept", "application/json, */*")
        .with_header("User-Agent", USER_AGENT)
        .with_header(KEY_HEADER, key)
}

/// Fetch a file and leave it on the host.
async fn fetch_file(key: &str, url: &str) -> Result<HeldResponse, Failure> {
    pace().await?;
    let response = held::http(&get_request(key, url), HeldBody::new(), None)
        .await
        .map_err(not_held)?;
    if response.status == 429 {
        return Err(rate_limited(response.header("retry-after")));
    }
    Ok(response)
}

fn not_held(error: impl Into<scryer_plugin_pdk::Error>) -> Failure {
    let error = error.into();
    let detail = error.to_string();
    match scryer_plugin_pdk::error::plugin_error_from(&error).code {
        PluginErrorCode::UpstreamUnavailable => Failure::Transport { tls: false, detail },
        code => Failure::NotFetched { code, detail },
    }
}

async fn send(key: &str, url: &str) -> Result<HttpResponse, Failure> {
    pace().await?;
    let response = http::request::<Vec<u8>>(&get_request(key, url), None).map_err(|error| {
        let tls = scryer_plugin_pdk::error::plugin_error_from(&error).code
            == PluginErrorCode::from(codes::TLS_ERROR);
        Failure::Transport {
            tls,
            detail: error.to_string(),
        }
    })?;
    if response.status_code() == 429 {
        return Err(rate_limited(response.header("retry-after")));
    }
    Ok(response)
}

/// Starts the cooldown the server asked for.
fn rate_limited(header: Option<&str>) -> Failure {
    let seconds = retry_after(header);
    runtime::CooldownGate::new(COOLDOWN_KEY)
        .defer_for(u64::try_from(seconds).unwrap_or(0).saturating_mul(1_000));
    Failure::RateLimited {
        retry_after_seconds: seconds,
    }
}

fn retry_after(header: Option<&str>) -> i64 {
    header
        .and_then(|value| value.trim().parse::<i64>().ok())
        .filter(|seconds| *seconds > 0)
        .unwrap_or(RATE_LIMIT_SECONDS)
        .min(MAX_RATE_LIMIT_SECONDS)
}

async fn pace() -> Result<(), Failure> {
    let deferred = |wait: runtime::DeadlineExceeded| Failure::RateLimited {
        retry_after_seconds: i64::try_from(wait.retry_after_ms.div_ceil(1_000))
            .unwrap_or(MAX_RATE_LIMIT_SECONDS)
            .max(1),
    };
    runtime::CooldownGate::new(COOLDOWN_KEY)
        .wait()
        .await
        .map_err(deferred)?;
    runtime::StartRateGate::new(REQUEST_GATE_KEY, 1, REQUEST_INTERVAL_MS)
        .acquire()
        .await
        .map_err(deferred)
}

async fn get_json<T: StatusAnswer>(key: &str, url: &str) -> Result<T, Failure> {
    let response = send(key, url).await?;
    parse_json(
        response.status_code(),
        content_type(response.headers()),
        response.body_bytes(),
    )
}

fn parse_json<T: StatusAnswer>(
    status: u16,
    media_type: Option<&str>,
    body: &[u8],
) -> Result<T, Failure> {
    if let Some(failure) = http_failure(status, media_type, body.len()) {
        return Err(failure);
    }
    let answer = scryer_plugin_pdk::json::from_slice_last_wins::<T>(body).map_err(|error| {
        // An error answer need not have the shape of a result; its status
        // still says what went wrong.
        match scryer_plugin_pdk::json::from_slice_last_wins::<ObjectOr<StatusOnly>>(body) {
            Ok(answer) => (answer.body_status(), error.to_string()),
            Err(_) => (None, error.to_string()),
        }
    });
    // The body repeats the HTTP status; a 200 that says otherwise is read by
    // its own status.
    let inner = match &answer {
        Ok(answer) => answer.body_status(),
        Err((status, _)) => *status,
    };
    if let Some(failure) = inner.and_then(|inner| http_failure(inner, media_type, body.len())) {
        return Err(failure);
    }
    answer.map_err(|(_, detail)| Failure::InvalidResponse { detail })
}

fn http_failure(status: u16, media_type: Option<&str>, length: usize) -> Option<Failure> {
    let detail = || describe_body(media_type, length);
    match status {
        200..=299 => None,
        401 | 403 => Some(Failure::InvalidKey),
        400 => Some(Failure::BadRequest { detail: detail() }),
        404 | 410 => Some(Failure::NotFound { detail: detail() }),
        429 => Some(Failure::RateLimited {
            retry_after_seconds: RATE_LIMIT_SECONDS,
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

// ---------------------------------------------------------------------------
// Identifiers and languages
// ---------------------------------------------------------------------------

fn is_valid_reference(id: &str) -> bool {
    !id.is_empty() && id.len() <= MAX_REFERENCE_DIGITS && id.bytes().all(|b| b.is_ascii_digit())
}

fn json_id(value: &serde_json::Value) -> Option<String> {
    let id = match value {
        serde_json::Value::Number(number) => number.as_u64()?.to_string(),
        serde_json::Value::String(text) => text.trim().to_string(),
        _ => return None,
    };
    is_valid_reference(&id).then_some(id)
}

/// Scryer's code and the Subs.ro `language` value.
const LANGUAGES: &[(&str, &str)] = &[
    ("ron", "ro"),
    ("eng", "en"),
    ("ita", "ita"),
    ("fra", "fra"),
    ("deu", "ger"),
    ("hun", "ung"),
    ("ell", "gre"),
    ("por", "por"),
    ("spa", "spa"),
];

fn subsro_language(scryer: &str) -> &'static str {
    LANGUAGES
        .iter()
        .find(|(code, _)| *code == scryer)
        .map_or("en", |(_, value)| *value)
}

fn requested_languages(request: &SubtitlePluginSearchRequest) -> Vec<&'static str> {
    let mut seen = BTreeSet::new();
    request
        .languages
        .iter()
        .filter_map(
            |code| match code.trim().replace('_', "-").to_ascii_lowercase().as_str() {
                "ro" | "ron" | "rum" | "ro-ro" => Some("ron"),
                "en" | "eng" | "en-us" | "en-gb" => Some("eng"),
                "it" | "ita" => Some("ita"),
                "fr" | "fra" | "fre" => Some("fra"),
                "de" | "deu" | "ger" => Some("deu"),
                "hu" | "hun" => Some("hun"),
                "el" | "ell" | "gre" => Some("ell"),
                "pt" | "por" | "pt-pt" => Some("por"),
                "es" | "spa" => Some("spa"),
                _ => None,
            },
        )
        .filter(|code| seen.insert(*code))
        .collect()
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
            imdb_id: Some("tt7000001".to_string()),
            series_imdb_id: Some("tt7000002".to_string()),
            title: "Synthetic Harbor".to_string(),
            title_aliases: vec![],
            title_candidates: vec![],
            year: Some(2011),
            season: Some(2),
            episode: Some(7),
            absolute_episode: None,
            community_entry: None,
            external_ids: Default::default(),
            languages: vec!["ro".to_string(), "eng".to_string(), "ja".to_string()],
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

    /// A `/search` answer in the documented shape, with synthetic values.
    const SEARCH_FIXTURE: &str = r#"{
        "status": 200, "meta": {"requestId": "synthetic"}, "count": 5,
        "items": [
            {"id": 800001, "title": "Synthetic Harbor - Sezonul 2", "year": 2011, "type": "series",
             "description": "Synthetic.Harbor.S02E07.1080p.WEB", "translator": "SyntheticSubs",
             "downloadLink": "https://subs.ro/subtitrare/descarca/800001"},
            {"id": "800002", "title": "Synthetic Harbor - Sezonul 2", "type": "series",
             "description": "Synthetic.Harbor.S02.Complete"},
            {"id": 800003, "title": "Synthetic Harbor - Sezonul 3", "type": "series"},
            {"id": 800004, "title": "Synthetic Harbor - Sezonul 2", "type": "series",
             "description": "Synthetic.Harbor.S02E08.720p"},
            {"id": 800005, "title": "Synthetic Harbor", "type": "movie"},
            {"title": "Synthetic Harbor - Sezonul 2", "type": "series"}
        ]
    }"#;

    #[test]
    fn descriptor_asks_for_a_key() {
        let ProviderDescriptor::Subtitle(subtitle) = descriptor().provider else {
            panic!("a subtitle descriptor");
        };
        assert_eq!(subtitle.provider_type, "subsro");
        assert_eq!(subtitle.config_fields[0].key, "api_key");
        assert_eq!(subtitle.allowed_hosts, vec!["api.subs.ro".to_string()]);
    }

    #[test]
    fn lookups_prefer_imdb_then_tmdb() {
        assert_eq!(
            lookup(&request(SubtitleQueryMediaKind::Episode)),
            Some(Lookup::Imdb("7000002".to_string()))
        );
        assert_eq!(
            lookup(&request(SubtitleQueryMediaKind::Movie)),
            Some(Lookup::Imdb("7000001".to_string()))
        );
        let mut tmdb_only = request(SubtitleQueryMediaKind::Movie);
        tmdb_only.imdb_id = None;
        tmdb_only.external_ids.insert(
            "tmdb".to_string(),
            vec!["55001".to_string(), "55002".to_string()],
        );
        assert_eq!(lookup(&tmdb_only), Some(Lookup::Tmdb("55001".to_string())));
        tmdb_only.external_ids.clear();
        assert_eq!(lookup(&tmdb_only), None);
    }

    #[test]
    fn languages_map_to_subsro_values() {
        let languages = requested_languages(&request(SubtitleQueryMediaKind::Movie));
        assert_eq!(languages, vec!["ron", "eng"]);
        assert_eq!(subsro_language("ron"), "ro");
        assert_eq!(subsro_language("deu"), "ger");
        assert_eq!(subsro_language("hun"), "ung");
    }

    #[test]
    fn episode_results_keep_the_season_and_episode() {
        let dto: SearchDto = parse_json(200, None, SEARCH_FIXTURE.as_bytes()).expect("parses");
        let series = identity_hint(
            &Lookup::Imdb("7000002".to_string()),
            SubtitleQueryMediaKind::Episode,
        );
        let candidates = to_candidates(&dto.items, "ron", Some((2, 7)), &series);
        assert!(candidates.iter().all(|candidate| {
            candidate.match_hints.iter().any(|hint| {
                hint.kind == SubtitleMatchHintKind::SeriesImdbId
                    && hint.value.as_deref() == Some("tt7000002")
            })
        }));
        let ids: Vec<_> = candidates
            .iter()
            .map(|c| c.provider_file_id.as_str())
            .collect();
        assert_eq!(ids, vec!["800001", "800002"]);
        assert_eq!(candidates[0].uploader.as_deref(), Some("SyntheticSubs"));
        assert_eq!(
            candidates[0].release_info.as_deref(),
            Some("Synthetic.Harbor.S02E07.1080p.WEB")
        );
        let movie = identity_hint(
            &Lookup::Tmdb("55001".to_string()),
            SubtitleQueryMediaKind::Movie,
        );
        let movies = to_candidates(&dto.items, "eng", None, &movie);
        assert_eq!(movies.len(), 5);
        assert!(movies[0].match_hints.iter().any(|hint| {
            hint.kind == SubtitleMatchHintKind::ExternalId
                && hint.value.as_deref() == Some("tmdb:55001")
        }));
    }

    #[test]
    fn a_title_naming_another_episode_is_dropped() {
        let item = |id: u32, title: &str| ItemDto {
            id: Some(serde_json::json!(id)),
            title: Some(title.to_string()),
            description: None,
            translator: None,
            kind: None,
        };
        let items = vec![
            item(810001, "Synthetic Harbor S02E08"),
            item(810002, "Synthetic Harbor S02E07"),
            item(810003, "Synthetic Harbor - Sezonul 2"),
            item(810004, "Synthetic.Harbor.S03.Complete"),
            item(810005, "Synthetic Harbor - Sezonul 2 - S02E08"),
            item(810006, "Synthetic.Harbor.S02E06E07"),
            item(810007, "Synthetic.Harbor.S02E06-E07"),
            item(810008, "Synthetic.Harbor.S02E08E09"),
        ];
        let series = identity_hint(
            &Lookup::Imdb("7000002".to_string()),
            SubtitleQueryMediaKind::Episode,
        );
        let ids: Vec<String> = to_candidates(&items, "ron", Some((2, 7)), &series)
            .into_iter()
            .map(|candidate| candidate.provider_file_id)
            .collect();
        assert_eq!(ids, vec!["810002", "810003", "810006", "810007"]);
    }

    #[test]
    fn seasons_and_episodes_come_from_titles_and_releases() {
        assert_eq!(season_of("Serial - Sezonul 3"), Some((3, vec![])));
        assert_eq!(season_of("Serial sezon 12"), Some((12, vec![])));
        assert_eq!(season_of("Serial.S02E07.WEB"), Some((2, vec![7])));
        assert_eq!(season_of("Film 2011"), None);
        assert_eq!(
            season_of("Synthetic.Harbor.S03.Complete"),
            Some((3, vec![]))
        );
        assert_eq!(season_of("Synthetic Harbor S2"), Some((2, vec![])));
        assert_eq!(season_of("Synthetic.Harbor.S03.S03E04"), Some((3, vec![4])));
        assert_eq!(season_of("Synthetic.S2000.Harbor"), None);
        assert_eq!(season_of("Synthetic.S03x.Harbor"), None);
        assert_eq!(episode_of("x.S01E10.y"), Some((1, vec![10])));
        assert_eq!(episode_of("Mass01E10"), None);
        assert_eq!(episode_of("Harbor.S02E07E08.WEB"), Some((2, vec![7, 8])));
        assert_eq!(episode_of("Harbor.S02E07-E08.WEB"), Some((2, vec![7, 8])));
        assert_eq!(episode_of("Harbor.S02E07-1080p"), Some((2, vec![7])));
        assert_eq!(
            season_of("Synthetic Harbor - Sezonul 2 - S02E08"),
            Some((2, vec![8]))
        );
    }

    #[test]
    fn a_repeated_member_keeps_its_last_value() {
        let found = parse_json::<SearchDto>(
            200, None,
            br#"{"status":401,"items":[{"id":1,"title":"Old","title":"Synthetic Harbor"}],"status":200}"#,
        )
        .expect("parses");
        assert_eq!(found.items.len(), 1);
        assert_eq!(found.items[0].title.as_deref(), Some("Synthetic Harbor"));
        assert!(matches!(
            parse_json::<SearchDto>(200, None, br#"{"status":200,"items":"none","status":401}"#),
            Err(Failure::InvalidKey)
        ));
    }

    #[test]
    fn statuses_decide_the_failure() {
        assert_eq!(
            parse_json::<ObjectOr<StatusOnly>>(
                401,
                None,
                br#"{"message":"Missing API key","status":401}"#
            ),
            Err(Failure::InvalidKey)
        );
        assert_eq!(
            parse_json::<ObjectOr<StatusOnly>>(200, None, br#"{"message":"x","status":429}"#),
            Err(Failure::RateLimited {
                retry_after_seconds: RATE_LIMIT_SECONDS
            })
        );
        assert!(matches!(
            parse_json::<ObjectOr<StatusOnly>>(400, None, br#"{"status":400}"#),
            Err(Failure::BadRequest { .. })
        ));
        assert_eq!(
            parse_json::<ObjectOr<StatusOnly>>(502, Some("text/html"), b"<html></html>"),
            Err(Failure::Upstream {
                status: 502,
                detail: "content type text/html, 13 bytes".to_string()
            })
        );
        assert!(matches!(
            parse_json::<ObjectOr<StatusOnly>>(200, None, b"nope"),
            Err(Failure::InvalidResponse { .. })
        ));
        assert!(matches!(
            parse_json::<SearchDto>(200, None, br#"{"items":"none","status":429}"#),
            Err(Failure::RateLimited { .. })
        ));
        assert!(matches!(
            parse_json::<SearchDto>(200, None, br#"{"items":[],"status":401}"#),
            Err(Failure::InvalidKey)
        ));
        assert!(matches!(
            parse_json::<SearchDto>(200, None, br#"{"items":"none","status":200}"#),
            Err(Failure::InvalidResponse { .. })
        ));
        assert!(
            parse_json::<SearchDto>(200, None, br#"{"items":[],"status":"ok"}"#)
                .expect("parses")
                .items
                .is_empty()
        );
        assert_eq!(retry_after(Some("120")), 120);
        assert_eq!(retry_after(Some("soon")), RATE_LIMIT_SECONDS);
        assert_eq!(retry_after(Some("999999")), MAX_RATE_LIMIT_SECONDS);
    }

    #[test]
    fn failures_reach_the_host_as_codes() {
        assert_eq!(
            Failure::InvalidKey.into_plugin_error().code,
            PluginErrorCode::from(codes::INVALID_API_KEY)
        );
        let quota = Failure::RateLimited {
            retry_after_seconds: 60,
        }
        .into_plugin_error();
        assert_eq!(quota.code, PluginErrorCode::from(codes::QUOTA_EXCEEDED));
        assert_eq!(quota.retry_after_seconds, Some(60));
        assert_eq!(
            Failure::InvalidKey.validation_status(),
            SubtitleValidateConfigStatus::AuthFailed
        );
    }

    #[test]
    fn downloads_name_and_classify_the_file() {
        assert_eq!(
            content_disposition_filename(r#"attachment; filename="synthetic.zip""#).as_deref(),
            Some("synthetic.zip")
        );
        assert_eq!(file_format(b"PK\x03\x04", None), "zip");
        assert_eq!(file_format(b"Rar!\x1a\x07\x00", None), "rar");
        assert!(is_valid_reference("800001"));
        assert!(!is_valid_reference("80/01"));
    }
}
