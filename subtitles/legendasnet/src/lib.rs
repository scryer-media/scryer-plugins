//! Legendas.net subtitles, as a WASI Preview 2 component.
//!
//! Legendas.net serves Brazilian Portuguese subtitles through its API at
//! `https://legendas.net/api/v1`, with a Legendas.net account. The plugin
//! implements `scryer:subtitle/subtitle-provider@1.2.0` with:
//!
//! * `POST /login` with the account's email and password, which returns an
//!   access token; the token is kept in plugin state and renewed when the API
//!   refuses it;
//! * `GET /search/movie` and `GET /search/tv`, by TMDB id or else by name,
//!   with the season and episode for TV;
//! * the result's own file path on `legendas.net`, fetched with the token
//!   and handed to Scryer as served.

use std::collections::BTreeSet;

use scryer_plugin_pdk::held::{self, HeldBody, HeldResponse};
use scryer_plugin_pdk::json::{content_type, describe_body};
use scryer_plugin_pdk::sdk::command::{PluginSubtitleCommand, PluginSubtitleCommandResult};
use scryer_plugin_pdk::{
    HttpRequest, HttpResponse, codes, config, http, plugin_error, runtime, var,
};
use scryer_plugin_sdk::current_sdk_constraint;
use scryer_plugin_sdk::{
    ConfigFieldDef, ConfigFieldType, ConfigFieldValueSource, PluginDescriptor, PluginError,
    PluginErrorCode, PluginResult, ProviderDescriptor, SDK_VERSION, SubtitleCapabilities,
    SubtitleDescriptor, SubtitleMatchHint, SubtitleMatchHintKind, SubtitlePluginCandidate,
    SubtitlePluginDownloadRequest, SubtitlePluginDownloadResponse, SubtitlePluginSearchRequest,
    SubtitlePluginSearchResponse, SubtitlePluginValidateConfigResponse, SubtitleProviderMode,
    SubtitleQueryMediaKind, SubtitleValidateConfigStatus,
};
use serde::{Deserialize, Serialize};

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

const PROVIDER_TYPE: &str = "legendasnet";
const SITE_HOST: &str = "legendas.net";
const SITE_ORIGIN: &str = "https://legendas.net";
const API_BASE: &str = "https://legendas.net/api/v1";
const EMAIL_FIELD: &str = "email";
const PASSWORD_FIELD: &str = "password";
/// Enough of a file for [`file_format`] to recognise an archive.
const SIGNATURE_BYTES: usize = 8;
const USER_AGENT: &str = concat!("Scryer-LegendasNet/", env!("CARGO_PKG_VERSION"));
/// The only language Legendas.net carries.
const LANGUAGE: &str = "pob";

const TOKEN_STATE_KEY: &str = "legendasnet.token";
const REQUEST_GATE_KEY: &str = "legendasnet.request-start";
const COOLDOWN_KEY: &str = "legendasnet.cooldown";
const REQUEST_INTERVAL_MS: u64 = 1_000;
/// The pause after a 429 on search, without a Retry-After.
const SEARCH_LIMIT_SECONDS: i64 = 60;
/// The pause after a 429 on download, which is the daily download limit.
const DOWNLOAD_LIMIT_SECONDS: i64 = 3_600;
const MAX_RATE_LIMIT_SECONDS: i64 = 86_400;
const RESULTS_PER_PAGE: u32 = 25;
const MAX_PATH_CHARS: usize = 300;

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
                    "Legendas.net is a catalog subtitle provider and cannot generate subtitles",
                )
                .debug("SubtitleProviderMode::Catalog advertises no generate capability")
                .build(),
            ))
        }
        PluginSubtitleCommand::Sync(_) => PluginSubtitleCommandResult::Sync(PluginResult::Err(
            plugin_error(
                PluginErrorCode::Unsupported,
                "Legendas.net cannot align subtitles",
            )
            .debug("SubtitleCapabilities::sync is None for this provider")
            .build(),
        )),
        PluginSubtitleCommand::Cleanup(_) => {
            PluginSubtitleCommandResult::Cleanup(PluginResult::Err(
                plugin_error(
                    PluginErrorCode::Unsupported,
                    "Legendas.net cannot repair subtitles",
                )
                .debug("SubtitleCapabilities::supports_text_cleanup is false for this provider")
                .build(),
            ))
        }
    }
}

fn descriptor() -> PluginDescriptor {
    let field = |key: &str, label: &str, field_type, help: &str| ConfigFieldDef {
        key: key.to_string(),
        label: label.to_string(),
        field_type,
        required: true,
        default_value: None,
        value_source: ConfigFieldValueSource::User,
        role: None,
        host_binding: None,
        options: vec![],
        help_text: Some(help.to_string()),
        ..Default::default()
    };
    PluginDescriptor {
        id: PROVIDER_TYPE.to_string(),
        name: "Legendas.net".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        sdk_version: SDK_VERSION.to_string(),
        sdk_constraint: current_sdk_constraint(),
        socket_permissions: vec![],
        settings: vec![],
        provider: ProviderDescriptor::Subtitle(SubtitleDescriptor {
            provider_type: PROVIDER_TYPE.to_string(),
            provider_aliases: vec![],
            config_fields: vec![
                field(
                    EMAIL_FIELD,
                    "Legendas.net Email",
                    ConfigFieldType::String,
                    "Email address of your Legendas.net account.",
                ),
                field(
                    PASSWORD_FIELD,
                    "Legendas.net Password",
                    ConfigFieldType::Password,
                    "Password of your Legendas.net account.",
                ),
            ],
            default_base_url: Some(API_BASE.to_string()),
            allowed_hosts: vec![SITE_HOST.to_string()],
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
                supports_forced: true,
                supports_hearing_impaired: false,
                supports_ai_translated: false,
                supports_machine_translated: false,
                supported_languages: vec![LANGUAGE.to_string()],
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
    MissingCredentials,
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
    AuthFailed,
    RateLimited {
        retry_after_seconds: i64,
    },
    DownloadLimit {
        retry_after_seconds: i64,
    },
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
    InvalidResponse {
        detail: String,
    },
    InvalidReference,
    Unencodable {
        detail: String,
    },
}

impl Failure {
    fn into_plugin_error(self) -> PluginError {
        match self {
            Self::MissingCredentials => plugin_error(
                PluginErrorCode::InvalidConfig,
                "A Legendas.net email and password are required.",
            )
            .build(),
            Self::Transport { tls: true, detail } => plugin_error(
                codes::TLS_ERROR,
                "A secure connection to Legendas.net could not be established.",
            )
            .debug(detail)
            .build(),
            Self::Transport { tls: false, detail } => plugin_error(
                PluginErrorCode::UpstreamUnavailable,
                "Legendas.net could not be reached.",
            )
            .debug(detail)
            .build(),
            Self::NotFetched { code, detail } => {
                plugin_error(code, "The Legendas.net file could not be fetched.")
                    .debug(detail)
                    .build()
            }
            Self::AuthFailed => plugin_error(
                PluginErrorCode::AuthFailed,
                "Legendas.net refused the email and password.",
            )
            .build(),
            Self::RateLimited {
                retry_after_seconds,
            } => plugin_error(
                PluginErrorCode::RateLimited,
                "Legendas.net asked Scryer to slow down.",
            )
            .retry_after_seconds(retry_after_seconds)
            .build(),
            Self::DownloadLimit {
                retry_after_seconds,
            } => plugin_error(
                codes::QUOTA_EXCEEDED,
                "The Legendas.net download limit is used up for now.",
            )
            .retry_after_seconds(retry_after_seconds)
            .build(),
            Self::NotFound { detail } => plugin_error(
                codes::ITEM_NOT_FOUND,
                "The Legendas.net subtitle no longer exists.",
            )
            .debug(detail)
            .build(),
            Self::Upstream { status, detail } => plugin_error(
                PluginErrorCode::UpstreamUnavailable,
                "Legendas.net answered with a server error.",
            )
            .debug(format!("HTTP {status}: {detail}"))
            .build(),
            Self::UnexpectedStatus { status, detail } => plugin_error(
                PluginErrorCode::Temporary,
                "The Legendas.net request could not be completed.",
            )
            .debug(format!("HTTP {status}: {detail}"))
            .build(),
            Self::InvalidResponse { detail } => plugin_error(
                codes::INVALID_RESPONSE,
                "Legendas.net returned a response Scryer could not read.",
            )
            .debug(detail)
            .build(),
            Self::InvalidReference => plugin_error(
                codes::ITEM_NOT_FOUND,
                "The Legendas.net subtitle reference is not valid.",
            )
            .build(),
            Self::Unencodable { detail } => plugin_error(
                PluginErrorCode::Permanent,
                "The Legendas.net request could not be encoded.",
            )
            .debug(detail)
            .build(),
        }
    }

    fn validation_status(&self) -> SubtitleValidateConfigStatus {
        match self {
            Self::MissingCredentials => SubtitleValidateConfigStatus::InvalidConfig,
            Self::AuthFailed => SubtitleValidateConfigStatus::AuthFailed,
            Self::RateLimited { .. } | Self::DownloadLimit { .. } => {
                SubtitleValidateConfigStatus::RateLimited
            }
            Self::Transport { .. } | Self::NotFetched { .. } | Self::Upstream { .. } => {
                SubtitleValidateConfigStatus::Unreachable
            }
            Self::NotFound { .. }
            | Self::UnexpectedStatus { .. }
            | Self::InvalidResponse { .. }
            | Self::InvalidReference
            | Self::Unencodable { .. } => SubtitleValidateConfigStatus::Unsupported,
        }
    }

    fn retry_after_seconds(&self) -> Option<i64> {
        match self {
            Self::RateLimited {
                retry_after_seconds,
            }
            | Self::DownloadLimit {
                retry_after_seconds,
            } => Some(*retry_after_seconds),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// Account and token
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct Credentials {
    email: String,
    password: String,
}

fn credentials() -> Result<Credentials, Failure> {
    let read = |key: &str| match config::get(key) {
        Ok(Some(value)) if !value.trim().is_empty() => Some(value.trim().to_string()),
        _ => None,
    };
    match (read(EMAIL_FIELD), read(PASSWORD_FIELD)) {
        (Some(email), Some(password)) => Ok(Credentials { email, password }),
        _ => Err(Failure::MissingCredentials),
    }
}

/// A token as kept in plugin state, tied to the email it was issued for.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Session {
    email: String,
    token: String,
}

fn login_body(credentials: &Credentials) -> serde_json::Value {
    serde_json::json!({
        "email": credentials.email,
        "password": credentials.password,
    })
}

async fn token(credentials: &Credentials, renew: bool) -> Result<String, Failure> {
    if !renew
        && let Ok(Some(saved)) = var::get::<Session>(TOKEN_STATE_KEY)
        && saved.email == credentials.email
        && !saved.token.is_empty()
    {
        return Ok(saved.token);
    }
    let body = scryer_plugin_pdk::json::to_vec(&login_body(credentials)).map_err(|error| {
        Failure::Unencodable {
            detail: error.to_string(),
        }
    })?;
    let response = send(
        &format!("{API_BASE}/login"),
        "POST",
        None,
        Some(body),
        Limit::Search,
    )
    .await?;
    let response_body = response.body_bytes();
    if matches!(response.status_code(), 401 | 403) {
        let _ = var::remove(TOKEN_STATE_KEY);
        return Err(Failure::AuthFailed);
    }
    if let Some(failure) = http_failure(
        response.status_code(),
        content_type(response.headers()),
        response_body.len(),
    ) {
        return Err(failure);
    }
    let token = parse_login(response_body)?;
    let _ = var::set(
        TOKEN_STATE_KEY,
        Session {
            email: credentials.email.clone(),
            token: token.clone(),
        },
    );
    Ok(token)
}

fn parse_login(body: &[u8]) -> Result<String, Failure> {
    #[derive(Deserialize)]
    struct LoginDto {
        #[serde(default)]
        access_token: Option<String>,
    }
    let dto: LoginDto =
        scryer_plugin_pdk::json::from_slice(body).map_err(|error| Failure::InvalidResponse {
            detail: error.to_string(),
        })?;
    dto.access_token
        .map(|token| token.trim().to_string())
        .filter(|token| !token.is_empty())
        .ok_or_else(|| Failure::InvalidResponse {
            detail: "login without an access token".to_string(),
        })
}

/// One authenticated GET, renewing the token once when Legendas.net refuses
/// it.
async fn authorized<R>(
    credentials: &Credentials,
    status: impl Fn(&R) -> u16,
    send: impl AsyncFn(&str) -> Result<R, Failure>,
) -> Result<R, Failure> {
    let mut token = token(credentials, false).await?;
    let mut renewed = false;
    loop {
        let response = send(&token).await?;
        let refused = matches!(status(&response), 401 | 403);
        if refused && !renewed {
            renewed = true;
            token = self::token(credentials, true).await?;
            continue;
        }
        if refused {
            let _ = var::remove(TOKEN_STATE_KEY);
            return Err(Failure::AuthFailed);
        }
        return Ok(response);
    }
}

// ---------------------------------------------------------------------------
// Validate
// ---------------------------------------------------------------------------

async fn validate_config() -> SubtitlePluginValidateConfigResponse {
    let outcome = match credentials() {
        Ok(credentials) => token(&credentials, true).await.map(|_| ()),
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

// ---------------------------------------------------------------------------
// Search
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
struct SearchDto {
    #[serde(default)]
    success: Option<bool>,
    #[serde(default)]
    status: Option<serde_json::Value>,
    #[serde(default)]
    movies: Vec<ItemDto>,
    #[serde(default)]
    tv_shows: Vec<ItemDto>,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct ItemDto {
    #[serde(default)]
    tmdb_id: Option<serde_json::Value>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    release_name: Option<String>,
    #[serde(default)]
    uploader: Option<serde_json::Value>,
    #[serde(default)]
    comment: Option<String>,
    #[serde(default)]
    season: Option<serde_json::Value>,
    #[serde(default)]
    episode: Option<serde_json::Value>,
}

async fn search(
    request: &SubtitlePluginSearchRequest,
) -> Result<Vec<SubtitlePluginCandidate>, Failure> {
    let credentials = credentials()?;
    if !wants_portuguese(request) {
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
    let Some(url) = search_url(request, episode) else {
        return Ok(Vec::new());
    };
    let response = authorized(&credentials, HttpResponse::status_code, async |token| {
        send(&url, "GET", Some(token), None, Limit::Search).await
    })
    .await?;
    let body = response.body_bytes();
    if response.status_code() == 404 {
        return Ok(Vec::new());
    }
    if let Some(failure) = http_failure(
        response.status_code(),
        content_type(response.headers()),
        body.len(),
    ) {
        return Err(failure);
    }
    let dto: SearchDto =
        scryer_plugin_pdk::json::from_slice(body).map_err(|error| Failure::InvalidResponse {
            detail: error.to_string(),
        })?;
    Ok(to_candidates(
        &dto,
        episode,
        lookup_tmdb_id(request).as_deref(),
    ))
}

/// The TMDB id to search by. The title's own id is listed first: for an
/// episode, that is the series.
fn lookup_tmdb_id(request: &SubtitlePluginSearchRequest) -> Option<String> {
    request
        .external_ids
        .get("tmdb")
        .and_then(|ids| ids.first())
        .map(|id| id.trim().to_string())
        .filter(|id| !id.is_empty() && id.len() <= 10 && id.bytes().all(|b| b.is_ascii_digit()))
}

fn search_url(
    request: &SubtitlePluginSearchRequest,
    episode: Option<(u32, u32)>,
) -> Option<String> {
    let by = match lookup_tmdb_id(request) {
        Some(id) => format!("tmdb_id={id}"),
        None => {
            let name = request.title.trim();
            if name.is_empty() {
                return None;
            }
            format!("name={}", encode_component(name))
        }
    };
    Some(match episode {
        Some((season, number)) => format!(
            "{API_BASE}/search/tv?page=1&per_page={RESULTS_PER_PAGE}&tv_episode={number}&tv_season={season}&{by}"
        ),
        None => format!("{API_BASE}/search/movie?page=1&per_page={RESULTS_PER_PAGE}&{by}"),
    })
}

/// `searched_tmdb_id` is the id the search was made by, when it was made by
/// one: an answer naming that id is the requested title and says so, and an
/// answer naming another id is dropped. A search by name states no identity.
fn to_candidates(
    dto: &SearchDto,
    episode: Option<(u32, u32)>,
    searched_tmdb_id: Option<&str>,
) -> Vec<SubtitlePluginCandidate> {
    let refused =
        dto.success == Some(false) || matches!(dto.status, Some(serde_json::Value::Bool(false)));
    if refused {
        return Vec::new();
    }
    let items = if episode.is_some() {
        &dto.tv_shows
    } else {
        &dto.movies
    };
    let mut seen = BTreeSet::new();
    let mut candidates = Vec::new();
    for item in items {
        let Some(reference) = item.path.as_deref().and_then(reference_from_path) else {
            continue;
        };
        let item_tmdb_id = item.tmdb_id.as_ref().and_then(scalar_text);
        if let (Some(searched), Some(found)) = (searched_tmdb_id, item_tmdb_id.as_deref())
            && searched != found
        {
            continue;
        }
        if let Some((season, number)) = episode {
            let found_season = item.season.as_ref().and_then(number_of);
            let found_episode = item.episode.as_ref().and_then(number_of);
            if found_season.is_some_and(|found| found != season)
                || found_episode.is_some_and(|found| found != number)
            {
                continue;
            }
        }
        if !seen.insert(reference.clone()) {
            continue;
        }
        let release = item
            .release_name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_string);
        let mut match_hints = vec![SubtitleMatchHint {
            kind: SubtitleMatchHintKind::Language,
            value: Some(LANGUAGE.to_string()),
        }];
        if let Some(tmdb_id) = searched_tmdb_id {
            match_hints.push(SubtitleMatchHint {
                kind: SubtitleMatchHintKind::ExternalId,
                value: Some(format!("tmdb:{tmdb_id}")),
            });
        }
        if let Some((season, number)) = episode {
            match_hints.push(SubtitleMatchHint {
                kind: SubtitleMatchHintKind::SeasonEpisode,
                value: Some(format!("S{season:02}E{number:02}")),
            });
        }
        if let Some(release) = &release {
            match_hints.push(SubtitleMatchHint {
                kind: SubtitleMatchHintKind::Release,
                value: Some(release.clone()),
            });
        }
        candidates.push(SubtitlePluginCandidate {
            provider_file_id: reference,
            language: LANGUAGE.to_string(),
            release_info: release,
            hearing_impaired: false,
            forced: is_forced(item.comment.as_deref()),
            ai_translated: false,
            machine_translated: false,
            uploader: item.uploader.as_ref().and_then(scalar_text),
            download_count: None,
            match_hints,
        });
    }
    candidates
}

/// A note marking forced or foreign-parts-only subtitles.
fn is_forced(comment: Option<&str>) -> bool {
    comment.is_some_and(|comment| {
        let comment = comment.to_lowercase();
        comment.contains("forced") || comment.contains("foreign")
    })
}

/// A file path on legendas.net, as given by the API or as a full
/// `https://legendas.net/...` link.
fn reference_from_path(path: &str) -> Option<String> {
    let path = path.trim();
    let path = match path.strip_prefix(SITE_ORIGIN) {
        Some(rest) => rest,
        None if path.starts_with('/') => path,
        None if !path.contains(':') && !path.is_empty() => {
            return reference_from_path(&format!("/{path}"));
        }
        None => return None,
    };
    is_valid_reference(path).then(|| path.to_string())
}

fn is_valid_reference(path: &str) -> bool {
    path.starts_with('/')
        && !path.starts_with("//")
        && path.len() <= MAX_PATH_CHARS
        && !path.split(['/', '?']).any(|segment| segment == "..")
        && path
            .bytes()
            .all(|byte| byte.is_ascii_graphic() && !matches!(byte, b'\\' | b'#' | b'@'))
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
    let credentials = credentials()?;
    let url = format!("{SITE_ORIGIN}{reference}");
    let response = authorized(
        &credentials,
        |response: &HeldResponse| response.status,
        async |token| fetch_file(&url, token).await,
    )
    .await?;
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
        .and_then(content_disposition_filename)
        .or_else(|| path_filename(reference));
    let start = response.body.read(0, SIGNATURE_BYTES).map_err(not_held)?;
    let format = file_format(&start, filename.as_deref());
    let filename = filename.unwrap_or_else(|| format!("legendasnet.{format}"));
    Ok(SubtitlePluginDownloadResponse {
        content_base64: String::new(),
        held_content: Some(response.body.into_reply()),
        format: format.to_string(),
        filename: Some(filename),
        content_type,
    })
}

fn path_filename(path: &str) -> Option<String> {
    let name = path.split('?').next()?.rsplit('/').next()?.trim();
    (name.contains('.') && name != "." && name != "..").then(|| name.to_string())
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

/// Which limit a 429 means: the request rate, or the daily download limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Limit {
    Search,
    Download,
}

/// Fetch a file and leave it on the host.
async fn fetch_file(url: &str, token: &str) -> Result<HeldResponse, Failure> {
    pace().await?;
    let request = new_request(url, "GET", Some(token));
    let response = held::http(&request, HeldBody::new(), None)
        .await
        .map_err(not_held)?;
    if response.status == 429 {
        return Err(limited(Limit::Download, response.header("retry-after")));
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

fn new_request(url: &str, method: &str, token: Option<&str>) -> HttpRequest {
    let request = HttpRequest::new(url)
        .with_method(method)
        .with_header("Accept", "application/json, */*")
        .with_header("User-Agent", USER_AGENT);
    match token {
        Some(token) => request.with_header("Authorization", format!("Bearer {token}")),
        None => request,
    }
}

async fn send(
    url: &str,
    method: &str,
    token: Option<&str>,
    body: Option<Vec<u8>>,
    limit: Limit,
) -> Result<HttpResponse, Failure> {
    pace().await?;
    let mut request = new_request(url, method, token);
    if body.is_some() {
        request = request.with_header("Content-Type", "application/json");
    }
    let response = http::request::<Vec<u8>>(&request, body).map_err(|error| {
        let tls = scryer_plugin_pdk::error::plugin_error_from(&error).code
            == PluginErrorCode::from(codes::TLS_ERROR);
        Failure::Transport {
            tls,
            detail: error.to_string(),
        }
    })?;
    if response.status_code() == 429 {
        return Err(limited(limit, response.header("retry-after")));
    }
    Ok(response)
}

/// Starts the cooldown the server asked for.
fn limited(limit: Limit, retry_after: Option<&str>) -> Failure {
    let failure = limit_failure(limit, retry_after);
    let seconds = failure
        .retry_after_seconds()
        .unwrap_or(SEARCH_LIMIT_SECONDS);
    runtime::CooldownGate::new(COOLDOWN_KEY)
        .defer_for(u64::try_from(seconds).unwrap_or(0).saturating_mul(1_000));
    failure
}

fn limit_failure(limit: Limit, retry_after: Option<&str>) -> Failure {
    let header = retry_after
        .and_then(|value| value.trim().parse::<i64>().ok())
        .filter(|seconds| *seconds > 0)
        .map(|seconds| seconds.min(MAX_RATE_LIMIT_SECONDS));
    match limit {
        Limit::Search => Failure::RateLimited {
            retry_after_seconds: header.unwrap_or(SEARCH_LIMIT_SECONDS),
        },
        Limit::Download => Failure::DownloadLimit {
            retry_after_seconds: header.unwrap_or(DOWNLOAD_LIMIT_SECONDS),
        },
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
    runtime::StartRateGate::new(REQUEST_GATE_KEY, 1, REQUEST_INTERVAL_MS)
        .acquire()
        .await
        .map_err(deferred)
}

fn http_failure(status: u16, media_type: Option<&str>, length: usize) -> Option<Failure> {
    let detail = || describe_body(media_type, length);
    match status {
        200..=299 => None,
        401 | 403 => Some(Failure::AuthFailed),
        404 | 410 => Some(Failure::NotFound { detail: detail() }),
        429 => Some(Failure::RateLimited {
            retry_after_seconds: SEARCH_LIMIT_SECONDS,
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
// Values and languages
// ---------------------------------------------------------------------------

fn scalar_text(value: &serde_json::Value) -> Option<String> {
    let text = match value {
        serde_json::Value::Number(number) => number.to_string(),
        serde_json::Value::String(text) => text.trim().to_string(),
        _ => return None,
    };
    (!text.is_empty()).then_some(text)
}

fn number_of(value: &serde_json::Value) -> Option<u32> {
    match value {
        serde_json::Value::Number(number) => number.as_u64().and_then(|n| u32::try_from(n).ok()),
        serde_json::Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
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

fn wants_portuguese(request: &SubtitlePluginSearchRequest) -> bool {
    request.languages.iter().any(|code| {
        matches!(
            code.trim().replace('_', "-").to_ascii_lowercase().as_str(),
            "pob" | "pb" | "pt-br"
        )
    })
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
            title: "Synthetic Harbor: Returns".to_string(),
            title_aliases: vec![],
            title_candidates: vec![],
            year: Some(2011),
            season: Some(2),
            episode: Some(7),
            absolute_episode: None,
            community_entry: None,
            external_ids: [(
                "tmdb".to_string(),
                vec!["55001".to_string(), "99".to_string()],
            )]
            .into_iter()
            .collect(),
            languages: vec!["pt-BR".to_string()],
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

    /// A `/search/tv` answer, with synthetic values.
    const TV_FIXTURE: &str = r#"{
        "tv_shows": [
            {"id": 700001, "tmdb_id": 55001, "season": 2, "episode": 7,
             "path": "/uploads/synthetic/Synthetic.Harbor.S02E07.srt",
             "release_name": "Synthetic.Harbor.S02E07.1080p.WEB", "uploader": "SyntheticSubs",
             "comment": ""},
            {"id": 700002, "tmdb_id": 55001, "season": "2", "episode": "7",
             "path": "https://legendas.net/uploads/synthetic/forced.zip",
             "release_name": "Synthetic.Harbor.S02E07.720p", "uploader": 42,
             "comment": "Legenda FORCED"},
            {"id": 700003, "tmdb_id": 55001, "season": 2, "episode": 8,
             "path": "/uploads/synthetic/other.srt"},
            {"id": 700004, "season": 2, "episode": 7,
             "path": "https://elsewhere.example/x.srt"},
            {"id": 700005, "season": 2, "episode": 7, "path": "/uploads/../secret"}
        ]
    }"#;

    #[test]
    fn descriptor_asks_for_an_account() {
        let ProviderDescriptor::Subtitle(subtitle) = descriptor().provider else {
            panic!("a subtitle descriptor");
        };
        assert_eq!(subtitle.provider_type, "legendasnet");
        let keys: Vec<_> = subtitle
            .config_fields
            .iter()
            .map(|f| f.key.as_str())
            .collect();
        assert_eq!(keys, vec!["email", "password"]);
        assert_eq!(subtitle.allowed_hosts, vec!["legendas.net".to_string()]);
        assert_eq!(subtitle.capabilities.supported_languages, vec!["pob"]);
    }

    #[test]
    fn searches_prefer_the_tmdb_id_then_the_name() {
        let episode = request(SubtitleQueryMediaKind::Episode);
        assert_eq!(
            search_url(&episode, Some((2, 7))).as_deref(),
            Some(
                "https://legendas.net/api/v1/search/tv?page=1&per_page=25&tv_episode=7&tv_season=2&tmdb_id=55001"
            )
        );
        let mut movie = request(SubtitleQueryMediaKind::Movie);
        movie.external_ids.clear();
        assert_eq!(
            search_url(&movie, None).as_deref(),
            Some(
                "https://legendas.net/api/v1/search/movie?page=1&per_page=25&name=Synthetic%20Harbor%3A%20Returns"
            )
        );
        assert!(wants_portuguese(&episode));
        let mut french = episode.clone();
        french.languages = vec!["fr".to_string()];
        assert!(!wants_portuguese(&french));
        // Legendas.net is Brazilian Portuguese only: plain Portuguese is not it.
        let mut european = episode.clone();
        european.languages = vec!["pt".to_string(), "por".to_string()];
        assert!(!wants_portuguese(&european));
    }

    #[test]
    fn episode_results_keep_the_episode_on_legendas_net() {
        let dto: SearchDto = serde_json::from_str(TV_FIXTURE).expect("parses");
        let candidates = to_candidates(&dto, Some((2, 7)), Some("55001"));
        assert!(candidates.iter().all(|candidate| {
            candidate.match_hints.iter().any(|hint| {
                hint.kind == SubtitleMatchHintKind::ExternalId
                    && hint.value.as_deref() == Some("tmdb:55001")
            })
        }));
        // A search by name states no identity, and an answer naming another
        // TMDB id than the one searched is another title.
        let by_name = to_candidates(&dto, Some((2, 7)), None);
        assert_eq!(by_name.len(), 2);
        assert!(by_name.iter().all(|candidate| {
            candidate
                .match_hints
                .iter()
                .all(|hint| hint.kind != SubtitleMatchHintKind::ExternalId)
        }));
        assert!(to_candidates(&dto, Some((2, 7)), Some("99999")).is_empty());
        let found: Vec<_> = candidates
            .iter()
            .map(|c| (c.provider_file_id.as_str(), c.forced, c.uploader.as_deref()))
            .collect();
        assert_eq!(
            found,
            vec![
                (
                    "/uploads/synthetic/Synthetic.Harbor.S02E07.srt",
                    false,
                    Some("SyntheticSubs")
                ),
                ("/uploads/synthetic/forced.zip", true, Some("42")),
            ]
        );
        let refused: SearchDto =
            serde_json::from_str(r#"{"success":false,"error":"x","tv_shows":[]}"#).expect("parses");
        assert!(to_candidates(&refused, Some((2, 7)), Some("55001")).is_empty());
    }

    #[test]
    fn references_stay_on_legendas_net() {
        assert_eq!(reference_from_path("/a/b.srt").as_deref(), Some("/a/b.srt"));
        assert_eq!(reference_from_path("a/b.srt").as_deref(), Some("/a/b.srt"));
        assert_eq!(
            reference_from_path("https://legendas.net/a/b.zip?x=1").as_deref(),
            Some("/a/b.zip?x=1")
        );
        assert_eq!(reference_from_path("https://legendas.net.example/a"), None);
        assert_eq!(reference_from_path("//elsewhere.example/a"), None);
        assert_eq!(reference_from_path("/a/../b"), None);
        assert_eq!(reference_from_path("/a b"), None);
        assert_eq!(path_filename("/a/b.srt?x=1").as_deref(), Some("b.srt"));
        assert_eq!(path_filename("/download/12"), None);
    }

    #[test]
    fn login_answers_and_limits() {
        assert_eq!(
            parse_login(br#"{"access_token":"synthetic"}"#),
            Ok("synthetic".to_string())
        );
        assert!(matches!(
            parse_login(br#"{"msg":"bad"}"#),
            Err(Failure::InvalidResponse { .. })
        ));
        assert_eq!(
            limit_failure(Limit::Search, None),
            Failure::RateLimited {
                retry_after_seconds: SEARCH_LIMIT_SECONDS
            }
        );
        assert_eq!(
            limit_failure(Limit::Download, Some("120")),
            Failure::DownloadLimit {
                retry_after_seconds: 120
            }
        );
        assert_eq!(
            Failure::DownloadLimit {
                retry_after_seconds: 5
            }
            .into_plugin_error()
            .code,
            PluginErrorCode::from(codes::QUOTA_EXCEEDED)
        );
        assert_eq!(
            Failure::AuthFailed.validation_status(),
            SubtitleValidateConfigStatus::AuthFailed
        );
    }

    #[test]
    fn downloads_classify_the_file() {
        assert_eq!(file_format(b"PK\x03\x04", Some("x.srt")), "zip");
        assert_eq!(file_format(b"1\n00:00", Some("x.ass")), "ass");
        assert_eq!(file_format(b"1\n00:00", None), "srt");
    }

    #[test]
    fn a_refused_answer_is_described_and_not_quoted() {
        assert_eq!(
            http_failure(502, Some("text/html"), b"<html>synthetic page</html>".len()),
            Some(Failure::Upstream {
                status: 502,
                detail: "content type text/html, 27 bytes".to_string()
            })
        );
    }

    /// The bytes sent keep their member order, escapes and number forms.
    #[test]
    fn request_bodies_are_written_byte_for_byte() {
        const TEXT: &str = "Caf\u{e9} \"Quote\" \\ a/b <i>&\t\u{1}\n\u{1f600}";
        let credentials = Credentials {
            email: "user@example.invalid".to_string(),
            password: TEXT.to_string(),
        };
        assert_eq!(
            scryer_plugin_pdk::json::to_string(&login_body(&credentials)).unwrap(),
            r#"{"email":"user@example.invalid","password":"Café \"Quote\" \\ a/b <i>&\t\u0001\n😀"}"#
        );
    }
}
