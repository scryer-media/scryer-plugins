//! Subvault subtitles, as a WASI Preview 2 component.
//!
//! Subvault (named Gestdown until 2026) is a public REST API over the
//! Addic7ed TV subtitle catalog. It needs no account. The plugin implements
//! `scryer:subtitle/subtitle-provider@1.2.0` and uses three documented
//! endpoints:
//!
//! * `GET /shows/external/tvdb/{tvdbId}` and `GET /shows/search/{name}` to
//!   find Subvault's show id;
//! * `GET /subtitles/get/{showId}/{season}/{episode}/{language}` for one
//!   episode in one language;
//! * `GET /subtitles/download/{subtitleId}` for the file itself.
//!
//! Subvault covers TV episodes only. Results come back per language, so a
//! search makes one show lookup and then one request per wanted language.
//!
//! Requests are paced inside the plugin. Subvault applies a per-address token
//! bucket and answers `429` with a `Retry-After` in seconds; the plugin keeps
//! a start-rate gate below that bucket's refill rate and, after a `429`, a
//! shared cooldown for the time the server asked for.
//!
//! Every failure reaches Scryer as a typed [`PluginError`]. The plugin decides
//! from HTTP status codes and parsed fields only, never from response text.

use std::collections::BTreeSet;

use scryer_plugin_pdk::held::{self, HeldBody, HeldResponse};
use scryer_plugin_pdk::json::{content_type, describe_body};
use scryer_plugin_pdk::sdk::command::{PluginSubtitleCommand, PluginSubtitleCommandResult};
use scryer_plugin_pdk::{HttpRequest, HttpResponse, codes, http, plugin_error, runtime};
use scryer_plugin_sdk::current_sdk_constraint;
use scryer_plugin_sdk::{
    PluginDescriptor, PluginError, PluginErrorCode, PluginResult, ProviderDescriptor, SDK_VERSION,
    SubtitleCapabilities, SubtitleDescriptor, SubtitleMatchHint, SubtitleMatchHintKind,
    SubtitlePluginCandidate, SubtitlePluginDownloadRequest, SubtitlePluginDownloadResponse,
    SubtitlePluginSearchRequest, SubtitlePluginSearchResponse,
    SubtitlePluginValidateConfigResponse, SubtitleProviderMode, SubtitleQueryMediaKind,
    SubtitleValidateConfigStatus,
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

const PROVIDER_TYPE: &str = "subvault";
const API_HOST: &str = "api.subvault.tv";
const API_BASE: &str = "https://api.subvault.tv";
/// Enough of a file for [`download_format`] to recognise an archive.
const SIGNATURE_BYTES: usize = 8;
const USER_AGENT: &str = concat!("Scryer-Subvault/", env!("CARGO_PKG_VERSION"));

/// The show the validation probe looks up by TVDB id. Any id answers `200`
/// or `404` from a healthy API; both prove the endpoint is reachable.
const PROBE_TVDB_ID: u64 = 73739;

/// Subvault refills its per-address bucket at 50 requests a minute. One start
/// every 1.3 s stays under that refill rate, so a long run of searches never
/// drains the bucket.
const REQUEST_START_INTERVAL_MS: u64 = 1_300;
const REQUEST_GATE_KEY: &str = "subvault.request-start";
const COOLDOWN_KEY: &str = "subvault.cooldown";
/// The cooldown after a `429` that carries no usable `Retry-After`.
const DEFAULT_RATE_LIMIT_SECONDS: i64 = 60;
/// How long to wait after a `423` before asking again.
const LOCKED_RETRY_SECONDS: i64 = 30;
/// The longest `Retry-After` the plugin honours as given.
const MAX_RATE_LIMIT_SECONDS: i64 = 3_600;

/// One request per language: this bounds a single search.
const MAX_LANGUAGES_PER_SEARCH: usize = 10;
/// Subvault rejects show searches shorter than this.
const MIN_SEARCH_TERM_CHARS: usize = 3;
/// Subvault ids are base62, and season-pack ids add `sp_`, `_entry_` and
/// `_ep_` parts. Anything else is not a reference this plugin issued.
const MAX_REFERENCE_CHARS: usize = 128;
/// Scryer sends the series and the episode TVDB id at most.
const MAX_TVDB_IDS: usize = 2;
const UNCATALOGED_PACK_MARKER: &str = "_ep_";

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
                    "Subvault is a catalog subtitle provider and cannot generate subtitles",
                )
                .debug("SubtitleProviderMode::Catalog advertises no generate capability")
                .build(),
            ))
        }
        PluginSubtitleCommand::Sync(_) => PluginSubtitleCommandResult::Sync(PluginResult::Err(
            plugin_error(
                PluginErrorCode::Unsupported,
                "Subvault cannot align subtitles",
            )
            .debug("SubtitleCapabilities::sync is None for this provider")
            .build(),
        )),
        PluginSubtitleCommand::Cleanup(_) => {
            PluginSubtitleCommandResult::Cleanup(PluginResult::Err(
                plugin_error(
                    PluginErrorCode::Unsupported,
                    "Subvault cannot repair subtitles",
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
        name: "Subvault".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        sdk_version: SDK_VERSION.to_string(),
        sdk_constraint: current_sdk_constraint(),
        socket_permissions: vec![],
        settings: vec![],
        provider: ProviderDescriptor::Subtitle(SubtitleDescriptor {
            provider_type: PROVIDER_TYPE.to_string(),
            provider_aliases: vec![],
            // Subvault's API is public: there is nothing to configure.
            config_fields: vec![],
            default_base_url: Some(API_BASE.to_string()),
            allowed_hosts: vec![API_HOST.to_string()],
            capabilities: SubtitleCapabilities {
                mode: SubtitleProviderMode::Catalog,
                supported_media_kinds: vec![SubtitleQueryMediaKind::Episode],
                recommended_facets: vec!["series".to_string()],
                supports_hash_lookup: false,
                // The API marks hearing-impaired files but has no forced flag.
                supports_forced: false,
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

/// Every way a Subvault call can fail, decided from status codes and parsed
/// fields.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Failure {
    /// The host could not complete the request.
    Transport { tls: bool, detail: String },
    /// The host did not hand the file over, for a reason other than an
    /// unreachable service.
    NotFetched {
        code: PluginErrorCode,
        detail: String,
    },
    /// `429`, or the plugin's own pacing could not start a request before the
    /// operation's deadline.
    RateLimited { retry_after_seconds: Option<i64> },
    /// `404` or `410`, or a `400` for a download id Subvault cannot serve.
    NotFound { detail: String },
    /// `423`: Subvault could not use the request right now. Its search answers
    /// this for a language it cannot parse and while a show is refreshing.
    Locked,
    /// A `5xx`.
    Upstream { status: u16, detail: String },
    /// Any other status.
    UnexpectedStatus { status: u16, detail: String },
    /// A `200` whose body is not the documented shape.
    InvalidResponse { detail: String },
    /// A download reference this plugin never issued.
    InvalidReference,
}

impl Failure {
    fn into_plugin_error(self) -> PluginError {
        match self {
            Self::Transport { tls: true, detail } => plugin_error(
                codes::TLS_ERROR,
                "A secure connection to Subvault could not be established.",
            )
            .debug(detail)
            .build(),
            Self::Transport { tls: false, detail } => plugin_error(
                PluginErrorCode::UpstreamUnavailable,
                "Subvault could not be reached.",
            )
            .debug(detail)
            .build(),
            Self::NotFetched { code, detail } => {
                plugin_error(code, "The Subvault file could not be fetched.")
                    .debug(detail)
                    .build()
            }
            Self::RateLimited {
                retry_after_seconds,
            } => {
                let mut builder = plugin_error(
                    PluginErrorCode::RateLimited,
                    "Subvault is rate limiting requests.",
                );
                if let Some(seconds) = retry_after_seconds {
                    builder = builder.retry_after_seconds(seconds);
                }
                builder.build()
            }
            Self::NotFound { detail } => plugin_error(
                codes::ITEM_NOT_FOUND,
                "The Subvault subtitle no longer exists.",
            )
            .debug(detail)
            .build(),
            Self::Locked => plugin_error(
                PluginErrorCode::Temporary,
                "Subvault could not serve this request right now.",
            )
            .debug("Subvault answered HTTP 423")
            .retry_after_seconds(LOCKED_RETRY_SECONDS)
            .build(),
            Self::Upstream { status, detail } => plugin_error(
                PluginErrorCode::UpstreamUnavailable,
                "Subvault answered with a server error.",
            )
            .debug(format!("HTTP {status}: {detail}"))
            .build(),
            Self::UnexpectedStatus { status, detail } => plugin_error(
                PluginErrorCode::Temporary,
                "The Subvault request could not be completed.",
            )
            .debug(format!("HTTP {status}: {detail}"))
            .build(),
            Self::InvalidResponse { detail } => plugin_error(
                codes::INVALID_RESPONSE,
                "Subvault returned a response Scryer could not read.",
            )
            .debug(detail)
            .build(),
            Self::InvalidReference => plugin_error(
                codes::ITEM_NOT_FOUND,
                "The Subvault subtitle reference is not valid.",
            )
            .build(),
        }
    }

    fn validation_status(&self) -> SubtitleValidateConfigStatus {
        match self {
            Self::Transport { .. } | Self::NotFetched { .. } | Self::Upstream { .. } => {
                SubtitleValidateConfigStatus::Unreachable
            }
            Self::RateLimited { .. } => SubtitleValidateConfigStatus::RateLimited,
            Self::NotFound { .. }
            | Self::Locked
            | Self::UnexpectedStatus { .. }
            | Self::InvalidResponse { .. }
            | Self::InvalidReference => SubtitleValidateConfigStatus::Unsupported,
        }
    }

    fn retry_after_seconds(&self) -> Option<i64> {
        match self {
            Self::RateLimited {
                retry_after_seconds,
            } => *retry_after_seconds,
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// Validate
// ---------------------------------------------------------------------------

async fn validate_config() -> SubtitlePluginValidateConfigResponse {
    let url = format!("{API_BASE}/shows/external/tvdb/{PROBE_TVDB_ID}");
    let outcome = match get(&url).await {
        Ok(response) => classify_status(&response).map(|_| ()),
        Err(failure) => Err(failure),
    };
    match outcome {
        // A show Subvault does not know is still a healthy answer.
        Ok(()) | Err(Failure::NotFound { .. }) => SubtitlePluginValidateConfigResponse {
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

// ---------------------------------------------------------------------------
// Search
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct ShowSearchResponse {
    #[serde(default)]
    shows: Vec<ShowDto>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ShowDto {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    tv_db_id: Option<i64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SubtitleSearchResponse {
    #[serde(default)]
    matching_subtitles: Vec<SubtitleDto>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SubtitleDto {
    subtitle_id: String,
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    completed: bool,
    #[serde(default)]
    hearing_impaired: bool,
    #[serde(default)]
    download_count: Option<i64>,
    #[serde(default)]
    qualities: Vec<String>,
    #[serde(default)]
    release: Option<String>,
}

/// How the show was found, carried into each candidate's match hints.
#[derive(Clone, Debug, PartialEq, Eq)]
enum ShowMatch {
    Tvdb(u64),
    Title(String),
}

#[derive(Clone, Debug)]
struct ResolvedShow {
    id: String,
    matched_by: ShowMatch,
}

async fn search(
    request: &SubtitlePluginSearchRequest,
) -> Result<Vec<SubtitlePluginCandidate>, Failure> {
    let Some((season, episode)) = episode_numbers(request) else {
        return Ok(Vec::new());
    };
    let languages = requested_languages(request);
    if languages.is_empty() {
        return Ok(Vec::new());
    }
    let Some(show) = resolve_show(request).await? else {
        return Ok(Vec::new());
    };

    let mut candidates = Vec::new();
    for language in &languages {
        let url = episode_url(&show.id, season, episode, language.query);
        let response = match get_json::<SubtitleSearchResponse>(&url).await {
            Ok(response) => response,
            // The show disappeared between the lookup and this request.
            Err(Failure::NotFound { .. }) => return Ok(candidates),
            Err(failure) => return Err(failure),
        };
        candidates.extend(subtitles_to_candidates(
            response.matching_subtitles,
            language.scryer,
            &show.matched_by,
            season,
            episode,
        ));
    }
    Ok(candidates)
}

/// Season and episode, for an episode search. Subvault has no absolute
/// numbering and no movies.
fn episode_numbers(request: &SubtitlePluginSearchRequest) -> Option<(u32, u32)> {
    if request.media_kind != SubtitleQueryMediaKind::Episode {
        return None;
    }
    let season = u32::try_from(request.season?).ok()?;
    let episode = u32::try_from(request.episode?).ok()?;
    Some((season, episode))
}

async fn resolve_show(
    request: &SubtitlePluginSearchRequest,
) -> Result<Option<ResolvedShow>, Failure> {
    // Scryer's `tvdb` list holds the series id first and, for an episode, the
    // episode's own id after it, without saying which is which. The first id
    // is taken as the series. A later id shares its number space with other
    // shows' series ids, so the show it finds is accepted only when its name
    // is also the requested title.
    let tvdb_ids = tvdb_ids(request);
    let wanted = wanted_titles(request);
    for (position, &tvdb_id) in tvdb_ids.iter().enumerate() {
        let url = format!("{API_BASE}/shows/external/tvdb/{tvdb_id}");
        match get_json::<ShowSearchResponse>(&url).await {
            Ok(response) => {
                if let Some(show) = select_tvdb_show(&response.shows, tvdb_id, &wanted)
                    && tvdb_show_is_trusted(position, show, &wanted)
                {
                    return Ok(Some(ResolvedShow {
                        id: show.id.clone(),
                        matched_by: ShowMatch::Tvdb(tvdb_id),
                    }));
                }
            }
            // Subvault does not know this TVDB id; the next one, or its name
            // search, may still find the show.
            Err(Failure::NotFound { .. }) => {}
            Err(failure) => return Err(failure),
        }
    }

    let Some(term) = search_term(request) else {
        return Ok(None);
    };
    let url = format!("{API_BASE}/shows/search/{}", encode_path_segment(&term));
    let shows = match get_json::<ShowSearchResponse>(&url).await {
        Ok(response) => response.shows,
        Err(Failure::NotFound { .. }) => return Ok(None),
        Err(failure) => return Err(failure),
    };
    Ok(
        select_title_show(&shows, request, &tvdb_ids).map(|show| ResolvedShow {
            id: show.id.clone(),
            matched_by: ShowMatch::Title(show.name.clone()),
        }),
    )
}

/// The TVDB ids Scryer sent, in order, without duplicates, at most
/// [`MAX_TVDB_IDS`].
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

/// Whether the show found for the TVDB id at `position` in Scryer's list is
/// taken as the requested series: always for the first id, and for a later
/// one only when the show is named like the request.
fn tvdb_show_is_trusted(position: usize, show: &ShowDto, wanted: &BTreeSet<String>) -> bool {
    position == 0 || wanted.contains(&normalize_title(&show.name))
}

/// The show a TVDB lookup answered with. Several shows carrying the id are
/// the same series listed more than once: the one named like the request is
/// preferred, else the first.
fn select_tvdb_show<'a>(
    shows: &'a [ShowDto],
    tvdb_id: u64,
    wanted: &BTreeSet<String>,
) -> Option<&'a ShowDto> {
    let usable = |show: &&ShowDto| is_valid_show_id(&show.id);
    let exact: Vec<&ShowDto> = shows
        .iter()
        .filter(usable)
        .filter(|show| show.tv_db_id.and_then(|id| u64::try_from(id).ok()) == Some(tvdb_id))
        .collect();
    match exact.as_slice() {
        [show] => Some(show),
        [] => match shows.iter().filter(usable).collect::<Vec<_>>().as_slice() {
            // A lone answer without an id of its own is still the answer to
            // this lookup.
            [show] if show.tv_db_id.is_none() => Some(show),
            _ => None,
        },
        several => several
            .iter()
            .find(|show| wanted.contains(&normalize_title(&show.name)))
            .or(several.first())
            .copied(),
    }
}

/// The requested title, its aliases and candidates in normalized form, each
/// also with the year appended (Addic7ed names remakes "Show (2005)").
fn wanted_titles(request: &SubtitlePluginSearchRequest) -> BTreeSet<String> {
    let mut wanted = BTreeSet::new();
    for title in std::iter::once(&request.title)
        .chain(request.title_aliases.iter())
        .chain(request.title_candidates.iter())
    {
        let normalized = normalize_title(title);
        if normalized.is_empty() {
            continue;
        }
        if let Some(year) = request.year {
            wanted.insert(format!("{normalized} {year}"));
        }
        wanted.insert(normalized);
    }
    wanted
}

/// The name to send to Subvault's show search: the title, else the first
/// alias long enough for the endpoint.
fn search_term(request: &SubtitlePluginSearchRequest) -> Option<String> {
    std::iter::once(&request.title)
        .chain(request.title_aliases.iter())
        .chain(request.title_candidates.iter())
        .map(|title| title.trim())
        .find(|title| title.chars().count() >= MIN_SEARCH_TERM_CHARS)
        .map(str::to_string)
}

/// The one show whose name is the requested title, an alias, or one of them
/// followed by the year (Addic7ed names remakes "Show (2005)").
///
/// A show that names a different TVDB id than the request is never chosen,
/// and two equally good names are refused rather than guessed between.
fn select_title_show<'a>(
    shows: &'a [ShowDto],
    request: &SubtitlePluginSearchRequest,
    tvdb_ids: &[u64],
) -> Option<&'a ShowDto> {
    let wanted = wanted_titles(request);

    let matches: Vec<&ShowDto> = shows
        .iter()
        .filter(|show| is_valid_show_id(&show.id))
        .filter(|show| wanted.contains(&normalize_title(&show.name)))
        // A show carrying a TVDB id none of Scryer's ids name is another show.
        .filter(
            |show| match show.tv_db_id.and_then(|id| u64::try_from(id).ok()) {
                Some(found) if !tvdb_ids.is_empty() => tvdb_ids.contains(&found),
                _ => true,
            },
        )
        .collect();
    match matches.as_slice() {
        [show] => Some(show),
        _ => None,
    }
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
            // "Grey's" and "Greys" are the same show.
        } else {
            pending_space = true;
        }
    }
    normalized
}

fn episode_url(show_id: &str, season: u32, episode: u32, language: &str) -> String {
    let language = encode_path_segment(language);
    format!("{API_BASE}/subtitles/get/{show_id}/{season}/{episode}/{language}")
}

fn subtitles_to_candidates(
    subtitles: Vec<SubtitleDto>,
    language: &str,
    matched_by: &ShowMatch,
    season: u32,
    episode: u32,
) -> Vec<SubtitlePluginCandidate> {
    subtitles
        .into_iter()
        // Subvault lists files still being translated; they are not usable.
        .filter(|subtitle| subtitle.completed)
        // An uncatalogued season pack only *may* hold the episode.
        .filter(|subtitle| !subtitle.subtitle_id.contains(UNCATALOGED_PACK_MARKER))
        .filter(|subtitle| is_valid_reference(&subtitle.subtitle_id))
        .map(|subtitle| subtitle_to_candidate(subtitle, language, matched_by, season, episode))
        .collect()
}

fn subtitle_to_candidate(
    subtitle: SubtitleDto,
    language: &str,
    matched_by: &ShowMatch,
    season: u32,
    episode: u32,
) -> SubtitlePluginCandidate {
    // `version` can name several releases, comma separated.
    let versions: Vec<&str> = subtitle
        .version
        .as_deref()
        .unwrap_or_default()
        .split(',')
        .filter_map(non_empty)
        .collect();
    let joined_versions = (!versions.is_empty()).then(|| versions.join(", "));
    let release_info = subtitle
        .release
        .as_deref()
        .and_then(non_empty)
        .or(joined_versions.as_deref())
        .map(|release| {
            let qualities: Vec<&str> = subtitle
                .qualities
                .iter()
                .filter_map(|quality| non_empty(quality))
                .collect();
            if qualities.is_empty() {
                release.to_string()
            } else {
                format!("{release} {}", qualities.join(" "))
            }
        });

    let mut match_hints = vec![
        match matched_by {
            ShowMatch::Tvdb(id) => SubtitleMatchHint {
                kind: SubtitleMatchHintKind::ExternalId,
                value: Some(format!("tvdb:{id}")),
            },
            ShowMatch::Title(name) => SubtitleMatchHint {
                kind: SubtitleMatchHintKind::Title,
                value: Some(name.clone()),
            },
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
    for version in versions {
        match_hints.push(SubtitleMatchHint {
            kind: SubtitleMatchHintKind::Release,
            value: Some(version.to_string()),
        });
    }

    SubtitlePluginCandidate {
        provider_file_id: subtitle.subtitle_id,
        language: language.to_string(),
        release_info,
        hearing_impaired: subtitle.hearing_impaired,
        forced: false,
        ai_translated: false,
        machine_translated: false,
        uploader: None,
        download_count: subtitle.download_count,
        match_hints,
    }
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
    let url = format!("{API_BASE}/subtitles/download/{reference}");
    let response = fetch_file(&url).await?;
    let detail = || {
        describe_body(
            response.header("content-type"),
            usize::try_from(response.body.len()).unwrap_or(usize::MAX),
        )
    };
    // A malformed or retired id is a `400`; either way the file is gone.
    if response.status == 400 {
        return Err(Failure::NotFound { detail: detail() });
    }
    if let Some(failure) = status_failure(response.status, detail) {
        return Err(failure);
    }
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
    let format = download_format(&start, content_type.as_deref(), filename.as_deref());
    let filename = filename.unwrap_or_else(|| format!("{reference}.{format}"));
    Ok(SubtitlePluginDownloadResponse {
        content_base64: String::new(),
        held_content: Some(response.body.into_reply()),
        format: format.to_string(),
        filename: Some(filename),
        content_type,
    })
}

/// `zip` for a season pack, else `srt`: the two things Subvault serves.
fn download_format(
    body: &[u8],
    content_type: Option<&str>,
    filename: Option<&str>,
) -> &'static str {
    let zip_type = matches!(
        content_type,
        Some("application/zip" | "application/x-zip-compressed")
    );
    let zip_name = filename
        .map(|name| name.to_ascii_lowercase().ends_with(".zip"))
        .unwrap_or(false);
    if zip_type || zip_name || body.starts_with(b"PK\x03\x04") {
        "zip"
    } else {
        "srt"
    }
}

/// The file name from a `Content-Disposition`, preferring the RFC 5987
/// `filename*` form. Only the last path component is kept.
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
// HTTP
// ---------------------------------------------------------------------------

/// One paced GET. The cooldown a `429` left behind is honoured first, then
/// the start-rate gate.
fn get_request(url: &str, accept: &str) -> HttpRequest {
    HttpRequest::new(url)
        .with_method("GET")
        .with_header("Accept", accept)
        .with_header("User-Agent", USER_AGENT)
}

/// Fetch a file and leave it on the host.
async fn fetch_file(url: &str) -> Result<HeldResponse, Failure> {
    pace().await?;
    let response = held::http(&get_request(url, "*/*"), HeldBody::new(), None)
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

async fn get(url: &str) -> Result<HttpResponse, Failure> {
    pace().await?;
    let request = get_request(url, "application/json");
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
    let seconds = retry_after
        .and_then(parse_retry_after)
        .unwrap_or(DEFAULT_RATE_LIMIT_SECONDS);
    runtime::CooldownGate::new(COOLDOWN_KEY)
        .defer_for(u64::try_from(seconds).unwrap_or(0).saturating_mul(1_000));
    Failure::RateLimited {
        retry_after_seconds: Some(seconds),
    }
}

async fn pace() -> Result<(), Failure> {
    let deferred = |wait: runtime::DeadlineExceeded| Failure::RateLimited {
        retry_after_seconds: Some(
            i64::try_from(wait.retry_after_ms.div_ceil(1_000))
                .unwrap_or(MAX_RATE_LIMIT_SECONDS)
                .max(1),
        ),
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

async fn get_json<T: serde::de::DeserializeOwned>(url: &str) -> Result<T, Failure> {
    let response = get(url).await?;
    classify_status(&response)?;
    scryer_plugin_pdk::json::from_slice(response.body_bytes()).map_err(|error| {
        Failure::InvalidResponse {
            detail: format!("{url}: {error}"),
        }
    })
}

/// `Ok` for a `2xx`, else the failure the status means. A `429` never gets
/// here: [`get`] has already turned it into a cooldown.
fn classify_status(response: &HttpResponse) -> Result<&HttpResponse, Failure> {
    status_failure(response.status_code(), || debug_body(response)).map_or(Ok(response), Err)
}

fn status_failure(status: u16, detail: impl FnOnce() -> String) -> Option<Failure> {
    match status {
        200..=299 => None,
        404 | 410 => Some(Failure::NotFound { detail: detail() }),
        423 => Some(Failure::Locked),
        429 => Some(Failure::RateLimited {
            retry_after_seconds: None,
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

/// Subvault sends `Retry-After` as whole seconds.
fn parse_retry_after(value: &str) -> Option<i64> {
    value
        .trim()
        .parse::<i64>()
        .ok()
        .filter(|seconds| *seconds > 0)
        .map(|seconds| seconds.min(MAX_RATE_LIMIT_SECONDS))
}

fn debug_body(response: &HttpResponse) -> String {
    describe_body(content_type(response.headers()), response.body_len())
}

// ---------------------------------------------------------------------------
// Identifiers
// ---------------------------------------------------------------------------

/// Subvault show ids are base62 strings.
fn is_valid_show_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_REFERENCE_CHARS
        && id.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// A subtitle id: base62, or a season-pack id built from base62 parts joined
/// by underscores. It becomes one URL path segment, so nothing else passes.
fn is_valid_reference(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_REFERENCE_CHARS
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn encode_path_segment(input: &str) -> String {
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

/// Scryer's language code and the language segment Subvault's search takes.
///
/// Subvault resolves the segment to a .NET culture and keeps the subtitles
/// whose culture name equals it, so a regional variant needs its own culture.
/// Most languages go as an ISO 639-1 code or culture name. Catalan, Basque,
/// Galician and Serbian go as the Addic7ed name, because Subvault maps those
/// names to cultures of its own choosing and an ISO code may not land on the
/// same one.
const LANGUAGES: &[(&str, &str)] = &[
    ("ara", "ar"),
    ("aze", "az"),
    ("ben", "bn"),
    ("bos", "bs"),
    ("bul", "bg"),
    ("cat", "Català"),
    ("ces", "cs"),
    ("dan", "da"),
    ("deu", "de"),
    ("ea", "es-419"),
    ("ell", "el"),
    ("eng", "en"),
    ("eus", "Euskera"),
    ("fas", "fa"),
    ("fin", "fi"),
    ("fra", "fr"),
    ("glg", "Galego"),
    ("heb", "he"),
    ("hrv", "hr"),
    ("hun", "hu"),
    ("hye", "hy"),
    ("ind", "id"),
    ("ita", "it"),
    ("jpn", "ja"),
    ("kor", "ko"),
    ("mkd", "mk"),
    ("msa", "ms"),
    ("nld", "nl"),
    ("nor", "no"),
    ("pob", "pt-br"),
    ("pol", "pl"),
    ("por", "pt"),
    ("ron", "ro"),
    ("rus", "ru"),
    ("slk", "sk"),
    ("slv", "sl"),
    ("spa", "es"),
    ("sqi", "sq"),
    ("srp", "Serbian (Latin)"),
    ("swe", "sv"),
    ("tha", "th"),
    ("tur", "tr"),
    ("ukr", "uk"),
    ("vie", "vi"),
    ("zho", "zh-hans"),
    ("zht", "zh-hant"),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Language {
    scryer: &'static str,
    query: &'static str,
}

fn supported_languages() -> Vec<String> {
    LANGUAGES
        .iter()
        .map(|(scryer, _)| (*scryer).to_string())
        .collect()
}

/// The requested languages Subvault can serve, in request order, without
/// repeats, and at most [`MAX_LANGUAGES_PER_SEARCH`] of them.
fn requested_languages(request: &SubtitlePluginSearchRequest) -> Vec<Language> {
    let mut seen = BTreeSet::new();
    request
        .languages
        .iter()
        .filter_map(|code| language_for(code))
        .filter(|language| seen.insert(language.scryer))
        .take(MAX_LANGUAGES_PER_SEARCH)
        .collect()
}

fn language_for(code: &str) -> Option<Language> {
    let canonical = canonical_language(code)?;
    LANGUAGES
        .iter()
        .find(|(scryer, _)| *scryer == canonical)
        .map(|(scryer, query)| Language { scryer, query })
}

/// Scryer's code for a language code in any common spelling: ISO 639-1,
/// 639-2/B or 639-2/T, and the regional forms Scryer keeps apart.
fn canonical_language(code: &str) -> Option<&'static str> {
    let lower = code.trim().replace('_', "-").to_ascii_lowercase();
    let alias = match lower.as_str() {
        "pb" | "pt-br" | "pob" => "pob",
        "pt" | "pt-pt" | "por" => "por",
        "ea" | "es-419" | "es-mx" => "ea",
        "zh" | "zh-cn" | "zh-hans" | "chi" | "zho" | "zhs" => "zho",
        "zh-tw" | "zh-hant" | "zht" => "zht",
        "fre" => "fra",
        "ger" => "deu",
        "dut" => "nld",
        "cze" => "ces",
        "gre" => "ell",
        "rum" => "ron",
        "slo" => "slk",
        "per" => "fas",
        "ice" => "isl",
        "mac" => "mkd",
        "may" => "msa",
        "alb" => "sqi",
        "nb" | "nn" => "nor",
        "iw" => "heb",
        "arm" => "hye",
        "baq" => "eus",
        "scc" | "sr" | "sr-latn" => "srp",
        "ca" => "cat",
        "eu" => "eus",
        "gl" => "glg",
        other => {
            return LANGUAGES
                .iter()
                .find(|(scryer, query)| *scryer == other || *query == other)
                .map(|(scryer, _)| *scryer);
        }
    };
    Some(alias)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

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

    fn episode_request() -> SubtitlePluginSearchRequest {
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
            season: Some(2),
            episode: Some(7),
            absolute_episode: None,
            community_entry: None,
            external_ids: BTreeMap::from([("tvdb".to_string(), vec!["424242".to_string()])]),
            languages: vec!["eng".to_string(), "fre".to_string()],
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

    fn show(id: &str, name: &str, tvdb: Option<i64>) -> ShowDto {
        ShowDto {
            id: id.to_string(),
            name: name.to_string(),
            tv_db_id: tvdb,
        }
    }

    /// The shape of a live `/subtitles/get` answer, with synthetic values.
    const EPISODE_FIXTURE: &str = r#"{
        "matchingSubtitles": [
            {"subtitleId": "AbC123xyz", "version": "SYNTH", "completed": true,
             "hearingImpaired": false, "corrected": true, "hd": true,
             "downloadUri": "/subtitles/download/AbC123xyz", "language": "English",
             "discovered": "2022-06-22T04:46:53.601776Z", "downloadCount": 461,
             "source": "Addic7ed", "qualities": ["720p", "1080p"], "release": null},
            {"subtitleId": "HiSub42", "version": "SYNTH", "completed": true,
             "hearingImpaired": true, "corrected": false, "hd": false,
             "downloadUri": "/subtitles/download/HiSub42", "language": "English",
             "discovered": "2022-06-22T04:46:53.601776Z", "downloadCount": 3,
             "source": "Addic7ed", "qualities": [], "release": "Synthetic.Harbor.S02E07.720p.WEB"},
            {"subtitleId": "Partial9", "version": "SYNTH", "completed": false,
             "hearingImpaired": false, "corrected": false, "hd": false,
             "downloadUri": "/subtitles/download/Partial9", "language": "English",
             "discovered": "2022-06-22T04:46:53.601776Z", "downloadCount": 0,
             "source": "Addic7ed", "qualities": [], "release": null},
            {"subtitleId": "sp_Pack1_entry_Entry2", "version": "GRP", "completed": true,
             "hearingImpaired": false, "corrected": false, "hd": true,
             "downloadUri": "/subtitles/download/sp_Pack1_entry_Entry2", "language": "English",
             "discovered": "2022-06-22T04:46:53.601776Z", "downloadCount": 8,
             "source": "SuperSubtitles", "qualities": ["1080p"], "release": null},
            {"subtitleId": "sp_Pack3_ep_7", "version": "GRP", "completed": true,
             "hearingImpaired": false, "corrected": false, "hd": true,
             "downloadUri": "/subtitles/download/sp_Pack3_ep_7", "language": "English",
             "discovered": "2022-06-22T04:46:53.601776Z", "downloadCount": 8,
             "source": "SuperSubtitles", "qualities": [], "release": null}
        ],
        "episode": {"season": 2, "number": 7, "title": "Synthetic", "show": "Synthetic Harbor",
                    "discovered": "2022-06-22T04:46:53.60176Z"}
    }"#;

    #[test]
    fn descriptor_is_a_public_episode_catalog_on_one_host() {
        let descriptor = descriptor();
        let ProviderDescriptor::Subtitle(subtitle) = descriptor.provider else {
            panic!("a subtitle descriptor");
        };
        assert_eq!(subtitle.provider_type, "subvault");
        assert!(subtitle.config_fields.is_empty());
        assert_eq!(subtitle.allowed_hosts, vec!["api.subvault.tv".to_string()]);
        assert_eq!(
            subtitle.capabilities.supported_media_kinds,
            vec![SubtitleQueryMediaKind::Episode]
        );
        assert!(subtitle.capabilities.supports_hearing_impaired);
        assert!(!subtitle.capabilities.supports_forced);
        assert!(!subtitle.capabilities.supports_hash_lookup);
        assert!(
            subtitle
                .capabilities
                .supported_languages
                .contains(&"pob".to_string())
        );
    }

    #[test]
    fn languages_map_every_spelling_to_one_scryer_code_and_one_query() {
        for (input, scryer, query) in [
            ("eng", "eng", "en"),
            ("EN", "eng", "en"),
            ("fre", "fra", "fr"),
            ("fra", "fra", "fr"),
            ("ger", "deu", "de"),
            ("pt-BR", "pob", "pt-br"),
            ("pob", "pob", "pt-br"),
            ("por", "por", "pt"),
            ("zh_TW", "zht", "zh-hant"),
            ("chi", "zho", "zh-hans"),
            ("ea", "ea", "es-419"),
            ("nb", "nor", "no"),
            ("gl", "glg", "Galego"),
            ("scc", "srp", "Serbian (Latin)"),
            ("arm", "hye", "hy"),
        ] {
            let language = language_for(input).unwrap_or_else(|| panic!("{input} maps"));
            assert_eq!(
                (language.scryer, language.query),
                (scryer, query),
                "{input}"
            );
        }
        assert_eq!(language_for("klingon"), None);
        assert_eq!(language_for(""), None);
    }

    #[test]
    fn requested_languages_drop_unknown_and_repeated_codes_and_are_bounded() {
        let mut request = episode_request();
        request.languages = vec![
            "eng".to_string(),
            "en".to_string(),
            "xx".to_string(),
            "fre".to_string(),
        ];
        let languages: Vec<&str> = requested_languages(&request)
            .iter()
            .map(|language| language.scryer)
            .collect();
        assert_eq!(languages, vec!["eng", "fra"]);

        request.languages = supported_languages();
        assert_eq!(
            requested_languages(&request).len(),
            MAX_LANGUAGES_PER_SEARCH
        );
    }

    #[test]
    fn only_episode_searches_with_numbers_reach_gestdown() {
        let request = episode_request();
        assert_eq!(episode_numbers(&request), Some((2, 7)));

        let mut movie = episode_request();
        movie.media_kind = SubtitleQueryMediaKind::Movie;
        assert_eq!(episode_numbers(&movie), None);

        let mut absolute_only = episode_request();
        absolute_only.season = None;
        absolute_only.absolute_episode = Some(31);
        assert_eq!(episode_numbers(&absolute_only), None);

        let mut negative = episode_request();
        negative.episode = Some(-1);
        assert_eq!(episode_numbers(&negative), None);
    }

    #[test]
    fn tvdb_ids_read_either_key_and_skip_junk() {
        let mut request = episode_request();
        assert_eq!(tvdb_ids(&request), vec![424242]);
        request.external_ids = BTreeMap::from([
            ("tvdb".to_string(), vec!["not-a-number".to_string()]),
            ("tvdb_id".to_string(), vec!["77".to_string()]),
        ]);
        assert_eq!(tvdb_ids(&request), vec![77]);
        request.external_ids = BTreeMap::from([("tvdb".to_string(), vec!["0".to_string()])]);
        assert!(tvdb_ids(&request).is_empty());
        // The series id and the episode id arrive in one list; both are kept,
        // in order, and a third is dropped.
        request.external_ids = BTreeMap::from([(
            "tvdb".to_string(),
            vec!["73739".into(), "127131".into(), "73739".into(), "5".into()],
        )]);
        assert_eq!(tvdb_ids(&request), vec![73739, 127131]);
    }

    #[test]
    fn tvdb_lookup_takes_the_show_carrying_that_id() {
        let shows = vec![
            show("ShowA1", "Synthetic Harbor", Some(424242)),
            show("ShowB2", "Synthetic Harbor (2011)", Some(9)),
        ];
        let wanted = wanted_titles(&episode_request());
        assert_eq!(
            select_tvdb_show(&shows, 424242, &wanted).map(|s| s.id.as_str()),
            Some("ShowA1")
        );
        assert!(select_tvdb_show(&shows, 5, &wanted).is_none());
        let lone = vec![show("ShowC3", "Synthetic Harbor", None)];
        assert_eq!(
            select_tvdb_show(&lone, 5, &wanted).map(|s| s.id.as_str()),
            Some("ShowC3")
        );
        let unsafe_id = vec![show("../x", "Synthetic Harbor", Some(424242))];
        assert!(select_tvdb_show(&unsafe_id, 424242, &wanted).is_none());
    }

    #[test]
    fn a_tvdb_id_listed_twice_takes_the_show_named_like_the_request() {
        let wanted = wanted_titles(&episode_request());
        let listed_twice = vec![
            show("ShowA1", "Synthetic Harbour (UK)", Some(424242)),
            show("ShowB2", "Synthetic Harbor", Some(424242)),
        ];
        assert_eq!(
            select_tvdb_show(&listed_twice, 424242, &wanted).map(|s| s.id.as_str()),
            Some("ShowB2")
        );
        let neither_named = vec![
            show("ShowA1", "Harbour One", Some(424242)),
            show("ShowB2", "Harbour Two", Some(424242)),
        ];
        assert_eq!(
            select_tvdb_show(&neither_named, 424242, &wanted).map(|s| s.id.as_str()),
            Some("ShowA1")
        );
    }

    #[test]
    fn a_later_tvdb_id_needs_the_requested_name() {
        let wanted = wanted_titles(&episode_request());
        let other_show = show("ShowZ9", "Unrelated Lighthouse", Some(127131));
        let same_show = show("ShowA1", "Synthetic Harbor (2011)", Some(127131));
        assert!(tvdb_show_is_trusted(0, &other_show, &wanted));
        assert!(!tvdb_show_is_trusted(1, &other_show, &wanted));
        assert!(tvdb_show_is_trusted(1, &same_show, &wanted));
    }

    #[test]
    fn a_show_without_a_name_does_not_fail_the_answer() {
        let response: ShowSearchResponse = serde_json::from_str(
            r#"{"shows":[{"id":"ShowA1","tvDbId":424242},{"id":"ShowB2","name":"Synthetic Harbor","tvDbId":9}]}"#,
        )
        .expect("a show without a name still parses");
        assert_eq!(response.shows.len(), 2);
        assert_eq!(response.shows[0].name, "");
    }

    #[test]
    fn title_search_matches_names_years_and_aliases_but_never_guesses() {
        let mut request = episode_request();
        let shows = vec![
            show("ShowA1", "Synthetic Harbour Nights", Some(1)),
            show("ShowB2", "Synthetic Harbor (2011)", None),
        ];
        assert_eq!(
            select_title_show(&shows, &request, &[]).map(|s| s.id.as_str()),
            Some("ShowB2")
        );

        // A show that names a different TVDB id is not this show.
        let wrong_tvdb = vec![show("ShowB2", "Synthetic Harbor", Some(1))];
        assert!(select_title_show(&wrong_tvdb, &request, &[424242, 99]).is_none());

        // Two equally good names are ambiguous.
        let twins = vec![
            show("ShowA1", "Synthetic Harbor", None),
            show("ShowB2", "Synthetic Harbor (2011)", None),
        ];
        assert!(select_title_show(&twins, &request, &[]).is_none());

        request.title = "Harbor".to_string();
        request.title_aliases = vec!["Synthetic Harbor".to_string()];
        assert_eq!(
            select_title_show(&shows, &request, &[]).map(|s| s.id.as_str()),
            Some("ShowB2")
        );
    }

    #[test]
    fn titles_normalize_punctuation_case_and_apostrophes() {
        assert_eq!(
            normalize_title("  Synth's  Harbor: The Show! "),
            "synths harbor the show"
        );
        assert_eq!(
            normalize_title("Synthetic Harbor (2011)"),
            "synthetic harbor 2011"
        );
        assert_eq!(normalize_title("???"), "");
    }

    #[test]
    fn search_term_needs_three_characters() {
        let mut request = episode_request();
        request.title = "SH".to_string();
        request.title_aliases = vec!["Synthetic Harbor".to_string()];
        assert_eq!(search_term(&request).as_deref(), Some("Synthetic Harbor"));
        request.title_aliases.clear();
        assert_eq!(search_term(&request), None);
    }

    #[test]
    fn episode_answers_become_candidates_without_partial_or_speculative_files() {
        let response: SubtitleSearchResponse =
            serde_json::from_str(EPISODE_FIXTURE).expect("fixture parses");
        let candidates = subtitles_to_candidates(
            response.matching_subtitles,
            "eng",
            &ShowMatch::Tvdb(424242),
            2,
            7,
        );
        let ids: Vec<&str> = candidates
            .iter()
            .map(|candidate| candidate.provider_file_id.as_str())
            .collect();
        assert_eq!(ids, vec!["AbC123xyz", "HiSub42", "sp_Pack1_entry_Entry2"]);

        let first = &candidates[0];
        assert_eq!(first.language, "eng");
        assert_eq!(first.release_info.as_deref(), Some("SYNTH 720p 1080p"));
        assert!(!first.hearing_impaired);
        assert!(!first.forced);
        assert_eq!(first.download_count, Some(461));
        let hint = |kind: SubtitleMatchHintKind| {
            first
                .match_hints
                .iter()
                .find(|hint| hint.kind == kind)
                .and_then(|hint| hint.value.clone())
        };
        assert_eq!(
            hint(SubtitleMatchHintKind::ExternalId).as_deref(),
            Some("tvdb:424242")
        );
        assert_eq!(
            hint(SubtitleMatchHintKind::SeasonEpisode).as_deref(),
            Some("S02E07")
        );
        assert_eq!(
            hint(SubtitleMatchHintKind::Release).as_deref(),
            Some("SYNTH")
        );

        let hi = &candidates[1];
        assert!(hi.hearing_impaired);
        assert_eq!(
            hi.release_info.as_deref(),
            Some("Synthetic.Harbor.S02E07.720p.WEB")
        );
    }

    #[test]
    fn a_version_listing_several_releases_hints_each_one() {
        let subtitle: SubtitleDto = serde_json::from_str(
            r#"{"subtitleId":"Multi1","version":"SYNTH, OTHER ,","completed":true,
                "hearingImpaired":false,"qualities":[],"release":null}"#,
        )
        .expect("parses");
        let candidate = subtitle_to_candidate(subtitle, "eng", &ShowMatch::Tvdb(1), 1, 1);
        assert_eq!(candidate.release_info.as_deref(), Some("SYNTH, OTHER"));
        let releases: Vec<&str> = candidate
            .match_hints
            .iter()
            .filter(|hint| hint.kind == SubtitleMatchHintKind::Release)
            .filter_map(|hint| hint.value.as_deref())
            .collect();
        assert_eq!(releases, vec!["SYNTH", "OTHER"]);
    }

    #[test]
    fn title_matched_candidates_carry_the_show_name() {
        let response: SubtitleSearchResponse =
            serde_json::from_str(EPISODE_FIXTURE).expect("fixture parses");
        let candidates = subtitles_to_candidates(
            response.matching_subtitles,
            "fra",
            &ShowMatch::Title("Synthetic Harbor".to_string()),
            2,
            7,
        );
        assert!(
            candidates
                .iter()
                .all(|candidate| candidate.language == "fra")
        );
        assert!(candidates[0].match_hints.iter().any(|hint| {
            hint.kind == SubtitleMatchHintKind::Title
                && hint.value.as_deref() == Some("Synthetic Harbor")
        }));
    }

    #[test]
    fn show_answers_parse_the_live_shape() {
        let parsed: ShowSearchResponse = serde_json::from_str(
            r#"{"shows":[{"id":"ShowA1","name":"Synthetic Harbor","nbSeasons":6,
                "seasons":[1,2],"tvDbId":424242,"tmdbId":77,"slug":"synthetic-harbor"}]}"#,
        )
        .expect("parses");
        assert_eq!(parsed.shows[0].tv_db_id, Some(424242));
        assert_eq!(parsed.shows[0].id, "ShowA1");
    }

    #[test]
    fn statuses_map_to_typed_failures() {
        let detail = || "body".to_string();
        assert_eq!(status_failure(200, detail), None);
        assert!(matches!(
            status_failure(404, detail),
            Some(Failure::NotFound { .. })
        ));
        assert!(matches!(
            status_failure(410, detail),
            Some(Failure::NotFound { .. })
        ));
        assert_eq!(status_failure(423, detail), Some(Failure::Locked));
        assert!(matches!(
            status_failure(503, detail),
            Some(Failure::Upstream { status: 503, .. })
        ));
        assert!(matches!(
            status_failure(403, detail),
            Some(Failure::UnexpectedStatus { status: 403, .. })
        ));
    }

    #[test]
    fn failures_reach_the_host_as_codes_with_retry_delays() {
        let limited = Failure::RateLimited {
            retry_after_seconds: Some(42),
        }
        .into_plugin_error();
        assert_eq!(limited.code, PluginErrorCode::RateLimited);
        assert_eq!(limited.retry_after_seconds, Some(42));

        let missing = Failure::NotFound {
            detail: String::new(),
        }
        .into_plugin_error();
        assert_eq!(missing.code, PluginErrorCode::from(codes::ITEM_NOT_FOUND));

        let tls = Failure::Transport {
            tls: true,
            detail: String::new(),
        }
        .into_plugin_error();
        assert_eq!(tls.code, PluginErrorCode::from(codes::TLS_ERROR));

        let unreachable = Failure::Transport {
            tls: false,
            detail: String::new(),
        }
        .into_plugin_error();
        assert_eq!(unreachable.code, PluginErrorCode::UpstreamUnavailable);

        let locked = Failure::Locked.into_plugin_error();
        assert_eq!(locked.code, PluginErrorCode::Temporary);
        assert_eq!(locked.retry_after_seconds, Some(LOCKED_RETRY_SECONDS));
        assert_eq!(
            Failure::InvalidResponse {
                detail: String::new()
            }
            .into_plugin_error()
            .code,
            PluginErrorCode::from(codes::INVALID_RESPONSE)
        );
        assert_eq!(
            Failure::InvalidReference.into_plugin_error().code,
            PluginErrorCode::from(codes::ITEM_NOT_FOUND)
        );
    }

    #[test]
    fn validation_statuses_follow_the_failure() {
        assert_eq!(
            Failure::RateLimited {
                retry_after_seconds: Some(5)
            }
            .validation_status(),
            SubtitleValidateConfigStatus::RateLimited
        );
        assert_eq!(
            Failure::Upstream {
                status: 502,
                detail: String::new()
            }
            .validation_status(),
            SubtitleValidateConfigStatus::Unreachable
        );
        assert_eq!(
            Failure::InvalidResponse {
                detail: String::new()
            }
            .validation_status(),
            SubtitleValidateConfigStatus::Unsupported
        );
    }

    #[test]
    fn retry_after_is_whole_positive_seconds_with_a_ceiling() {
        assert_eq!(parse_retry_after("12"), Some(12));
        assert_eq!(parse_retry_after(" 0 "), None);
        assert_eq!(parse_retry_after("-3"), None);
        assert_eq!(parse_retry_after("Wed, 21 Oct 2015 07:28:00 GMT"), None);
        assert_eq!(parse_retry_after("999999"), Some(MAX_RATE_LIMIT_SECONDS));
    }

    #[test]
    fn references_are_single_safe_path_segments() {
        assert!(is_valid_reference("0QHDhOHKMAikbPiF0z8Qvw"));
        assert!(is_valid_reference("sp_Pack1_entry_Entry2"));
        assert!(!is_valid_reference(""));
        assert!(!is_valid_reference("../secret"));
        assert!(!is_valid_reference("abc/def"));
        assert!(!is_valid_reference("abc?x=1"));
        assert!(!is_valid_reference(&"a".repeat(MAX_REFERENCE_CHARS + 1)));
        assert!(is_valid_show_id("1qNgnUv4TCDRPTg4owNYMU"));
        assert!(!is_valid_show_id("sp_x"));
    }

    #[test]
    fn urls_encode_search_terms_and_build_episode_paths() {
        assert_eq!(
            encode_path_segment("Synth's Harbor/2"),
            "Synth%27s%20Harbor%2F2"
        );
        assert_eq!(
            episode_url("ShowA1", 2, 7, "pt-br"),
            "https://api.subvault.tv/subtitles/get/ShowA1/2/7/pt-br"
        );
        assert_eq!(
            episode_url("ShowA1", 2, 7, "Serbian (Latin)"),
            "https://api.subvault.tv/subtitles/get/ShowA1/2/7/Serbian%20%28Latin%29"
        );
    }

    #[test]
    fn content_disposition_prefers_the_encoded_name_and_strips_paths() {
        assert_eq!(
            content_disposition_filename(
                "attachment; filename=Synthetic.Harbor.S02E07.SYNTH.en.srt; filename*=UTF-8''Synthetic.Harbor.S02E07.SYNTH.en.srt"
            )
            .as_deref(),
            Some("Synthetic.Harbor.S02E07.SYNTH.en.srt")
        );
        assert_eq!(
            content_disposition_filename("attachment; filename*=UTF-8''Caf%C3%A9.srt").as_deref(),
            Some("Café.srt")
        );
        assert_eq!(
            content_disposition_filename("attachment; filename=\"../../etc/x.srt\"").as_deref(),
            Some("x.srt")
        );
        assert_eq!(content_disposition_filename("attachment"), None);
        assert_eq!(
            content_disposition_filename("attachment; filename=\"..\""),
            None
        );
    }

    #[test]
    fn download_format_is_zip_for_packs_and_srt_otherwise() {
        assert_eq!(
            download_format(b"1\n00:00", Some("text/srt"), Some("a.srt")),
            "srt"
        );
        assert_eq!(download_format(b"x", Some("application/zip"), None), "zip");
        assert_eq!(download_format(b"x", None, Some("Pack.ZIP")), "zip");
        assert_eq!(download_format(b"PK\x03\x04rest", None, None), "zip");
    }
}
