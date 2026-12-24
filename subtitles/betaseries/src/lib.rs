//! BetaSeries subtitles, as a WASI Preview 2 component.
//!
//! BetaSeries is a French TV tracking service that lists, per episode, the
//! French (`VF`) and original-language (`VO`, English) subtitles it collects.
//! Its API (<https://developers.betaseries.com/>) needs an API key, sent in
//! the `X-BetaSeries-Key` header, and a version of at least 3.0. The plugin
//! implements `scryer:subtitle/subtitle-provider@1.2.0` with:
//!
//! * `GET https://api.betaseries.com/shows/episodes` with the series' TVDB id,
//!   the season, the episode and `subtitles=1`, which answers the episode
//!   with its subtitle list;
//! * `GET https://www.betaseries.com/srt/{id}` for the file, which redirects
//!   to `subtitles.betaseries.com`. The file, often a zip, goes to Scryer
//!   unopened.
//!
//! Errors arrive as HTTP 400 with an `errors` array of numbered codes. The
//! plugin decides from those numbers and from HTTP statuses, never from the
//! error text.

use std::collections::BTreeSet;

use scryer_plugin_pdk::held::{self, HeldBody, HeldResponse};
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

const PROVIDER_TYPE: &str = "betaseries";
const API_HOST: &str = "api.betaseries.com";
const API_BASE: &str = "https://api.betaseries.com";
const FILE_HOST: &str = "www.betaseries.com";
/// Where `/srt/{id}` redirects to.
const STORAGE_HOST: &str = "subtitles.betaseries.com";
const API_VERSION: &str = "3.0";
const API_KEY_FIELD: &str = "api_key";
/// Enough of a file for [`file_format`] to recognise an archive.
const SIGNATURE_BYTES: usize = 8;
const USER_AGENT: &str = concat!("Scryer-BetaSeries/", env!("CARGO_PKG_VERSION"));

/// The series the validation probe asks for (TVDB 73739).
const PROBE_TVDB_ID: u64 = 73_739;

/// BetaSeries publishes no request rate; one start a second stays polite.
const REQUEST_START_INTERVAL_MS: u64 = 1_000;
const REQUEST_GATE_KEY: &str = "betaseries.request-start";
const COOLDOWN_KEY: &str = "betaseries.cooldown";
const DEFAULT_RATE_LIMIT_SECONDS: i64 = 60;
const MAX_RATE_LIMIT_SECONDS: i64 = 86_400;

/// Scryer sends the series and the episode TVDB id at most.
const MAX_TVDB_IDS: usize = 2;
const MAX_REFERENCE_CHARS: usize = 20;

/// BetaSeries error numbers this plugin acts on.
const ERROR_NO_API_KEY_OR_INVALID: i64 = 1001;
const ERROR_SHOW_NOT_FOUND: i64 = 4001;

/// A source whose files are gone: BetaSeries still lists them.
const DEAD_SOURCES: &[&str] = &["seriessub"];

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
                    "BetaSeries is a catalog subtitle provider and cannot generate subtitles",
                )
                .debug("SubtitleProviderMode::Catalog advertises no generate capability")
                .build(),
            ))
        }
        PluginSubtitleCommand::Sync(_) => PluginSubtitleCommandResult::Sync(PluginResult::Err(
            plugin_error(
                PluginErrorCode::Unsupported,
                "BetaSeries cannot align subtitles",
            )
            .debug("SubtitleCapabilities::sync is None for this provider")
            .build(),
        )),
        PluginSubtitleCommand::Cleanup(_) => {
            PluginSubtitleCommandResult::Cleanup(PluginResult::Err(
                plugin_error(
                    PluginErrorCode::Unsupported,
                    "BetaSeries cannot repair subtitles",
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
        name: "BetaSeries".to_string(),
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
                label: "BetaSeries API Key".to_string(),
                field_type: ConfigFieldType::Password,
                required: true,
                default_value: None,
                value_source: ConfigFieldValueSource::User,
                role: None,
                host_binding: None,
                options: vec![],
                help_text: Some(
                    "API key of an application registered on your BetaSeries account.".to_string(),
                ),
                ..Default::default()
            }],
            default_base_url: Some(API_BASE.to_string()),
            allowed_hosts: vec![
                API_HOST.to_string(),
                FILE_HOST.to_string(),
                STORAGE_HOST.to_string(),
            ],
            capabilities: SubtitleCapabilities {
                mode: SubtitleProviderMode::Catalog,
                supported_media_kinds: vec![SubtitleQueryMediaKind::Episode],
                recommended_facets: vec!["series".to_string()],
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
    /// Error 1001: the key is missing or not valid.
    InvalidApiKey,
    /// `401` or `403` without error 1001.
    Forbidden {
        status: u16,
    },
    RateLimited {
        retry_after_seconds: i64,
    },
    NotFound {
        detail: String,
    },
    /// A `400` with an error number this plugin does not act on.
    ApiError {
        codes: Vec<i64>,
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
            Self::MissingApiKey => plugin_error(
                PluginErrorCode::InvalidConfig,
                "A BetaSeries API key is required.",
            )
            .build(),
            Self::Transport { tls: true, detail } => plugin_error(
                codes::TLS_ERROR,
                "A secure connection to BetaSeries could not be established.",
            )
            .debug(detail)
            .build(),
            Self::Transport { tls: false, detail } => plugin_error(
                PluginErrorCode::UpstreamUnavailable,
                "BetaSeries could not be reached.",
            )
            .debug(detail)
            .build(),
            Self::NotFetched { code, detail } => {
                plugin_error(code, "The BetaSeries file could not be fetched.")
                    .debug(detail)
                    .build()
            }
            Self::InvalidApiKey => {
                plugin_error(codes::INVALID_API_KEY, "BetaSeries rejected the API key.").build()
            }
            Self::Forbidden { status } => plugin_error(
                PluginErrorCode::AuthFailed,
                "BetaSeries refused access with this API key.",
            )
            .debug(format!("HTTP {status}"))
            .build(),
            Self::RateLimited {
                retry_after_seconds,
            } => plugin_error(
                PluginErrorCode::RateLimited,
                "BetaSeries is rate limiting requests.",
            )
            .retry_after_seconds(retry_after_seconds)
            .build(),
            Self::NotFound { detail } => plugin_error(
                codes::ITEM_NOT_FOUND,
                "The BetaSeries subtitle no longer exists.",
            )
            .debug(detail)
            .build(),
            Self::ApiError { codes, detail } => plugin_error(
                PluginErrorCode::Temporary,
                "BetaSeries could not complete the request.",
            )
            .debug(format!("errors {codes:?}: {detail}"))
            .build(),
            Self::Upstream { status, detail } => plugin_error(
                PluginErrorCode::UpstreamUnavailable,
                "BetaSeries answered with a server error.",
            )
            .debug(format!("HTTP {status}: {detail}"))
            .build(),
            Self::UnexpectedStatus { status, detail } => plugin_error(
                PluginErrorCode::Temporary,
                "The BetaSeries request could not be completed.",
            )
            .debug(format!("HTTP {status}: {detail}"))
            .build(),
            Self::InvalidResponse { detail } => plugin_error(
                codes::INVALID_RESPONSE,
                "BetaSeries returned a response Scryer could not read.",
            )
            .debug(detail)
            .build(),
            Self::InvalidReference => plugin_error(
                codes::ITEM_NOT_FOUND,
                "The BetaSeries subtitle reference is not valid.",
            )
            .build(),
        }
    }

    fn validation_status(&self) -> SubtitleValidateConfigStatus {
        match self {
            Self::MissingApiKey => SubtitleValidateConfigStatus::InvalidConfig,
            Self::InvalidApiKey | Self::Forbidden { .. } => {
                SubtitleValidateConfigStatus::AuthFailed
            }
            Self::RateLimited { .. } => SubtitleValidateConfigStatus::RateLimited,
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
        Ok(key) => episode_listing(&key, Lookup::Series, PROBE_TVDB_ID, 1, 1)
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
    match config::get(API_KEY_FIELD) {
        Ok(Some(value)) if !value.trim().is_empty() => Ok(value.trim().to_string()),
        _ => Err(Failure::MissingApiKey),
    }
}

// ---------------------------------------------------------------------------
// Search
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
struct EpisodesResponse {
    /// The answer to a series listing.
    #[serde(default)]
    episodes: Vec<EpisodeDto>,
    /// The answer to an episode lookup.
    #[serde(default)]
    episode: Option<EpisodeDto>,
    #[serde(default)]
    errors: Vec<ApiErrorDto>,
}

#[derive(Debug, Deserialize)]
struct EpisodeDto {
    #[serde(default)]
    thetvdb_id: Option<serde_json::Value>,
    #[serde(default)]
    season: Option<serde_json::Value>,
    #[serde(default)]
    episode: Option<serde_json::Value>,
    #[serde(default)]
    show: Option<ShowDto>,
    #[serde(default)]
    subtitles: Vec<SubtitleDto>,
}

#[derive(Debug, Deserialize)]
struct ShowDto {
    #[serde(default)]
    thetvdb_id: Option<serde_json::Value>,
}

#[derive(Clone, Debug, Deserialize)]
struct SubtitleDto {
    id: serde_json::Value,
    #[serde(default)]
    language: Option<String>,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    file: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ApiErrorDto {
    #[serde(default)]
    code: Option<serde_json::Value>,
}

async fn search(
    request: &SubtitlePluginSearchRequest,
) -> Result<Vec<SubtitlePluginCandidate>, Failure> {
    let key = api_key()?;
    if request.media_kind != SubtitleQueryMediaKind::Episode {
        return Ok(Vec::new());
    }
    let (Some(season), Some(episode)) = (
        request.season.and_then(|n| u32::try_from(n).ok()),
        request.episode.and_then(|n| u32::try_from(n).ok()),
    ) else {
        return Ok(Vec::new());
    };
    let languages = requested_languages(request);
    if languages.is_empty() {
        return Ok(Vec::new());
    }

    // Scryer's `tvdb` list holds the series id first and, for an episode, the
    // episode's own id after it, without saying which is which. The first is
    // looked up as a series. A later one is looked up as an episode: tried as
    // a series it could name an unrelated show that happens to share the
    // number.
    for (position, tvdb_id) in tvdb_ids(request).into_iter().enumerate() {
        let lookup = if position == 0 {
            Lookup::Series
        } else {
            Lookup::Episode
        };
        let Some(found) = episode_listing(&key, lookup, tvdb_id, season, episode).await? else {
            continue;
        };
        if let Some(listed) = matching_episode(found, lookup, tvdb_id, season, episode) {
            return Ok(listed
                .subtitles
                .into_iter()
                .filter_map(|subtitle| {
                    subtitle_to_candidate(subtitle, &languages, tvdb_id, season, episode)
                })
                .collect());
        }
    }
    Ok(Vec::new())
}

/// What a TVDB id is looked up as.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lookup {
    /// A series id: `shows/episodes` with the season and episode.
    Series,
    /// An episode's own id: `episodes/display`.
    Episode,
}

/// The answer for a series or an episode id, or `None` when BetaSeries has
/// nothing under that id (error 4001).
async fn episode_listing(
    key: &str,
    lookup: Lookup,
    tvdb_id: u64,
    season: u32,
    episode: u32,
) -> Result<Option<EpisodesResponse>, Failure> {
    let url = match lookup {
        Lookup::Series => episodes_url(tvdb_id, season, episode),
        Lookup::Episode => episode_url(tvdb_id),
    };
    let response = get(&url, key).await?;
    let body = response.body_bytes();
    let described = || describe_body(content_type(response.headers()), body.len());
    let parsed = scryer_plugin_pdk::json::from_slice::<EpisodesResponse>(body);
    let error_codes = parsed
        .as_ref()
        .map(|parsed| error_codes(&parsed.errors))
        .unwrap_or_default();
    if let Some(failure) = status_failure(response.status_code(), &error_codes, described) {
        return Err(failure);
    }
    if error_codes.contains(&ERROR_SHOW_NOT_FOUND) {
        return Ok(None);
    }
    let parsed = parsed.map_err(|error| Failure::InvalidResponse {
        detail: format!("{error} ({})", described()),
    })?;
    if !error_codes.is_empty() {
        return Err(Failure::ApiError {
            codes: error_codes,
            detail: described(),
        });
    }
    Ok(Some(parsed))
}

fn episodes_url(tvdb_id: u64, season: u32, episode: u32) -> String {
    format!(
        "{API_BASE}/shows/episodes?thetvdb_id={tvdb_id}&season={season}&episode={episode}&subtitles=1&v={API_VERSION}"
    )
}

fn episode_url(tvdb_id: u64) -> String {
    format!("{API_BASE}/episodes/display?thetvdb_id={tvdb_id}&subtitles=1&v={API_VERSION}")
}

/// The listed episode, when it is the requested one: of the series asked for
/// in a series listing, or the episode carrying the id in an episode lookup.
/// A field BetaSeries leaves out is not held against the answer.
fn matching_episode(
    response: EpisodesResponse,
    lookup: Lookup,
    tvdb_id: u64,
    season: u32,
    episode: u32,
) -> Option<EpisodeDto> {
    let listed: Vec<EpisodeDto> = match lookup {
        Lookup::Series => response.episodes,
        Lookup::Episode => response.episode.into_iter().collect(),
    };
    listed.into_iter().find(|listed| {
        let same_number = |value: &Option<serde_json::Value>, wanted: u32| {
            value
                .as_ref()
                .and_then(json_u64)
                .is_none_or(|found| found == u64::from(wanted))
        };
        let named_id = match lookup {
            Lookup::Series => listed
                .show
                .as_ref()
                .and_then(|show| show.thetvdb_id.as_ref()),
            Lookup::Episode => listed.thetvdb_id.as_ref(),
        };
        let same_id = named_id
            .and_then(json_u64)
            .is_none_or(|found| found == tvdb_id);
        same_number(&listed.season, season) && same_number(&listed.episode, episode) && same_id
    })
}

fn subtitle_to_candidate(
    subtitle: SubtitleDto,
    languages: &[&'static str],
    tvdb_id: u64,
    season: u32,
    episode: u32,
) -> Option<SubtitlePluginCandidate> {
    let reference = json_id(&subtitle.id)?;
    let language = subtitle
        .language
        .as_deref()
        .and_then(language_from_betaseries)?;
    if !languages.contains(&language) {
        return None;
    }
    let source = subtitle
        .source
        .as_deref()
        .map(str::trim)
        .filter(|source| !source.is_empty());
    if source.is_some_and(|source| {
        DEAD_SOURCES
            .iter()
            .any(|dead| dead.eq_ignore_ascii_case(source))
    }) {
        return None;
    }
    let file = subtitle
        .file
        .as_deref()
        .map(str::trim)
        .filter(|file| !file.is_empty())
        .map(str::to_string);

    let mut match_hints = vec![
        SubtitleMatchHint {
            kind: SubtitleMatchHintKind::ExternalId,
            value: Some(format!("tvdb:{tvdb_id}")),
        },
        SubtitleMatchHint {
            kind: SubtitleMatchHintKind::SeasonEpisode,
            value: Some(format!("S{season:02}E{episode:02}")),
        },
        SubtitleMatchHint {
            kind: SubtitleMatchHintKind::Language,
            value: Some(language.to_string()),
        },
    ];
    if let Some(file) = &file {
        match_hints.push(SubtitleMatchHint {
            kind: SubtitleMatchHintKind::Release,
            value: Some(release_name(file).to_string()),
        });
    }

    Some(SubtitlePluginCandidate {
        provider_file_id: reference,
        language: language.to_string(),
        release_info: file,
        hearing_impaired: false,
        forced: false,
        ai_translated: false,
        machine_translated: false,
        uploader: source.map(str::to_string),
        download_count: None,
        match_hints,
    })
}

/// A file name without its archive or subtitle extension.
fn release_name(file: &str) -> &str {
    const EXTENSIONS: &[&str] = &[".zip", ".rar", ".srt", ".ass", ".ssa", ".sub", ".txt"];
    EXTENSIONS
        .iter()
        .find_map(|extension| {
            file.len()
                .checked_sub(extension.len())
                .filter(|&at| file.is_char_boundary(at))
                .filter(|&at| file[at..].eq_ignore_ascii_case(extension))
                .map(|at| &file[..at])
        })
        .unwrap_or(file)
}

fn tvdb_ids(request: &SubtitlePluginSearchRequest) -> Vec<u64> {
    let mut ids = Vec::new();
    for id in ["tvdb", "tvdb_id"]
        .iter()
        .filter_map(|key| request.external_ids.get(*key))
        .flatten()
        .filter_map(|value| value.trim().parse::<u64>().ok().filter(|id| *id > 0))
    {
        if !ids.contains(&id) && ids.len() < MAX_TVDB_IDS {
            ids.push(id);
        }
    }
    ids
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
    // The file link needs no key; none is sent.
    let url = format!("https://{FILE_HOST}/srt/{reference}");
    let response = fetch_file(&url).await?;
    if let Some(failure) = status_failure(response.status, &[], || {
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
    let filename = response
        .header("content-disposition")
        .and_then(content_disposition_filename);
    let start = response.body.read(0, SIGNATURE_BYTES).map_err(not_held)?;
    let format = file_format(&start, filename.as_deref());
    let filename = filename.unwrap_or_else(|| format!("betaseries-{reference}.{format}"));
    Ok(SubtitlePluginDownloadResponse {
        content_base64: String::new(),
        held_content: Some(response.body.into_reply()),
        format: format.to_string(),
        filename: Some(filename),
        content_type,
    })
}

fn file_format(body: &[u8], filename: Option<&str>) -> &'static str {
    if body.starts_with(b"PK\x03\x04") || body.starts_with(b"PK\x05\x06") {
        return "zip";
    }
    if body.starts_with(b"Rar!\x1a\x07") {
        return "rar";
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

fn get_request(url: &str) -> HttpRequest {
    HttpRequest::new(url)
        .with_method("GET")
        .with_header("Accept", "application/json, */*")
        .with_header("User-Agent", USER_AGENT)
}

/// Fetch a file and leave it on the host.
async fn fetch_file(url: &str) -> Result<HeldResponse, Failure> {
    pace().await?;
    let response = held::http(&get_request(url), HeldBody::new(), None)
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

async fn get(url: &str, key: &str) -> Result<HttpResponse, Failure> {
    pace().await?;
    let request = get_request(url).with_header("X-BetaSeries-Key", key);
    let response = http::request::<Vec<u8>>(&request, None).map_err(|error| {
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
fn rate_limited(retry_after: Option<&str>) -> Failure {
    let delay = retry_after
        .and_then(|value| value.trim().parse::<i64>().ok())
        .unwrap_or(DEFAULT_RATE_LIMIT_SECONDS)
        .clamp(1, MAX_RATE_LIMIT_SECONDS);
    runtime::CooldownGate::new(COOLDOWN_KEY)
        .defer_for(u64::try_from(delay).unwrap_or(0).saturating_mul(1_000));
    Failure::RateLimited {
        retry_after_seconds: delay,
    }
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
    runtime::StartRateGate::new(REQUEST_GATE_KEY, 1, REQUEST_START_INTERVAL_MS)
        .acquire()
        .await
        .map_err(deferred)
}

/// The failure for an HTTP status and the error numbers of its body. A
/// `400` carrying error 4001 is not a failure: the series is unknown.
fn status_failure(
    status: u16,
    error_codes: &[i64],
    detail: impl FnOnce() -> String,
) -> Option<Failure> {
    if error_codes.contains(&ERROR_NO_API_KEY_OR_INVALID) {
        return Some(Failure::InvalidApiKey);
    }
    match status {
        200..=299 => None,
        400 if error_codes.contains(&ERROR_SHOW_NOT_FOUND) => None,
        400 => Some(Failure::ApiError {
            codes: error_codes.to_vec(),
            detail: detail(),
        }),
        401 | 403 => Some(Failure::Forbidden { status }),
        404 | 410 => Some(Failure::NotFound { detail: detail() }),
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

fn error_codes(errors: &[ApiErrorDto]) -> Vec<i64> {
    errors
        .iter()
        .filter_map(|error| error.code.as_ref())
        .filter_map(|code| match code {
            serde_json::Value::Number(number) => number.as_i64(),
            serde_json::Value::String(text) => text.trim().parse().ok(),
            _ => None,
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Identifiers and languages
// ---------------------------------------------------------------------------

fn is_valid_reference(id: &str) -> bool {
    !id.is_empty() && id.len() <= MAX_REFERENCE_CHARS && id.bytes().all(|b| b.is_ascii_digit())
}

fn json_u64(value: &serde_json::Value) -> Option<u64> {
    match value {
        serde_json::Value::Number(number) => number.as_u64(),
        serde_json::Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

fn json_id(value: &serde_json::Value) -> Option<String> {
    json_u64(value)
        .map(|id| id.to_string())
        .filter(|id| is_valid_reference(id))
}

/// Scryer's code and BetaSeries' language tag: `VO` is the original
/// version, which BetaSeries lists for English, and `VF` is French.
const LANGUAGES: &[(&str, &str)] = &[("eng", "vo"), ("fra", "vf")];

fn language_from_betaseries(tag: &str) -> Option<&'static str> {
    let tag = tag.trim().to_ascii_lowercase();
    LANGUAGES
        .iter()
        .find(|(_, known)| *known == tag)
        .map(|(scryer, _)| *scryer)
}

fn requested_languages(request: &SubtitlePluginSearchRequest) -> Vec<&'static str> {
    let mut seen = BTreeSet::new();
    request
        .languages
        .iter()
        .filter_map(
            |code| match code.trim().replace('_', "-").to_ascii_lowercase().as_str() {
                "en" | "eng" | "en-us" | "en-gb" => Some("eng"),
                "fr" | "fra" | "fre" | "fr-fr" | "fr-ca" => Some("fra"),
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

    use std::collections::BTreeMap;

    fn request() -> SubtitlePluginSearchRequest {
        SubtitlePluginSearchRequest {
            media_kind: SubtitleQueryMediaKind::Episode,
            facet: Some("series".to_string()),
            file_hash: None,
            imdb_id: None,
            series_imdb_id: None,
            title: "Synthetic Harbor".to_string(),
            title_aliases: vec![],
            title_candidates: vec![],
            year: Some(2011),
            season: Some(1),
            episode: Some(4),
            absolute_episode: None,
            community_entry: None,
            external_ids: BTreeMap::from([(
                "tvdb".to_string(),
                vec!["424242".to_string(), "9000001".to_string()],
            )]),
            languages: vec!["fr".to_string(), "eng".to_string(), "deu".to_string()],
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

    /// The `shows/episodes` answer as Bazarr reads it, with synthetic values.
    const EPISODES_FIXTURE: &str = r#"{
        "episodes": [{
            "id": 55, "season": 1, "episode": 4,
            "show": {"id": 7, "thetvdb_id": 424242, "title": "Synthetic Harbor"},
            "subtitles": [
                {"id": 1001, "language": "VF", "source": "addic7ed", "file": "Synthetic.Harbor.104.VF.zip", "url": "https://www.betaseries.com/srt/1001", "quality": 3},
                {"id": "1002", "language": "VO", "source": "tvsubtitles", "file": "Synthetic.Harbor.S01E04.720p.srt"},
                {"id": 1003, "language": "VF", "source": "seriessub", "file": "Synthetic.Harbor.104.VF.zip"},
                {"id": 1004, "language": "VOVF", "source": "addic7ed", "file": "dual.zip"},
                {"id": "x", "language": "VO", "source": "addic7ed", "file": "bad-id.srt"}
            ]
        }],
        "errors": []
    }"#;

    #[test]
    fn descriptor_asks_for_a_key_and_names_every_host() {
        let ProviderDescriptor::Subtitle(subtitle) = descriptor().provider else {
            panic!("a subtitle descriptor");
        };
        assert_eq!(subtitle.provider_type, "betaseries");
        assert_eq!(subtitle.config_fields[0].key, "api_key");
        assert!(subtitle.config_fields[0].required);
        assert_eq!(
            subtitle.allowed_hosts,
            vec![
                "api.betaseries.com".to_string(),
                "www.betaseries.com".to_string(),
                "subtitles.betaseries.com".to_string()
            ]
        );
        assert_eq!(
            subtitle.capabilities.supported_media_kinds,
            vec![SubtitleQueryMediaKind::Episode]
        );
    }

    #[test]
    fn languages_are_english_and_french() {
        assert_eq!(requested_languages(&request()), vec!["fra", "eng"]);
        assert_eq!(language_from_betaseries("VO"), Some("eng"));
        assert_eq!(language_from_betaseries(" vf "), Some("fra"));
        assert_eq!(language_from_betaseries("VOVF"), None);
    }

    #[test]
    fn the_listing_url_names_the_series_and_episode() {
        assert_eq!(
            episodes_url(424242, 1, 4),
            "https://api.betaseries.com/shows/episodes?thetvdb_id=424242&season=1&episode=4&subtitles=1&v=3.0"
        );
    }

    #[test]
    fn listed_subtitles_become_candidates() {
        let response: EpisodesResponse =
            serde_json::from_str(EPISODES_FIXTURE).expect("fixture parses");
        let listed = matching_episode(response, Lookup::Series, 424242, 1, 4).expect("the episode");
        let languages = requested_languages(&request());
        let candidates: Vec<SubtitlePluginCandidate> = listed
            .subtitles
            .into_iter()
            .filter_map(|subtitle| subtitle_to_candidate(subtitle, &languages, 424242, 1, 4))
            .collect();
        let ids: Vec<&str> = candidates
            .iter()
            .map(|candidate| candidate.provider_file_id.as_str())
            .collect();
        // seriessub's files are gone, VOVF is no single language, and "x" is
        // no BetaSeries id.
        assert_eq!(ids, vec!["1001", "1002"]);
        assert_eq!(candidates[0].language, "fra");
        assert_eq!(candidates[0].uploader.as_deref(), Some("addic7ed"));
        assert!(candidates[0].match_hints.iter().any(|hint| {
            hint.kind == SubtitleMatchHintKind::Release
                && hint.value.as_deref() == Some("Synthetic.Harbor.104.VF")
        }));
        assert_eq!(candidates[1].language, "eng");
    }

    #[test]
    fn an_answer_for_another_series_or_episode_is_not_used() {
        let parse = || -> EpisodesResponse {
            serde_json::from_str(EPISODES_FIXTURE).expect("fixture parses")
        };
        // A series listing that names another series is not this series.
        assert!(matching_episode(parse(), Lookup::Series, 9000001, 1, 4).is_none());
        assert!(matching_episode(parse(), Lookup::Series, 424242, 1, 5).is_none());
        assert!(matching_episode(parse(), Lookup::Series, 424242, 2, 4).is_none());
        // Fields BetaSeries leaves out are not held against the answer.
        let bare: EpisodesResponse =
            serde_json::from_str(r#"{"episodes":[{"subtitles":[]}],"errors":[]}"#).expect("parses");
        assert!(matching_episode(bare, Lookup::Series, 1, 1, 1).is_some());
    }

    #[test]
    fn an_episode_id_is_looked_up_as_an_episode() {
        assert_eq!(
            episode_url(9000001),
            "https://api.betaseries.com/episodes/display?thetvdb_id=9000001&subtitles=1&v=3.0"
        );
        let parse =
            |body: &str| -> EpisodesResponse { serde_json::from_str(body).expect("parses") };
        let answer = r#"{"episode":{"thetvdb_id":9000001,"season":1,"episode":4,"show":{"thetvdb_id":424242},"subtitles":[{"id":1001,"language":"VF","source":"addic7ed","file":"Synthetic.Harbor.104.VF.srt"}]},"errors":[]}"#;
        let listed = matching_episode(parse(answer), Lookup::Episode, 9000001, 1, 4)
            .expect("the episode carrying the id");
        assert_eq!(listed.subtitles.len(), 1);
        // The episode it names is another number, or another episode's id.
        assert!(matching_episode(parse(answer), Lookup::Episode, 9000001, 1, 5).is_none());
        assert!(matching_episode(parse(answer), Lookup::Episode, 9000002, 1, 4).is_none());
        // A series listing is never read as the answer to an episode lookup:
        // a series that shares the episode's number is another show.
        let series_answer: EpisodesResponse =
            serde_json::from_str(EPISODES_FIXTURE).expect("fixture parses");
        assert!(matching_episode(series_answer, Lookup::Episode, 424242, 1, 4).is_none());
    }

    #[test]
    fn tvdb_ids_keep_order_and_drop_extras() {
        assert_eq!(tvdb_ids(&request()), vec![424242, 9000001]);
        let mut three = request();
        three.external_ids = BTreeMap::from([(
            "tvdb".to_string(),
            vec!["1".into(), "junk".into(), "2".into(), "3".into()],
        )]);
        assert_eq!(tvdb_ids(&three), vec![1, 2]);
    }

    #[test]
    fn error_numbers_decide_the_failure() {
        let parse = |body: &str| -> Vec<i64> {
            let parsed: EpisodesResponse = serde_json::from_str(body).expect("parses");
            error_codes(&parsed.errors)
        };
        let invalid_key = parse(r#"{"errors":[{"code":1001,"text":"anything"}]}"#);
        assert_eq!(
            status_failure(400, &invalid_key, String::new),
            Some(Failure::InvalidApiKey)
        );
        let unknown_show = parse(r#"{"errors":[{"code":"4001"}]}"#);
        assert_eq!(status_failure(400, &unknown_show, String::new), None);
        let other = parse(r#"{"errors":[{"code":2001}]}"#);
        assert!(matches!(
            status_failure(400, &other, String::new),
            Some(Failure::ApiError { .. })
        ));
        assert_eq!(status_failure(200, &[], String::new), None);
        assert!(matches!(
            status_failure(404, &[], String::new),
            Some(Failure::NotFound { .. })
        ));
        assert!(matches!(
            status_failure(503, &[], String::new),
            Some(Failure::Upstream { status: 503, .. })
        ));
    }

    #[test]
    fn failures_reach_the_host_as_codes() {
        assert_eq!(
            Failure::InvalidApiKey.into_plugin_error().code,
            PluginErrorCode::from(codes::INVALID_API_KEY)
        );
        assert_eq!(
            Failure::MissingApiKey.into_plugin_error().code,
            PluginErrorCode::InvalidConfig
        );
        let limited = Failure::RateLimited {
            retry_after_seconds: 12,
        }
        .into_plugin_error();
        assert_eq!(limited.code, PluginErrorCode::RateLimited);
        assert_eq!(limited.retry_after_seconds, Some(12));
        assert_eq!(
            Failure::InvalidApiKey.validation_status(),
            SubtitleValidateConfigStatus::AuthFailed
        );
        assert_eq!(
            Failure::Transport {
                tls: false,
                detail: String::new()
            }
            .validation_status(),
            SubtitleValidateConfigStatus::Unreachable
        );
    }

    #[test]
    fn downloads_keep_their_format_and_name() {
        assert_eq!(file_format(b"PK\x03\x04rest", None), "zip");
        assert_eq!(
            file_format(b"1\n00:00:01,000", Some("Synthetic.srt")),
            "srt"
        );
        assert_eq!(file_format(b"[Script Info]", Some("Synthetic.ass")), "ass");
        assert_eq!(
            content_disposition_filename("attachment; filename=\"Synthetic.Harbor.104.VF.zip\"")
                .as_deref(),
            Some("Synthetic.Harbor.104.VF.zip")
        );
        assert_eq!(
            release_name("Synthetic.Harbor.S01E04.720p.SRT"),
            "Synthetic.Harbor.S01E04.720p"
        );
        assert!(is_valid_reference("1001"));
        assert!(!is_valid_reference("10/01"));
    }
}
