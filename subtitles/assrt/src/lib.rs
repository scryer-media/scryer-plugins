//! Assrt (射手网 successor) subtitles, as a WASI Preview 2 component.
//!
//! Assrt's API (<https://assrt.net/api/doc>) takes a token from an Assrt
//! account, sent here as `Authorization: Bearer`. The plugin implements
//! `scryer:subtitle/subtitle-provider@1.2.0` with:
//!
//! * `GET https://api.assrt.net/v1/sub/search` with `q` and `is_file=1`,
//!   which lists subtitles for a title plus `SxxEyy` or year;
//! * `GET /v1/sub/detail?id=` for the chosen subtitle's time-limited
//!   download link, which is fetched straight away and handed to Scryer as
//!   served, archive or single file;
//! * `GET /v1/user/quota` to validate the token.
//!
//! Every answer carries a numeric `status`, zero on success. The plugin
//! decides from those numbers and from HTTP statuses, never from `errmsg`.
//! The default quota is 20 requests a minute per token and address; the
//! plugin paces to the rate configured, 20 unless raised.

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

const PROVIDER_TYPE: &str = "assrt";
const API_HOST: &str = "api.assrt.net";
/// Assrt's download links point at its own file hosts.
const FILE_HOSTS: &str = "*.assrt.net";
const API_BASE: &str = "https://api.assrt.net/v1";
const TOKEN_FIELD: &str = "api_token";
const RATE_FIELD: &str = "requests_per_minute";
/// Enough of a file for [`file_format`] to recognise an archive.
const SIGNATURE_BYTES: usize = 8;
const USER_AGENT: &str = concat!("Scryer-Assrt/", env!("CARGO_PKG_VERSION"));

/// Assrt's default quota per token and address.
const DEFAULT_REQUESTS_PER_MINUTE: u64 = 20;
const MAX_REQUESTS_PER_MINUTE: u64 = 600;
const REQUEST_GATE_KEY: &str = "assrt.request-start";
const COOLDOWN_KEY: &str = "assrt.cooldown";
/// The cooldown after Assrt says the quota is spent: one quota minute.
const QUOTA_COOLDOWN_SECONDS: i64 = 60;
const MAX_RATE_LIMIT_SECONDS: i64 = 3_600;

/// Assrt refuses search strings shorter than this.
const MIN_QUERY_CHARS: usize = 3;
/// Titles tried for one search at most, main title first.
const MAX_TITLES: usize = 3;
const MAX_REFERENCE_CHARS: usize = 12;

/// Assrt `status` values this plugin acts on.
mod status {
    /// The search keyword is shorter than three characters.
    pub const KEYWORD_TOO_SHORT: i64 = 101;
    pub const INVALID_TOKEN: i64 = 20001;
    pub const SUBTITLE_NOT_FOUND: i64 = 20900;
    /// The request quota is spent.
    pub const QUOTA_EXCEEDED: i64 = 30900;
}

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
                    "Assrt is a catalog subtitle provider and cannot generate subtitles",
                )
                .debug("SubtitleProviderMode::Catalog advertises no generate capability")
                .build(),
            ))
        }
        PluginSubtitleCommand::Sync(_) => PluginSubtitleCommandResult::Sync(PluginResult::Err(
            plugin_error(PluginErrorCode::Unsupported, "Assrt cannot align subtitles")
                .debug("SubtitleCapabilities::sync is None for this provider")
                .build(),
        )),
        PluginSubtitleCommand::Cleanup(_) => {
            PluginSubtitleCommandResult::Cleanup(PluginResult::Err(
                plugin_error(
                    PluginErrorCode::Unsupported,
                    "Assrt cannot repair subtitles",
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
        name: "Assrt".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        sdk_version: SDK_VERSION.to_string(),
        sdk_constraint: current_sdk_constraint(),
        socket_permissions: vec![],
        settings: vec![],
        provider: ProviderDescriptor::Subtitle(SubtitleDescriptor {
            provider_type: PROVIDER_TYPE.to_string(),
            provider_aliases: vec![],
            config_fields: vec![
                ConfigFieldDef {
                    key: TOKEN_FIELD.to_string(),
                    label: "Assrt API Token".to_string(),
                    field_type: ConfigFieldType::Password,
                    required: true,
                    default_value: None,
                    value_source: ConfigFieldValueSource::User,
                    role: None,
                    host_binding: None,
                    options: vec![],
                    help_text: Some("API token from your Assrt account.".to_string()),
                    ..Default::default()
                },
                ConfigFieldDef {
                    key: RATE_FIELD.to_string(),
                    label: "Requests per Minute".to_string(),
                    field_type: ConfigFieldType::Number,
                    required: false,
                    default_value: Some(DEFAULT_REQUESTS_PER_MINUTE.to_string()),
                    value_source: ConfigFieldValueSource::User,
                    role: None,
                    host_binding: None,
                    options: vec![],
                    help_text: Some(
                        "Your Assrt request quota. Assrt grants 20 a minute unless it raised yours."
                            .to_string(),
                    ),
                    advanced: true,
                    ..Default::default()
                },
            ],
            default_base_url: Some(API_BASE.to_string()),
            allowed_hosts: vec![API_HOST.to_string(), FILE_HOSTS.to_string()],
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
    MissingToken,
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
    InvalidToken,
    QuotaExceeded {
        retry_after_seconds: i64,
    },
    NotFound {
        detail: String,
    },
    /// A non-zero `status` this plugin does not act on.
    ApiError {
        status: i64,
        http: u16,
    },
    Upstream {
        http: u16,
        detail: String,
    },
    UnexpectedStatus {
        http: u16,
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
            Self::MissingToken => plugin_error(
                PluginErrorCode::InvalidConfig,
                "An Assrt API token is required.",
            )
            .build(),
            Self::Transport { tls: true, detail } => plugin_error(
                codes::TLS_ERROR,
                "A secure connection to Assrt could not be established.",
            )
            .debug(detail)
            .build(),
            Self::Transport { tls: false, detail } => plugin_error(
                PluginErrorCode::UpstreamUnavailable,
                "Assrt could not be reached.",
            )
            .debug(detail)
            .build(),
            Self::NotFetched { code, detail } => {
                plugin_error(code, "The Assrt file could not be fetched.")
                    .debug(detail)
                    .build()
            }
            Self::InvalidToken => {
                plugin_error(codes::INVALID_API_KEY, "Assrt rejected the API token.").build()
            }
            Self::QuotaExceeded {
                retry_after_seconds,
            } => plugin_error(
                PluginErrorCode::RateLimited,
                "The Assrt request quota is used up for now.",
            )
            .retry_after_seconds(retry_after_seconds)
            .build(),
            Self::NotFound { detail } => plugin_error(
                codes::ITEM_NOT_FOUND,
                "The Assrt subtitle no longer exists.",
            )
            .debug(detail)
            .build(),
            Self::ApiError { status, http } => plugin_error(
                PluginErrorCode::Temporary,
                "Assrt could not complete the request.",
            )
            .debug(format!("status {status}, HTTP {http}"))
            .build(),
            Self::Upstream { http, detail } => plugin_error(
                PluginErrorCode::UpstreamUnavailable,
                "Assrt answered with a server error.",
            )
            .debug(format!("HTTP {http}: {detail}"))
            .build(),
            Self::UnexpectedStatus { http, detail } => plugin_error(
                PluginErrorCode::Temporary,
                "The Assrt request could not be completed.",
            )
            .debug(format!("HTTP {http}: {detail}"))
            .build(),
            Self::InvalidResponse { detail } => plugin_error(
                codes::INVALID_RESPONSE,
                "Assrt returned a response Scryer could not read.",
            )
            .debug(detail)
            .build(),
            Self::InvalidReference => plugin_error(
                codes::ITEM_NOT_FOUND,
                "The Assrt subtitle reference is not valid.",
            )
            .build(),
        }
    }

    fn validation_status(&self) -> SubtitleValidateConfigStatus {
        match self {
            Self::MissingToken => SubtitleValidateConfigStatus::InvalidConfig,
            Self::InvalidToken => SubtitleValidateConfigStatus::AuthFailed,
            Self::QuotaExceeded { .. } => SubtitleValidateConfigStatus::RateLimited,
            Self::Transport { .. } | Self::NotFetched { .. } | Self::Upstream { .. } => {
                SubtitleValidateConfigStatus::Unreachable
            }
            Self::NotFound { .. }
            | Self::ApiError { .. }
            | Self::UnexpectedStatus { .. }
            | Self::InvalidResponse { .. }
            | Self::InvalidReference => SubtitleValidateConfigStatus::Unsupported,
        }
    }

    fn retry_after_seconds(&self) -> Option<i64> {
        match self {
            Self::QuotaExceeded {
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
    let outcome = match token() {
        Ok(token) => get_api::<ObjectOr<StatusOnly>>(&token, &format!("{API_BASE}/user/quota"))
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

fn token() -> Result<String, Failure> {
    match config::get(TOKEN_FIELD) {
        Ok(Some(value)) if !value.trim().is_empty() => Ok(value.trim().to_string()),
        _ => Err(Failure::MissingToken),
    }
}

fn requests_per_minute() -> u64 {
    config::get(RATE_FIELD)
        .ok()
        .flatten()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|rate| *rate > 0)
        .unwrap_or(DEFAULT_REQUESTS_PER_MINUTE)
        .min(MAX_REQUESTS_PER_MINUTE)
}

// ---------------------------------------------------------------------------
// Search
// ---------------------------------------------------------------------------

/// An answer that carries Assrt's own `status` beside its content.
trait ApiAnswer: serde::de::DeserializeOwned {
    /// The reported status, `0` when the answer names none.
    fn api_status(&self) -> i64;
}

/// Any answer, read for its `status` alone.
#[derive(Debug, PartialEq, Eq, Deserialize)]
struct StatusOnly {
    #[serde(default, deserialize_with = "loose_status")]
    status: i64,
}

impl ApiAnswer for ObjectOr<StatusOnly> {
    fn api_status(&self) -> i64 {
        match self {
            Self::Object(answer) => answer.status,
            Self::Other => 0,
        }
    }
}

/// Assrt sends `status` as a number or as its digits.
fn loose_status<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<i64, D::Error> {
    Loose::deserialize(deserializer).map(|value| match value {
        Loose::Number(number) => number.as_i64().unwrap_or(0),
        Loose::Str(text) => text.trim().parse().unwrap_or(0),
        Loose::Null | Loose::Bool(_) | Loose::Array { .. } | Loose::Object => 0,
    })
}

#[derive(Debug, Default, Deserialize)]
struct SubEnvelope {
    #[serde(default, deserialize_with = "loose_status")]
    status: i64,
    #[serde(default)]
    sub: Option<SubList>,
}

impl ApiAnswer for SubEnvelope {
    fn api_status(&self) -> i64 {
        self.status
    }
}

#[derive(Debug, Default, Deserialize)]
struct SubList {
    #[serde(default)]
    subs: Vec<SubDto>,
}

#[derive(Clone, Debug, Deserialize)]
struct SubDto {
    #[serde(default)]
    id: Option<serde_json::Value>,
    #[serde(default)]
    videoname: Option<String>,
    #[serde(default)]
    native_name: Option<serde_json::Value>,
    #[serde(default)]
    lang: Option<LangDto>,
    /// The newer result shape names languages here, alone or as a list.
    #[serde(default)]
    m_langn: Option<serde_json::Value>,
    #[serde(default)]
    filename: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    down_count: Option<i64>,
    #[serde(default)]
    release_site: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
struct LangDto {
    #[serde(default)]
    langlist: Option<serde_json::Map<String, serde_json::Value>>,
}

/// Where the subtitle sits relative to the requested episode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EpisodeFit {
    /// The episode itself, or a movie.
    Exact,
    /// A pack for the requested season.
    SeasonPack,
    /// Found by the "<title> SxxEyy" search, but its own name states no
    /// episode. Assrt's search is full text, so the words of the title alone
    /// can find it: it is listed, without a claim to be the episode.
    Unstated,
}

async fn search(
    request: &SubtitlePluginSearchRequest,
) -> Result<Vec<SubtitlePluginCandidate>, Failure> {
    let token = token()?;
    let languages = requested_languages(request);
    if languages.is_empty() {
        return Ok(Vec::new());
    }
    let episode = match request.media_kind {
        SubtitleQueryMediaKind::Episode => {
            match (
                request.season.and_then(|n| u32::try_from(n).ok()),
                request.episode.and_then(|n| u32::try_from(n).ok()),
            ) {
                (Some(season), Some(episode)) => Some((season, episode)),
                _ => return Ok(Vec::new()),
            }
        }
        SubtitleQueryMediaKind::Movie => None,
    };
    let suffix = match (episode, request.year) {
        (Some((season, number)), _) => format!("S{season:02}E{number:02}"),
        (None, Some(year)) => year.to_string(),
        (None, None) => String::new(),
    };
    let titles = candidate_titles(request);

    // "<title> SxxEyy" (or "<title> year") first, title by title. A search
    // whose results are all for other languages or episodes moves on.
    for title in &titles {
        let subs = search_subs(&token, &format!("{title} {suffix}")).await?;
        let candidates = to_candidates(&subs, &languages, episode, false);
        if !candidates.is_empty() {
            return Ok(candidates);
        }
    }
    // An episode with nothing of its own may sit in a season pack, which is
    // listed under the bare title.
    if episode.is_some() {
        for title in &titles {
            let subs = search_subs(&token, title).await?;
            let candidates = to_candidates(&subs, &languages, episode, true);
            if !candidates.is_empty() {
                return Ok(candidates);
            }
        }
    }
    Ok(Vec::new())
}

fn candidate_titles(request: &SubtitlePluginSearchRequest) -> Vec<String> {
    let mut seen = BTreeSet::new();
    std::iter::once(&request.title)
        .chain(request.title_aliases.iter())
        .map(|title| search_query(title))
        // A short title is kept: the year or episode added to it makes the
        // query long enough, and `search_subs` checks the whole query.
        .filter(|title| !title.is_empty())
        .filter(|title| seen.insert(title.to_lowercase()))
        .take(MAX_TITLES)
        .collect()
}

/// Letters and digits only, one space apart: Assrt's search engine fails on
/// some punctuation.
fn search_query(text: &str) -> String {
    text.split(|ch: char| !ch.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

async fn search_subs(token: &str, query: &str) -> Result<Vec<SubDto>, Failure> {
    let query = search_query(query);
    if query.chars().count() < MIN_QUERY_CHARS {
        return Ok(Vec::new());
    }
    let url = format!(
        "{API_BASE}/sub/search?q={}&is_file=1",
        encode_component(&query)
    );
    match get_api::<SubEnvelope>(token, &url).await {
        Ok(envelope) => Ok(envelope.sub.unwrap_or_default().subs),
        Err(Failure::ApiError {
            status: status::KEYWORD_TOO_SHORT,
            ..
        }) => Ok(Vec::new()),
        Err(failure) => Err(failure),
    }
}

fn to_candidates(
    subs: &[SubDto],
    languages: &[&'static str],
    episode: Option<(u32, u32)>,
    from_bare_title: bool,
) -> Vec<SubtitlePluginCandidate> {
    let mut candidates = Vec::new();
    for sub in subs {
        let Some(reference) = sub.id.as_ref().and_then(json_id) else {
            continue;
        };
        let name = video_name(sub);
        let fit = match episode {
            None => EpisodeFit::Exact,
            Some((season, number)) => {
                match name.as_deref().map(season_episode) {
                    Some(Some((found_season, found_episodes))) if !found_episodes.is_empty() => {
                        if found_season == season && found_episodes.contains(&number) {
                            EpisodeFit::Exact
                        } else {
                            continue;
                        }
                    }
                    Some(Some((found_season, _))) if found_season == season => {
                        EpisodeFit::SeasonPack
                    }
                    // A bare-title pack naming no season is the first one.
                    Some(None) if from_bare_title && season == 1 => EpisodeFit::SeasonPack,
                    Some(None) | None if !from_bare_title => EpisodeFit::Unstated,
                    _ => continue,
                }
            }
        };
        for language in subtitle_languages(sub) {
            if !languages.contains(&language) {
                continue;
            }
            candidates.push(candidate(
                sub,
                &reference,
                language,
                name.as_deref(),
                episode,
                fit,
            ));
        }
    }
    candidates
}

fn candidate(
    sub: &SubDto,
    reference: &str,
    language: &'static str,
    name: Option<&str>,
    episode: Option<(u32, u32)>,
    fit: EpisodeFit,
) -> SubtitlePluginCandidate {
    let mut match_hints = vec![SubtitleMatchHint {
        kind: SubtitleMatchHintKind::Language,
        value: Some(language.to_string()),
    }];
    if let (Some((season, number)), EpisodeFit::Exact | EpisodeFit::SeasonPack) = (episode, fit) {
        match_hints.push(SubtitleMatchHint {
            kind: SubtitleMatchHintKind::SeasonEpisode,
            value: Some(format!("S{season:02}E{number:02}")),
        });
    }
    if let Some(name) = name {
        match_hints.push(SubtitleMatchHint {
            kind: SubtitleMatchHintKind::Release,
            value: Some(name.to_string()),
        });
    }
    SubtitlePluginCandidate {
        provider_file_id: reference.to_string(),
        language: language.to_string(),
        release_info: name.map(str::to_string),
        hearing_impaired: false,
        forced: false,
        ai_translated: false,
        machine_translated: false,
        uploader: sub
            .release_site
            .as_deref()
            .map(str::trim)
            .filter(|site| !site.is_empty())
            .map(str::to_string),
        download_count: sub.down_count,
        match_hints,
    }
}

/// The best name Assrt gives a result: the release name, unless it is the
/// "unknown" placeholder, then the native title.
fn video_name(sub: &SubDto) -> Option<String> {
    const UNKNOWN: &str = "不知道";
    let text = |value: &str| {
        let value = value.trim();
        (!value.is_empty() && value != UNKNOWN).then(|| value.to_string())
    };
    sub.videoname
        .as_deref()
        .and_then(text)
        .or_else(|| match sub.native_name.as_ref()? {
            serde_json::Value::String(name) => text(name),
            serde_json::Value::Array(names) => names
                .iter()
                .filter_map(serde_json::Value::as_str)
                .find_map(text),
            _ => None,
        })
}

/// The Scryer languages a result carries, from `lang.langlist` keys such as
/// `langchs` and from `m_langn`.
fn subtitle_languages(sub: &SubDto) -> Vec<&'static str> {
    let mut keys: Vec<String> = Vec::new();
    if let Some(list) = sub.lang.as_ref().and_then(|lang| lang.langlist.as_ref()) {
        keys.extend(
            list.iter()
                .filter(|(_, present)| present.as_bool().unwrap_or(false))
                .map(|(key, _)| key.clone()),
        );
    }
    match sub.m_langn.as_ref() {
        Some(serde_json::Value::String(key)) => keys.push(key.clone()),
        Some(serde_json::Value::Array(list)) => keys.extend(
            list.iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_string),
        ),
        _ => {}
    }
    let mut seen = BTreeSet::new();
    keys.iter()
        .filter_map(|key| key.strip_prefix("lang"))
        .filter_map(language_from_assrt)
        .filter(|language| seen.insert(*language))
        .collect()
}

/// The season and, unless the name is a season pack, the episodes a
/// release name carries: `S01E02`, `S01E02E03` or `S01E02-E03` give each
/// episode named; `S01`, `Season 2` and `第2季` give the season with none.
fn season_episode(name: &str) -> Option<(u32, Vec<u32>)> {
    let lower = name.to_lowercase();
    let chars: Vec<char> = lower.chars().collect();
    let number_at = |start: usize| -> (Option<u32>, usize) {
        let end = chars[start..]
            .iter()
            .position(|ch| !ch.is_ascii_digit())
            .map_or(chars.len(), |offset| start + offset);
        let digits: String = chars[start..end].iter().collect();
        let value = (end > start && end - start <= 3)
            .then(|| digits.parse().ok())
            .flatten();
        (value, end)
    };
    let boundary_before = |index: usize| index == 0 || !chars[index - 1].is_ascii_alphanumeric();
    let boundary_after =
        |index: usize| index >= chars.len() || !chars[index].is_ascii_alphanumeric();

    let mut season_only = None;
    for index in 0..chars.len() {
        if chars[index] == 's' && boundary_before(index) {
            let (season, end) = number_at(index + 1);
            if let Some(season) = season {
                if chars.get(end) == Some(&'e')
                    && let (Some(episode), mut after) = number_at(end + 1)
                {
                    // S02E07E08 and S02E07-E08 name each episode.
                    let mut episodes = vec![episode];
                    loop {
                        let next = match chars.get(after) {
                            Some('e') => after + 1,
                            Some('-') if chars.get(after + 1) == Some(&'e') => after + 2,
                            _ => break,
                        };
                        let (Some(more), end) = number_at(next) else {
                            break;
                        };
                        episodes.push(more);
                        after = end;
                    }
                    return Some((season, episodes));
                }
                if boundary_after(end) {
                    season_only.get_or_insert(season);
                }
            }
            if lower[byte_offset(&chars, index)..].starts_with("season") {
                let mut cursor = index + "season".len();
                while chars.get(cursor).is_some_and(|ch| *ch == ' ' || *ch == '.') {
                    cursor += 1;
                }
                if let (Some(season), end) = number_at(cursor)
                    && boundary_after(end)
                {
                    season_only.get_or_insert(season);
                }
            }
        } else if chars[index] == '第' {
            let (season, end) = match number_at(index + 1) {
                (Some(season), end) => (Some(season), end),
                _ => chinese_number_at(&chars, index + 1),
            };
            if let Some(season) = season
                && chars.get(end) == Some(&'季')
            {
                season_only.get_or_insert(season);
            }
        }
    }
    season_only.map(|season| (season, Vec::new()))
}

/// A Chinese numeral from 1 to 99 at `start`, as in `第二季` or `第十二季`,
/// and the index after it.
fn chinese_number_at(chars: &[char], start: usize) -> (Option<u32>, usize) {
    let digit = |ch: char| match ch {
        '一' => Some(1),
        '二' | '两' => Some(2),
        '三' => Some(3),
        '四' => Some(4),
        '五' => Some(5),
        '六' => Some(6),
        '七' => Some(7),
        '八' => Some(8),
        '九' => Some(9),
        _ => None,
    };
    let end = chars[start.min(chars.len())..]
        .iter()
        .position(|ch| *ch != '十' && digit(*ch).is_none())
        .map_or(chars.len(), |offset| start + offset);
    let value = match &chars[start.min(end)..end] {
        ['十'] => Some(10),
        [one] => digit(*one),
        ['十', units] => digit(*units).map(|units| 10 + units),
        [tens, '十'] => digit(*tens).map(|tens| tens * 10),
        [tens, '十', units] => digit(*tens).zip(digit(*units)).map(|(t, u)| t * 10 + u),
        _ => None,
    };
    (value, end)
}

fn byte_offset(chars: &[char], index: usize) -> usize {
    chars[..index].iter().map(|ch| ch.len_utf8()).sum()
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
    let token = token()?;
    let detail = get_api::<SubEnvelope>(&token, &format!("{API_BASE}/sub/detail?id={reference}"))
        .await
        .map_err(|failure| match failure {
            Failure::ApiError {
                status: status::SUBTITLE_NOT_FOUND,
                http,
            } => Failure::NotFound {
                detail: format!("status {}, HTTP {http}", status::SUBTITLE_NOT_FOUND),
            },
            other => other,
        })?;
    let Some(sub) = detail.sub.unwrap_or_default().subs.into_iter().next() else {
        return Err(Failure::NotFound {
            detail: "no detail".to_string(),
        });
    };
    let Some(url) = sub.url.as_deref().filter(|url| is_assrt_file_url(url)) else {
        return Err(Failure::InvalidResponse {
            detail: "detail without an Assrt download link".to_string(),
        });
    };

    // The link is unique and short-lived, and needs no token.
    let response = fetch_file(url).await?;
    if let Some(failure) = http_failure(response.status, || {
        describe_body(
            response.header("content-type"),
            usize::try_from(response.body.len()).unwrap_or(usize::MAX),
        )
    }) {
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
    let filename = sub
        .filename
        .as_deref()
        .map(|name| {
            name.rsplit(['/', '\\'])
                .next()
                .unwrap_or_default()
                .trim()
                .to_string()
        })
        .filter(|name| !name.is_empty() && name != "." && name != "..");
    if is_image_subtitle(filename.as_deref()) {
        return Err(Failure::NotFound {
            detail: "an image subtitle, which is not text".to_string(),
        });
    }
    let start = response.body.read(0, SIGNATURE_BYTES).map_err(not_held)?;
    let format = file_format(&start, filename.as_deref());
    let filename = filename.unwrap_or_else(|| format!("assrt-{reference}.{format}"));
    Ok(SubtitlePluginDownloadResponse {
        content_base64: String::new(),
        held_content: Some(response.body.into_reply()),
        format: format.to_string(),
        filename: Some(filename),
        content_type,
    })
}

/// An `http(s)` link on an Assrt host.
fn is_assrt_file_url(url: &str) -> bool {
    let Some(rest) = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
    else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.contains('@') {
        return false;
    }
    let host = authority
        .split(':')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    host == "assrt.net" || host.ends_with(".assrt.net")
}

/// A Blu-ray image subtitle (`.sup`): Scryer stores text subtitles only.
fn is_image_subtitle(filename: Option<&str>) -> bool {
    filename
        .and_then(|name| name.rsplit_once('.'))
        .is_some_and(|(_, extension)| extension.eq_ignore_ascii_case("sup"))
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

fn get_request(url: &str) -> HttpRequest {
    HttpRequest::new(url)
        .with_method("GET")
        .with_header("Accept", "application/json, */*")
        .with_header("User-Agent", USER_AGENT)
}

/// Fetch a file and leave it on the host.
async fn fetch_file(url: &str) -> Result<HeldResponse, Failure> {
    pace().await?;
    held::http(&get_request(url), HeldBody::new(), None)
        .await
        .map_err(not_held)
}

fn not_held(error: impl Into<scryer_plugin_pdk::Error>) -> Failure {
    let error = error.into();
    let detail = error.to_string();
    match scryer_plugin_pdk::error::plugin_error_from(&error).code {
        PluginErrorCode::UpstreamUnavailable => Failure::Transport { tls: false, detail },
        code => Failure::NotFetched { code, detail },
    }
}

async fn send(url: &str, token: &str) -> Result<HttpResponse, Failure> {
    pace().await?;
    let request = get_request(url).with_header("Authorization", format!("Bearer {token}"));
    http::request::<Vec<u8>>(&request, None).map_err(|error| {
        let tls = scryer_plugin_pdk::error::plugin_error_from(&error).code
            == PluginErrorCode::from(codes::TLS_ERROR);
        Failure::Transport {
            tls,
            detail: error.to_string(),
        }
    })
}

async fn pace() -> Result<(), Failure> {
    let deferred = |wait: runtime::DeadlineExceeded| Failure::QuotaExceeded {
        retry_after_seconds: i64::try_from(wait.retry_after_ms.div_ceil(1_000))
            .unwrap_or(MAX_RATE_LIMIT_SECONDS)
            .max(1),
    };
    runtime::CooldownGate::new(COOLDOWN_KEY)
        .wait()
        .await
        .map_err(deferred)?;
    runtime::StartRateGate::new(
        REQUEST_GATE_KEY,
        1,
        start_interval_ms(requests_per_minute()),
    )
    .acquire()
    .await
    .map_err(deferred)
}

/// Milliseconds between request starts for a per-minute quota.
fn start_interval_ms(per_minute: u64) -> u64 {
    60_000u64.div_ceil(per_minute.max(1))
}

/// One API call: HTTP status first, then Assrt's own `status`.
async fn get_api<T: ApiAnswer>(token: &str, url: &str) -> Result<T, Failure> {
    let response = send(url, token).await?;
    let outcome = parse_api(
        response.status_code(),
        content_type(response.headers()),
        response.body_bytes(),
    );
    if let Err(Failure::QuotaExceeded {
        retry_after_seconds,
    }) = &outcome
    {
        runtime::CooldownGate::new(COOLDOWN_KEY).defer_for(
            u64::try_from(*retry_after_seconds)
                .unwrap_or(0)
                .saturating_mul(1_000),
        );
    }
    outcome
}

fn parse_api<T: ApiAnswer>(
    http_status: u16,
    media_type: Option<&str>,
    body: &[u8],
) -> Result<T, Failure> {
    let answer = scryer_plugin_pdk::json::from_slice_last_wins::<T>(body).map_err(|error| {
        // An error answer need not have the shape of a result; its status
        // still says what went wrong.
        match scryer_plugin_pdk::json::from_slice_last_wins::<ObjectOr<StatusOnly>>(body) {
            Ok(status) => (status.api_status(), error.to_string()),
            Err(_) => (0, error.to_string()),
        }
    });
    let api_status = match &answer {
        Ok(answer) => answer.api_status(),
        Err((status, _)) => *status,
    };
    match api_status {
        0 => {}
        status::INVALID_TOKEN => return Err(Failure::InvalidToken),
        status::QUOTA_EXCEEDED => {
            return Err(Failure::QuotaExceeded {
                retry_after_seconds: QUOTA_COOLDOWN_SECONDS,
            });
        }
        other => {
            return Err(Failure::ApiError {
                status: other,
                http: http_status,
            });
        }
    }
    if http_status == 429 {
        return Err(Failure::QuotaExceeded {
            retry_after_seconds: QUOTA_COOLDOWN_SECONDS,
        });
    }
    if let Some(failure) = http_failure(http_status, || describe_body(media_type, body.len())) {
        return Err(failure);
    }
    answer.map_err(|(_, detail)| Failure::InvalidResponse { detail })
}

fn http_failure(status: u16, detail: impl FnOnce() -> String) -> Option<Failure> {
    match status {
        200..=299 => None,
        401 | 403 => Some(Failure::InvalidToken),
        404 | 410 => Some(Failure::NotFound { detail: detail() }),
        429 => Some(Failure::QuotaExceeded {
            retry_after_seconds: QUOTA_COOLDOWN_SECONDS,
        }),
        500..=599 => Some(Failure::Upstream {
            http: status,
            detail: detail(),
        }),
        _ => Some(Failure::UnexpectedStatus {
            http: status,
            detail: detail(),
        }),
    }
}

// ---------------------------------------------------------------------------
// Identifiers, encoding and languages
// ---------------------------------------------------------------------------

fn is_valid_reference(id: &str) -> bool {
    !id.is_empty() && id.len() <= MAX_REFERENCE_CHARS && id.bytes().all(|b| b.is_ascii_digit())
}

fn json_id(value: &serde_json::Value) -> Option<String> {
    let id = match value {
        serde_json::Value::Number(number) => number.as_u64()?.to_string(),
        serde_json::Value::String(text) => text.trim().to_string(),
        _ => return None,
    };
    is_valid_reference(&id).then_some(id)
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

/// Scryer's code and the Assrt language keys that name it.
const LANGUAGES: &[(&str, &[&str])] = &[
    ("zho", &["chs", "chn", "简体", "簡體"]),
    ("zht", &["cht", "twn", "繁体", "繁體"]),
    ("eng", &["eng", "英文"]),
];

fn language_from_assrt(key: &str) -> Option<&'static str> {
    let key = key.trim().to_lowercase();
    LANGUAGES
        .iter()
        .find(|(_, keys)| keys.contains(&key.as_str()))
        .map(|(scryer, _)| *scryer)
}

fn requested_languages(request: &SubtitlePluginSearchRequest) -> Vec<&'static str> {
    let mut seen = BTreeSet::new();
    request
        .languages
        .iter()
        .filter_map(
            |code| match code.trim().replace('_', "-").to_ascii_lowercase().as_str() {
                "zh" | "zho" | "chi" | "zhs" | "zh-cn" | "zh-hans" | "zh-sg" => Some("zho"),
                "zht" | "zh-tw" | "zh-hk" | "zh-hant" | "zh-mo" => Some("zht"),
                "en" | "eng" | "en-us" | "en-gb" => Some("eng"),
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
            imdb_id: None,
            series_imdb_id: None,
            title: "Synthetic Harbor: Returns!".to_string(),
            title_aliases: vec!["合成港".to_string(), "Synthetic Harbor Returns".to_string()],
            title_candidates: vec![],
            year: Some(2011),
            season: Some(2),
            episode: Some(7),
            absolute_episode: None,
            community_entry: None,
            external_ids: Default::default(),
            languages: vec!["zh-TW".to_string(), "chi".to_string(), "eng".to_string()],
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

    /// The `/sub/search` answer in both shapes Bazarr reads, with synthetic
    /// values.
    const SEARCH_FIXTURE: &str = r#"{
        "sub": {"subs": [
            {"id": 600001, "videoname": "Synthetic.Harbor.S02E07.1080p.WEB",
             "lang": {"desc": "双语", "langlist": {"langchs": true, "langeng": true, "langdou": true}},
             "release_site": "SyntheticSubs"},
            {"id": "600002", "videoname": "不知道", "native_name": ["合成港 第二季"],
             "m_langn": ["langcht"]},
            {"id": 600003, "videoname": "Synthetic.Harbor.S02E08.1080p",
             "lang": {"langlist": {"langchs": true}}},
            {"id": 600004, "videoname": "Synthetic.Harbor.S02.Complete",
             "lang": {"langlist": {"langcht": true, "langchs": false}}},
            {"videoname": "Synthetic.Harbor.S02E07", "lang": {"langlist": {"langchs": true}}}
        ]},
        "status": 0
    }"#;

    #[test]
    fn descriptor_asks_for_a_token_and_names_the_hosts() {
        let ProviderDescriptor::Subtitle(subtitle) = descriptor().provider else {
            panic!("a subtitle descriptor");
        };
        assert_eq!(subtitle.provider_type, "assrt");
        assert_eq!(subtitle.config_fields[0].key, "api_token");
        assert!(subtitle.config_fields[0].required);
        assert_eq!(subtitle.config_fields[1].key, "requests_per_minute");
        assert_eq!(
            subtitle.allowed_hosts,
            vec!["api.assrt.net".to_string(), "*.assrt.net".to_string()]
        );
        assert_eq!(
            subtitle.capabilities.supported_languages,
            vec!["zho", "zht", "eng"]
        );
    }

    #[test]
    fn languages_map_both_ways() {
        assert_eq!(
            requested_languages(&request(SubtitleQueryMediaKind::Movie)),
            vec!["zht", "zho", "eng"]
        );
        assert_eq!(language_from_assrt("chs"), Some("zho"));
        assert_eq!(language_from_assrt("CHT"), Some("zht"));
        assert_eq!(language_from_assrt("eng"), Some("eng"));
        assert_eq!(language_from_assrt("dou"), None);
    }

    #[test]
    fn queries_keep_letters_and_digits_only() {
        assert_eq!(
            search_query("Synthetic Harbor: Returns!! S02E07"),
            "Synthetic Harbor Returns S02E07"
        );
        assert_eq!(search_query("合成港 – 第二季"), "合成港 第二季");
        let titles = candidate_titles(&request(SubtitleQueryMediaKind::Episode));
        // The alias equal to the main title once punctuation goes is dropped.
        assert_eq!(titles, vec!["Synthetic Harbor Returns", "合成港"]);
    }

    #[test]
    fn a_short_title_is_kept_for_its_suffix() {
        let mut short = request(SubtitleQueryMediaKind::Movie);
        short.title = "Up".to_string();
        short.title_aliases = vec!["三体".to_string(), "!!".to_string()];
        // "Up 2009" and "三体 S01E01" are long enough once the suffix is added.
        assert_eq!(candidate_titles(&short), vec!["Up", "三体"]);
    }

    #[test]
    fn episode_results_keep_the_episode_and_its_season_pack() {
        let envelope: SubEnvelope =
            parse_api(200, None, SEARCH_FIXTURE.as_bytes()).expect("parses");
        let subs = envelope.sub.expect("subs").subs;
        let languages = requested_languages(&request(SubtitleQueryMediaKind::Episode));
        let candidates = to_candidates(&subs, &languages, Some((2, 7)), false);
        let found: Vec<(&str, &str)> = candidates
            .iter()
            .map(|c| (c.provider_file_id.as_str(), c.language.as_str()))
            .collect();
        // 600003 is another episode and the last result has no id.
        assert_eq!(
            found,
            vec![
                ("600001", "zho"),
                ("600001", "eng"),
                ("600002", "zht"),
                ("600004", "zht")
            ]
        );
        assert_eq!(candidates[0].uploader.as_deref(), Some("SyntheticSubs"));
        assert_eq!(candidates[2].release_info.as_deref(), Some("合成港 第二季"));
    }

    #[test]
    fn bare_title_packs_need_the_right_season() {
        let envelope: SubEnvelope =
            parse_api(200, None, SEARCH_FIXTURE.as_bytes()).expect("parses");
        let subs = envelope.sub.expect("subs").subs;
        let languages = requested_languages(&request(SubtitleQueryMediaKind::Episode));
        let ids: Vec<String> = to_candidates(&subs, &languages, Some((3, 1)), true)
            .into_iter()
            .map(|c| c.provider_file_id)
            .collect();
        assert!(ids.is_empty(), "{ids:?}");
        // "第二季" names season two: a season-one search does not get it, a
        // season-two search does.
        let pack_ids = |season| -> Vec<String> {
            to_candidates(&subs, &languages, Some((season, 1)), true)
                .into_iter()
                .map(|c| c.provider_file_id)
                .collect()
        };
        assert!(!pack_ids(1).contains(&"600002".to_string()));
        assert!(pack_ids(2).contains(&"600002".to_string()));
        let unnamed = vec![SubDto {
            id: Some(serde_json::json!(700001)),
            videoname: Some("Synthetic Harbor".to_string()),
            native_name: None,
            lang: None,
            m_langn: Some(serde_json::json!("langchs")),
            filename: None,
            url: None,
            down_count: Some(12),
            release_site: None,
        }];
        assert_eq!(
            to_candidates(&unnamed, &languages, Some((1, 3)), true).len(),
            1
        );
        assert!(to_candidates(&unnamed, &languages, Some((2, 3)), true).is_empty());
    }

    #[test]
    fn a_result_that_states_no_episode_claims_none() {
        let languages = requested_languages(&request(SubtitleQueryMediaKind::Episode));
        let sub = |id: u32, name: &str| SubDto {
            id: Some(serde_json::json!(id)),
            videoname: Some(name.to_string()),
            native_name: None,
            lang: None,
            m_langn: Some(serde_json::json!("langchs")),
            filename: None,
            url: None,
            down_count: None,
            release_site: None,
        };
        let subs = vec![
            sub(700001, "Synthetic Harbor"),
            sub(700002, "Synthetic.Harbor.S02E07.1080p"),
        ];
        let claims_episode = |candidate: &SubtitlePluginCandidate| {
            candidate
                .match_hints
                .iter()
                .any(|hint| hint.kind == SubtitleMatchHintKind::SeasonEpisode)
        };
        // Found by the "<title> SxxEyy" search: both are listed, and only the
        // one whose own name states the episode claims it.
        let candidates = to_candidates(&subs, &languages, Some((2, 7)), false);
        assert_eq!(candidates.len(), 2);
        assert!(!claims_episode(&candidates[0]));
        assert!(claims_episode(&candidates[1]));
    }

    #[test]
    fn an_image_subtitle_is_not_a_text_format() {
        assert!(is_image_subtitle(Some("Synthetic.Harbor.chs.SUP")));
        assert!(!is_image_subtitle(Some("Synthetic.Harbor.chs.ass")));
        assert!(!is_image_subtitle(None));
        assert_eq!(file_format(b"plain", Some("x.sup")), "srt");
    }

    #[test]
    fn season_and_episode_come_from_release_names() {
        assert_eq!(season_episode("Show.S02E07.1080p"), Some((2, vec![7])));
        assert_eq!(
            season_episode("Show.S02E07E08.1080p"),
            Some((2, vec![7, 8]))
        );
        assert_eq!(season_episode("Show.S02E07-E08.WEB"), Some((2, vec![7, 8])));
        assert_eq!(season_episode("Show.S02E07-1080p"), Some((2, vec![7])));
        assert_eq!(season_episode("Show.S02.Complete"), Some((2, vec![])));
        assert_eq!(season_episode("Show Season 3 [1080p]"), Some((3, vec![])));
        assert_eq!(season_episode("合成港 第2季"), Some((2, vec![])));
        assert_eq!(season_episode("合成港 第二季"), Some((2, vec![])));
        assert_eq!(season_episode("合成港 第十季"), Some((10, vec![])));
        assert_eq!(season_episode("合成港 第十二季"), Some((12, vec![])));
        assert_eq!(season_episode("合成港 第二十一季"), Some((21, vec![])));
        assert_eq!(season_episode("合成港 第三四季"), None);
        assert_eq!(season_episode("Show.2011.1080p"), None);
    }

    #[test]
    fn status_numbers_decide_the_failure() {
        assert_eq!(
            parse_api::<ObjectOr<StatusOnly>>(
                400,
                None,
                br#"{"errmsg":"anything","status":20001}"#
            ),
            Err(Failure::InvalidToken)
        );
        assert_eq!(
            parse_api::<ObjectOr<StatusOnly>>(
                509,
                None,
                br#"{"errmsg":"anything","status":30900}"#
            ),
            Err(Failure::QuotaExceeded {
                retry_after_seconds: 60
            })
        );
        assert_eq!(
            parse_api::<ObjectOr<StatusOnly>>(200, None, br#"{"errmsg":"anything","status":101}"#),
            Err(Failure::ApiError {
                status: 101,
                http: 200
            })
        );
        assert_eq!(
            parse_api::<ObjectOr<StatusOnly>>(502, Some("text/html"), b"<html>bad gateway</html>"),
            Err(Failure::Upstream {
                http: 502,
                detail: "content type text/html, 24 bytes".to_string()
            })
        );
        assert!(matches!(
            parse_api::<ObjectOr<StatusOnly>>(200, None, b"not json"),
            Err(Failure::InvalidResponse { .. })
        ));
        assert_eq!(
            parse_api::<ObjectOr<StatusOnly>>(200, None, br#"{"user":{"quota":20},"status":0}"#),
            Ok(ObjectOr::Object(StatusOnly { status: 0 }))
        );
        // The status is read whatever the rest of the answer looks like.
        assert!(matches!(
            parse_api::<SubEnvelope>(200, None, br#"{"sub":"none","status":"30900"}"#),
            Err(Failure::QuotaExceeded { .. })
        ));
        assert!(matches!(
            parse_api::<SubEnvelope>(200, None, br#"{"sub":{"subs":[]},"status":20001}"#),
            Err(Failure::InvalidToken)
        ));
        assert!(matches!(
            parse_api::<SubEnvelope>(200, None, br#"{"sub":"none","status":0}"#),
            Err(Failure::InvalidResponse { .. })
        ));
        assert!(
            parse_api::<SubEnvelope>(200, None, br#"{"sub":{"subs":[]},"status":null}"#)
                .expect("parses")
                .sub
                .expect("a list")
                .subs
                .is_empty()
        );
    }

    #[test]
    fn a_repeated_member_keeps_its_last_value() {
        let found = parse_api::<SubEnvelope>(
            200, None,
            br#"{"status":20001,"sub":{"subs":[{"id":1,"videoname":"Old","videoname":"Synthetic.Harbor"}]},"status":0}"#,
        )
        .expect("parses");
        let subs = found.sub.expect("a list").subs;
        assert_eq!(subs.len(), 1);
        assert_eq!(subs[0].videoname.as_deref(), Some("Synthetic.Harbor"));
        assert!(matches!(
            parse_api::<SubEnvelope>(200, None, br#"{"status":0,"sub":"none","status":20001}"#),
            Err(Failure::InvalidToken)
        ));
    }

    #[test]
    fn failures_reach_the_host_as_codes() {
        assert_eq!(
            Failure::InvalidToken.into_plugin_error().code,
            PluginErrorCode::from(codes::INVALID_API_KEY)
        );
        let quota = Failure::QuotaExceeded {
            retry_after_seconds: 60,
        }
        .into_plugin_error();
        assert_eq!(quota.code, PluginErrorCode::RateLimited);
        assert_eq!(quota.retry_after_seconds, Some(60));
        assert_eq!(
            Failure::InvalidToken.validation_status(),
            SubtitleValidateConfigStatus::AuthFailed
        );
        assert_eq!(
            Failure::MissingToken.into_plugin_error().code,
            PluginErrorCode::InvalidConfig
        );
    }

    #[test]
    fn pacing_follows_the_quota() {
        assert_eq!(start_interval_ms(20), 3_000);
        assert_eq!(start_interval_ms(7), 8_572);
        assert_eq!(start_interval_ms(0), 60_000);
    }

    #[test]
    fn download_links_stay_on_assrt() {
        assert!(is_assrt_file_url(
            "https://file0.assrt.net/download/600001/x.zip?_=1"
        ));
        assert!(is_assrt_file_url("http://assrt.net/download/1"));
        assert!(!is_assrt_file_url("https://assrt.net.example.com/x"));
        assert!(!is_assrt_file_url("https://user@file0.assrt.net/x"));
        assert!(!is_assrt_file_url("ftp://file0.assrt.net/x"));
        assert_eq!(file_format(b"PK\x03\x04", Some("x.srt")), "zip");
        assert_eq!(file_format(b"Rar!\x1a\x07\x00", None), "rar");
        assert_eq!(
            file_format(b"[Script Info]", Some("Synthetic.chs.ass")),
            "ass"
        );
        assert!(is_valid_reference("600001"));
        assert!(!is_valid_reference("60/01"));
    }
}
