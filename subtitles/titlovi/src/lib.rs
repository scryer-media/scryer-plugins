//! Titlovi subtitles, as a WASI Preview 2 component.
//!
//! Titlovi serves its Kodi add-on from `https://kodi.titlovi.com/api/subtitles`,
//! with a Titlovi account. The plugin implements
//! `scryer:subtitle/subtitle-provider@1.2.0` with:
//!
//! * `POST /gettoken` with the account's username and password, which returns
//!   a token, the user id and the token's expiry; the token is kept in plugin
//!   state until it expires or Titlovi refuses it;
//! * `GET /search` with the title, the languages, the season and the IMDb id,
//!   up to three pages;
//! * the result's own download link on `titlovi.com`, whose archive goes to
//!   Scryer as served.
//!
//! The API takes the credentials and the token as query parameters; the
//! plugin sends them nowhere else.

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

const PROVIDER_TYPE: &str = "titlovi";
const API_HOST: &str = "kodi.titlovi.com";
const SITE_HOST: &str = "titlovi.com";
const API_BASE: &str = "https://kodi.titlovi.com/api/subtitles";
const DOWNLOAD_BASE: &str = "https://titlovi.com/download/";
const USERNAME_FIELD: &str = "username";
const PASSWORD_FIELD: &str = "password";
/// Enough of a file for [`file_format`] to recognise an archive.
const SIGNATURE_BYTES: usize = 8;
const USER_AGENT: &str = concat!("Scryer-Titlovi/", env!("CARGO_PKG_VERSION"));

const TOKEN_STATE_KEY: &str = "titlovi.token";
const REQUEST_GATE_KEY: &str = "titlovi.request-start";
const COOLDOWN_KEY: &str = "titlovi.cooldown";
const REQUEST_INTERVAL_MS: u64 = 1_000;
/// Titlovi gives no Retry-After; this is the pause after a 429.
const RATE_LIMIT_SECONDS: i64 = 300;
const MAX_RATE_LIMIT_SECONDS: i64 = 3_600;
/// A token is renewed this long before Titlovi says it expires.
const TOKEN_MARGIN_MS: u64 = 5 * 60_000;
/// How long a token is trusted when its expiry cannot be read.
const TOKEN_FALLBACK_MS: u64 = 60 * 60_000;
/// Search pages read at most.
const MAX_PAGES: u32 = 3;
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
                    "Titlovi is a catalog subtitle provider and cannot generate subtitles",
                )
                .debug("SubtitleProviderMode::Catalog advertises no generate capability")
                .build(),
            ))
        }
        PluginSubtitleCommand::Sync(_) => PluginSubtitleCommandResult::Sync(PluginResult::Err(
            plugin_error(
                PluginErrorCode::Unsupported,
                "Titlovi cannot align subtitles",
            )
            .debug("SubtitleCapabilities::sync is None for this provider")
            .build(),
        )),
        PluginSubtitleCommand::Cleanup(_) => {
            PluginSubtitleCommandResult::Cleanup(PluginResult::Err(
                plugin_error(
                    PluginErrorCode::Unsupported,
                    "Titlovi cannot repair subtitles",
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
        name: "Titlovi".to_string(),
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
                    USERNAME_FIELD,
                    "Titlovi Username",
                    ConfigFieldType::String,
                    "Username of your Titlovi account.",
                ),
                field(
                    PASSWORD_FIELD,
                    "Titlovi Password",
                    ConfigFieldType::Password,
                    "Password of your Titlovi account.",
                ),
            ],
            default_base_url: Some(API_BASE.to_string()),
            allowed_hosts: vec![API_HOST.to_string(), SITE_HOST.to_string()],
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
    /// Titlovi refused the username and password, or the account has no API
    /// access.
    AuthFailed,
    RateLimited {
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
}

impl Failure {
    fn into_plugin_error(self) -> PluginError {
        match self {
            Self::MissingCredentials => plugin_error(
                PluginErrorCode::InvalidConfig,
                "A Titlovi username and password are required.",
            )
            .build(),
            Self::Transport { tls: true, detail } => plugin_error(
                codes::TLS_ERROR,
                "A secure connection to Titlovi could not be established.",
            )
            .debug(detail)
            .build(),
            Self::Transport { tls: false, detail } => plugin_error(
                PluginErrorCode::UpstreamUnavailable,
                "Titlovi could not be reached.",
            )
            .debug(detail)
            .build(),
            Self::NotFetched { code, detail } => {
                plugin_error(code, "The Titlovi file could not be fetched.")
                    .debug(detail)
                    .build()
            }
            Self::AuthFailed => plugin_error(
                PluginErrorCode::AuthFailed,
                "Titlovi refused the account, or the account has no API access.",
            )
            .build(),
            Self::RateLimited {
                retry_after_seconds,
            } => plugin_error(
                PluginErrorCode::RateLimited,
                "Titlovi asked Scryer to slow down.",
            )
            .retry_after_seconds(retry_after_seconds)
            .build(),
            Self::NotFound { detail } => plugin_error(
                codes::ITEM_NOT_FOUND,
                "The Titlovi subtitle no longer exists.",
            )
            .debug(detail)
            .build(),
            Self::Upstream { status, detail } => plugin_error(
                PluginErrorCode::UpstreamUnavailable,
                "Titlovi answered with a server error.",
            )
            .debug(format!("HTTP {status}: {detail}"))
            .build(),
            Self::UnexpectedStatus { status, detail } => plugin_error(
                PluginErrorCode::Temporary,
                "The Titlovi request could not be completed.",
            )
            .debug(format!("HTTP {status}: {detail}"))
            .build(),
            Self::InvalidResponse { detail } => plugin_error(
                codes::INVALID_RESPONSE,
                "Titlovi returned a response Scryer could not read.",
            )
            .debug(detail)
            .build(),
            Self::InvalidReference => plugin_error(
                codes::ITEM_NOT_FOUND,
                "The Titlovi subtitle reference is not valid.",
            )
            .build(),
        }
    }

    fn validation_status(&self) -> SubtitleValidateConfigStatus {
        match self {
            Self::MissingCredentials => SubtitleValidateConfigStatus::InvalidConfig,
            Self::AuthFailed => SubtitleValidateConfigStatus::AuthFailed,
            Self::RateLimited { .. } => SubtitleValidateConfigStatus::RateLimited,
            Self::Transport { .. } | Self::NotFetched { .. } | Self::Upstream { .. } => {
                SubtitleValidateConfigStatus::Unreachable
            }
            Self::NotFound { .. }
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
// Account and token
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct Credentials {
    username: String,
    password: String,
}

fn credentials() -> Result<Credentials, Failure> {
    let read = |key: &str| match config::get(key) {
        Ok(Some(value)) if !value.trim().is_empty() => Some(value.trim().to_string()),
        _ => None,
    };
    match (read(USERNAME_FIELD), read(PASSWORD_FIELD)) {
        (Some(username), Some(password)) => Ok(Credentials { username, password }),
        _ => Err(Failure::MissingCredentials),
    }
}

/// A token as kept in plugin state, tied to the username it was issued for.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Session {
    username: String,
    token: String,
    user_id: String,
    expires_ms: u64,
}

#[derive(Debug, Deserialize)]
struct TokenDto {
    #[serde(rename = "Token", default)]
    token: Option<String>,
    #[serde(rename = "UserId", default)]
    user_id: Option<serde_json::Value>,
    #[serde(rename = "ExpirationDate", default)]
    expiration_date: Option<String>,
}

async fn session(credentials: &Credentials, renew: bool) -> Result<Session, Failure> {
    if !renew
        && let Ok(Some(saved)) = var::get::<Session>(TOKEN_STATE_KEY)
        && saved.username == credentials.username
        && runtime::wall_now_ms() + TOKEN_MARGIN_MS < saved.expires_ms
    {
        return Ok(saved);
    }
    let url = format!(
        "{API_BASE}/gettoken?username={}&password={}&json=True",
        encode_component(&credentials.username),
        encode_component(&credentials.password)
    );
    let response = send(&url, "POST").await?;
    let body = response.body_bytes();
    match response.status_code() {
        401 | 403 => {
            let _ = var::remove(TOKEN_STATE_KEY);
            return Err(Failure::AuthFailed);
        }
        status => {
            if let Some(failure) =
                http_failure(status, content_type(response.headers()), body.len())
            {
                return Err(failure);
            }
        }
    }
    let session = parse_token(body, &credentials.username, runtime::wall_now_ms())?;
    let _ = var::set(TOKEN_STATE_KEY, session.clone());
    Ok(session)
}

fn parse_token(body: &[u8], username: &str, now_ms: u64) -> Result<Session, Failure> {
    let dto: TokenDto =
        scryer_plugin_pdk::json::from_slice(body).map_err(|error| Failure::InvalidResponse {
            detail: error.to_string(),
        })?;
    let token = dto
        .token
        .map(|token| token.trim().to_string())
        .filter(|token| !token.is_empty())
        .ok_or_else(|| Failure::InvalidResponse {
            detail: "login without a token".to_string(),
        })?;
    let user_id =
        dto.user_id
            .as_ref()
            .and_then(scalar_text)
            .ok_or_else(|| Failure::InvalidResponse {
                detail: "login without a user id".to_string(),
            })?;
    let expires_ms = dto
        .expiration_date
        .as_deref()
        .and_then(parse_timestamp_ms)
        .unwrap_or(now_ms + TOKEN_FALLBACK_MS);
    Ok(Session {
        username: username.to_string(),
        token,
        user_id,
        expires_ms,
    })
}

/// Milliseconds since the epoch for `YYYY-MM-DDTHH:MM:SS`, with optional
/// fraction and `Z` or `±HH:MM` offset; no offset is read as UTC.
fn parse_timestamp_ms(text: &str) -> Option<u64> {
    let text = text.trim();
    let (date, time) = text.split_once(['T', ' '])?;
    let mut date_parts = date.split('-');
    let year: i64 = date_parts.next()?.parse().ok()?;
    let month: u32 = date_parts.next()?.parse().ok()?;
    let day: u32 = date_parts.next()?.parse().ok()?;
    if date_parts.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let (clock, offset_seconds) = match time.find(['Z', 'z', '+', '-']) {
        Some(index) => {
            let zone = &time[index..];
            let offset = if zone.eq_ignore_ascii_case("z") {
                0
            } else {
                let sign = if zone.starts_with('-') { -1 } else { 1 };
                let (hours, minutes) = zone[1..].split_once(':').unwrap_or((&zone[1..], "0"));
                sign * (hours.parse::<i64>().ok()? * 3_600 + minutes.parse::<i64>().ok()? * 60)
            };
            (&time[..index], offset)
        }
        None => (time, 0),
    };
    let clock = clock.split('.').next()?;
    let mut clock_parts = clock.split(':');
    let hour: i64 = clock_parts.next()?.parse().ok()?;
    let minute: i64 = clock_parts.next()?.parse().ok()?;
    let second: i64 = clock_parts.next().unwrap_or("0").parse().ok()?;
    if hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    // Days from the civil date (proleptic Gregorian).
    let shifted_year = if month <= 2 { year - 1 } else { year };
    let era = shifted_year.div_euclid(400);
    let year_of_era = shifted_year - era * 400;
    let month_index = i64::from((month + 9) % 12);
    let day_of_year = (153 * month_index + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;
    let seconds = days * 86_400 + hour * 3_600 + minute * 60 + second - offset_seconds;
    u64::try_from(seconds).ok()?.checked_mul(1_000)
}

// ---------------------------------------------------------------------------
// Validate
// ---------------------------------------------------------------------------

async fn validate_config() -> SubtitlePluginValidateConfigResponse {
    let outcome = match credentials() {
        Ok(credentials) => session(&credentials, true).await.map(|_| ()),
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
    #[serde(rename = "SubtitleResults", default)]
    results: Option<Vec<ResultDto>>,
    #[serde(rename = "PagesAvailable", default)]
    pages: Option<i64>,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct ResultDto {
    #[serde(rename = "Title", default)]
    title: Option<String>,
    #[serde(rename = "Lang", default)]
    lang: Option<String>,
    #[serde(rename = "Link", default)]
    link: Option<String>,
    #[serde(rename = "Release", default)]
    release: Option<String>,
    #[serde(rename = "Season", default)]
    season: Option<i64>,
    #[serde(rename = "Episode", default)]
    episode: Option<i64>,
    #[serde(rename = "Year", default)]
    year: Option<i64>,
    #[serde(rename = "DownloadCount", default)]
    download_count: Option<i64>,
}

async fn search(
    request: &SubtitlePluginSearchRequest,
) -> Result<Vec<SubtitlePluginCandidate>, Failure> {
    let credentials = credentials()?;
    let languages = requested_languages(request);
    if languages.is_empty() {
        return Ok(Vec::new());
    }
    let episode = match request.media_kind {
        SubtitleQueryMediaKind::Episode => match (request.season, request.episode) {
            (Some(season), Some(episode)) if season >= 0 && episode > 0 => {
                Some((i64::from(season), i64::from(episode)))
            }
            _ => return Ok(Vec::new()),
        },
        SubtitleQueryMediaKind::Movie => None,
    };
    let title = request.title.trim();
    if title.is_empty() {
        return Ok(Vec::new());
    }
    let imdb_id = match request.media_kind {
        SubtitleQueryMediaKind::Episode => request.series_imdb_id.as_deref(),
        SubtitleQueryMediaKind::Movie => request.imdb_id.as_deref(),
    }
    .and_then(normalize_imdb_id);
    let lang = languages
        .iter()
        .map(|code| titlovi_language(code))
        .collect::<Vec<_>>()
        .join("|");
    let mut query = format!(
        "query={}&lang={}",
        encode_component(title),
        encode_component(&lang)
    );
    if let Some((season, _)) = episode {
        query.push_str(&format!("&season={season}"));
    }
    if let Some(imdb_id) = &imdb_id {
        query.push_str(&format!("&imdbID={imdb_id}"));
    }
    let wanted = Wanted::of(request, imdb_id);

    let mut results = Vec::new();
    let mut session = session(&credentials, false).await?;
    let mut renewed = false;
    let mut page = 1;
    loop {
        let url = format!(
            "{API_BASE}/search?{query}&token={}&userid={}&json=True{}",
            encode_component(&session.token),
            encode_component(&session.user_id),
            if page > 1 {
                format!("&pg={page}")
            } else {
                String::new()
            }
        );
        let response = send(&url, "GET").await?;
        let body = response.body_bytes();
        if matches!(response.status_code(), 401 | 403) {
            // A token Titlovi no longer accepts is renewed once.
            if renewed {
                return Err(Failure::AuthFailed);
            }
            renewed = true;
            session = self::session(&credentials, true).await?;
            continue;
        }
        if let Some(failure) = http_failure(
            response.status_code(),
            content_type(response.headers()),
            body.len(),
        ) {
            return Err(failure);
        }
        let dto: SearchDto = scryer_plugin_pdk::json::from_slice(body).map_err(|error| {
            Failure::InvalidResponse {
                detail: error.to_string(),
            }
        })?;
        let rows = dto.results.unwrap_or_default();
        let empty = rows.is_empty();
        results.extend(rows);
        let pages = dto.pages.unwrap_or(1).max(1);
        if empty || i64::from(page) >= pages || page >= MAX_PAGES {
            break;
        }
        page += 1;
    }
    Ok(to_candidates(&results, &languages, episode, &wanted))
}

/// What a row has to name to count as the requested title. Titlovi's search
/// is free text, so a row is another title until its own name says otherwise.
struct Wanted {
    /// The requested title and its aliases, normalized.
    titles: BTreeSet<String>,
    year: Option<i64>,
    /// The IMDb id the search was narrowed by, and the hint that states it.
    imdb: Option<(SubtitleMatchHintKind, String)>,
}

impl Wanted {
    fn of(request: &SubtitlePluginSearchRequest, imdb_id: Option<String>) -> Self {
        let titles = std::iter::once(&request.title)
            .chain(request.title_aliases.iter())
            .chain(request.title_candidates.iter())
            .map(|title| normalize_title(title))
            .filter(|title| !title.is_empty())
            .collect();
        let kind = match request.media_kind {
            SubtitleQueryMediaKind::Episode => SubtitleMatchHintKind::SeriesImdbId,
            SubtitleQueryMediaKind::Movie => SubtitleMatchHintKind::ImdbId,
        };
        Self {
            titles,
            year: request.year.map(i64::from),
            imdb: imdb_id.map(|id| (kind, id)),
        }
    }

    /// Whether a row's title, or the alternate title after "aka", is the
    /// requested one.
    fn names(&self, row_title: &str) -> bool {
        let lower = row_title.to_lowercase();
        let (title, alternate) = match lower.split_once(" aka ") {
            Some((title, alternate)) => (title, Some(alternate)),
            None => (lower.as_str(), None),
        };
        std::iter::once(title)
            .chain(alternate)
            .map(normalize_title)
            .any(|name| !name.is_empty() && self.titles.contains(&name))
    }

    /// Whether a row's year, when both sides state one, is the requested one.
    fn year_fits(&self, row_year: Option<i64>) -> bool {
        match (self.year, row_year.filter(|year| *year > 0)) {
            (Some(wanted), Some(found)) => wanted == found,
            _ => true,
        }
    }
}

/// Lowercase letters and digits, one space apart.
fn normalize_title(title: &str) -> String {
    title
        .to_lowercase()
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn to_candidates(
    results: &[ResultDto],
    languages: &[&'static str],
    episode: Option<(i64, i64)>,
    wanted: &Wanted,
) -> Vec<SubtitlePluginCandidate> {
    let mut seen = BTreeSet::new();
    let mut candidates = Vec::new();
    for row in results {
        let Some(language) = row.lang.as_deref().and_then(language_from_titlovi) else {
            continue;
        };
        if !languages.contains(&language) {
            continue;
        }
        let Some(reference) = row.link.as_deref().and_then(reference_from_link) else {
            continue;
        };
        if let Some((season, number)) = episode {
            if row.season != Some(season) {
                continue;
            }
            // Episode 0 is a season pack.
            match row.episode {
                Some(0) => {}
                Some(found) if found == number => {}
                _ => continue,
            }
        }
        if !seen.insert((reference.clone(), language)) {
            continue;
        }
        let release = row
            .release
            .as_deref()
            .map(str::trim)
            .filter(|release| !release.is_empty())
            .map(str::to_string);
        let mut match_hints = vec![SubtitleMatchHint {
            kind: SubtitleMatchHintKind::Language,
            value: Some(language.to_string()),
        }];
        // A row states the title only by its own name: the search is free
        // text and answers with other titles too. The IMDb id the search was
        // narrowed by is stated as well when the name and the year agree.
        if let Some(title) = row
            .title
            .as_deref()
            .map(str::trim)
            .filter(|title| wanted.names(title))
        {
            match_hints.push(SubtitleMatchHint {
                kind: SubtitleMatchHintKind::Title,
                value: Some(title.to_string()),
            });
            if let Some((kind, imdb_id)) = &wanted.imdb
                && wanted.year_fits(row.year)
            {
                match_hints.push(SubtitleMatchHint {
                    kind: *kind,
                    value: Some(imdb_id.clone()),
                });
            }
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
            language: language.to_string(),
            release_info: release,
            hearing_impaired: false,
            forced: false,
            ai_translated: false,
            machine_translated: false,
            uploader: None,
            download_count: row.download_count,
            match_hints,
        });
    }
    candidates
}

/// `type-mediaid` from a Titlovi download link such as
/// `https://titlovi.com/download/?type=1&mediaid=12345`.
fn reference_from_link(link: &str) -> Option<String> {
    let rest = link
        .trim()
        .strip_prefix("https://")
        .or_else(|| link.trim().strip_prefix("http://"))?;
    let (host, path_and_query) = rest.split_once('/')?;
    let host = host.to_ascii_lowercase();
    if host != SITE_HOST && host != "www.titlovi.com" {
        return None;
    }
    let (_, query) = path_and_query.split_once('?')?;
    let mut kind = None;
    let mut media = None;
    for pair in query.split('&') {
        match pair.split_once('=') {
            Some(("type", value)) => kind = Some(value),
            Some(("mediaid", value)) => media = Some(value),
            _ => {}
        }
    }
    let reference = format!("{}-{}", kind?, media?);
    parse_reference(&reference).is_some().then_some(reference)
}

fn parse_reference(reference: &str) -> Option<(&str, &str)> {
    let (kind, media) = reference.split_once('-')?;
    let digits = |part: &str| {
        !part.is_empty()
            && part.len() <= MAX_REFERENCE_DIGITS
            && part.bytes().all(|byte| byte.is_ascii_digit())
    };
    (digits(kind) && digits(media)).then_some((kind, media))
}

// ---------------------------------------------------------------------------
// Download
// ---------------------------------------------------------------------------

async fn download(
    request: &SubtitlePluginDownloadRequest,
) -> Result<SubtitlePluginDownloadResponse, Failure> {
    let reference = request.provider_file_id.trim();
    let Some((kind, media)) = parse_reference(reference) else {
        return Err(Failure::InvalidReference);
    };
    let response = fetch_file(&format!("{DOWNLOAD_BASE}?type={kind}&mediaid={media}")).await?;
    if matches!(response.status, 401 | 403) {
        return Err(Failure::AuthFailed);
    }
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
    let filename = filename.unwrap_or_else(|| format!("titlovi-{media}.{format}"));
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

fn new_request(url: &str, method: &str) -> HttpRequest {
    HttpRequest::new(url)
        .with_method(method)
        .with_header("Accept", "application/json, */*")
        .with_header("User-Agent", USER_AGENT)
}

/// Fetch a file and leave it on the host.
async fn fetch_file(url: &str) -> Result<HeldResponse, Failure> {
    pace().await?;
    let response = held::http(&new_request(url, "GET"), HeldBody::new(), None)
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

async fn send(url: &str, method: &str) -> Result<HttpResponse, Failure> {
    pace().await?;
    let mut request = new_request(url, method);
    let body = if method == "POST" {
        request = request.with_header("Content-Length", "0");
        Some(Vec::new())
    } else {
        None
    };
    let response = http::request::<Vec<u8>>(&request, body).map_err(|error| {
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
        .and_then(|value| value.trim().parse::<i64>().ok())
        .filter(|seconds| *seconds > 0)
        .unwrap_or(RATE_LIMIT_SECONDS)
        .min(MAX_RATE_LIMIT_SECONDS);
    runtime::CooldownGate::new(COOLDOWN_KEY)
        .defer_for(u64::try_from(seconds).unwrap_or(0).saturating_mul(1_000));
    Failure::RateLimited {
        retry_after_seconds: seconds,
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
// Identifiers, encoding and languages
// ---------------------------------------------------------------------------

fn scalar_text(value: &serde_json::Value) -> Option<String> {
    let text = match value {
        serde_json::Value::Number(number) => number.to_string(),
        serde_json::Value::String(text) => text.trim().to_string(),
        _ => return None,
    };
    (!text.is_empty()).then_some(text)
}

fn normalize_imdb_id(raw: &str) -> Option<String> {
    let digits = raw.trim().trim_start_matches("tt");
    (!digits.is_empty() && digits.len() <= 10 && digits.bytes().all(|b| b.is_ascii_digit()))
        .then(|| format!("tt{digits}"))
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

/// Scryer's code and Titlovi's language name. Titlovi lists Serbian Cyrillic
/// separately (`Cirilica`); Scryer has one Serbian code, which other
/// providers fill with Latin, so only `Srpski` is asked for.
const LANGUAGES: &[(&str, &str)] = &[
    ("srp", "Srpski"),
    ("hrv", "Hrvatski"),
    ("bos", "Bosanski"),
    ("slv", "Slovenski"),
    ("mkd", "Makedonski"),
    ("eng", "English"),
];

fn titlovi_language(scryer: &str) -> &'static str {
    LANGUAGES
        .iter()
        .find(|(code, _)| *code == scryer)
        .map_or("English", |(_, name)| *name)
}

fn language_from_titlovi(name: &str) -> Option<&'static str> {
    LANGUAGES
        .iter()
        .find(|(_, titlovi)| titlovi.eq_ignore_ascii_case(name.trim()))
        .map(|(code, _)| *code)
}

fn requested_languages(request: &SubtitlePluginSearchRequest) -> Vec<&'static str> {
    let mut seen = BTreeSet::new();
    request
        .languages
        .iter()
        .filter_map(
            |code| match code.trim().replace('_', "-").to_ascii_lowercase().as_str() {
                "sr" | "srp" | "scc" | "sr-latn" => Some("srp"),
                "hr" | "hrv" | "scr" => Some("hrv"),
                "bs" | "bos" => Some("bos"),
                "sl" | "slv" => Some("slv"),
                "mk" | "mkd" | "mac" => Some("mkd"),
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
            imdb_id: Some("tt7000001".to_string()),
            series_imdb_id: Some("7000002".to_string()),
            title: "Synthetic Harbor".to_string(),
            title_aliases: vec![],
            title_candidates: vec![],
            year: Some(2011),
            season: Some(2),
            episode: Some(7),
            absolute_episode: None,
            community_entry: None,
            external_ids: Default::default(),
            languages: vec!["sr".to_string(), "hrv".to_string(), "fr".to_string()],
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

    /// A `/search` page, with synthetic values.
    const SEARCH_FIXTURE: &str = r#"{
        "SubtitleResults": [
            {"Id": 900001, "Title": "Synthetic Harbor", "Lang": "Srpski", "Season": 2, "Episode": 7,
             "Release": "Synthetic.Harbor.S02E07.1080p.WEB", "DownloadCount": 41,
             "Link": "https://titlovi.com/download/?type=1&mediaid=900001"},
            {"Id": 900002, "Title": "Synthetic Harbor", "Lang": "Hrvatski", "Season": 2, "Episode": 0,
             "Release": "Synthetic.Harbor.S02.Complete",
             "Link": "https://titlovi.com/download/?type=1&mediaid=900002"},
            {"Id": 900003, "Title": "Synthetic Harbor", "Lang": "Srpski", "Season": 2, "Episode": 8,
             "Link": "https://titlovi.com/download/?type=1&mediaid=900003"},
            {"Id": 900004, "Title": "Synthetic Harbor", "Lang": "Cirilica", "Season": 2, "Episode": 7,
             "Link": "https://titlovi.com/download/?type=1&mediaid=900004"},
            {"Id": 900005, "Title": "Synthetic Harbor", "Lang": "Srpski", "Season": 2, "Episode": 7,
             "Link": "https://elsewhere.example/download/?type=1&mediaid=900005"}
        ],
        "PagesAvailable": 1
    }"#;

    #[test]
    fn descriptor_asks_for_an_account() {
        let ProviderDescriptor::Subtitle(subtitle) = descriptor().provider else {
            panic!("a subtitle descriptor");
        };
        assert_eq!(subtitle.provider_type, "titlovi");
        let keys: Vec<_> = subtitle
            .config_fields
            .iter()
            .map(|f| f.key.as_str())
            .collect();
        assert_eq!(keys, vec!["username", "password"]);
        assert_eq!(
            subtitle.config_fields[1].field_type,
            ConfigFieldType::Password
        );
        assert_eq!(
            subtitle.allowed_hosts,
            vec!["kodi.titlovi.com".to_string(), "titlovi.com".to_string()]
        );
    }

    #[test]
    fn languages_map_both_ways() {
        assert_eq!(
            requested_languages(&request(SubtitleQueryMediaKind::Episode)),
            vec!["srp", "hrv"]
        );
        assert_eq!(titlovi_language("hrv"), "Hrvatski");
        assert_eq!(language_from_titlovi("srpski"), Some("srp"));
        assert_eq!(language_from_titlovi("Cirilica"), None);
    }

    #[test]
    fn episode_results_keep_the_episode_and_season_packs() {
        let dto: SearchDto = serde_json::from_str(SEARCH_FIXTURE).expect("parses");
        let rows = dto.results.expect("rows");
        let wanted = Wanted::of(&request(SubtitleQueryMediaKind::Episode), None);
        let candidates = to_candidates(&rows, &["srp", "hrv"], Some((2, 7)), &wanted);
        let found: Vec<_> = candidates
            .iter()
            .map(|c| (c.provider_file_id.as_str(), c.language.as_str()))
            .collect();
        assert_eq!(found, vec![("1-900001", "srp"), ("1-900002", "hrv")]);
        assert_eq!(candidates[0].download_count, Some(41));
        assert_eq!(
            candidates[0].release_info.as_deref(),
            Some("Synthetic.Harbor.S02E07.1080p.WEB")
        );
        assert!(to_candidates(&rows, &["srp"], Some((3, 7)), &wanted).is_empty());
    }

    #[test]
    fn only_a_row_named_like_the_request_states_the_title() {
        let row = |title: &str, year: Option<i64>| ResultDto {
            title: Some(title.to_string()),
            lang: Some("Srpski".to_string()),
            link: Some("https://titlovi.com/download/?type=1&mediaid=900001".to_string()),
            season: Some(2),
            episode: Some(7),
            year,
            ..ResultDto::default()
        };
        let request = request(SubtitleQueryMediaKind::Episode);
        let has = |rows: &[ResultDto], wanted: &Wanted, kind: SubtitleMatchHintKind| {
            let candidates = to_candidates(rows, &["srp"], Some((2, 7)), wanted);
            assert_eq!(candidates.len(), 1, "the row is still listed");
            candidates[0]
                .match_hints
                .iter()
                .any(|hint| hint.kind == kind)
        };
        let by_title = Wanted::of(&request, None);
        let by_imdb = Wanted::of(&request, Some("tt7000002".to_string()));

        // The free-text search also answers with other titles.
        let other = [row("Synthetic Harbor Lights", None)];
        assert!(!has(&other, &by_title, SubtitleMatchHintKind::Title));
        assert!(!has(&other, &by_imdb, SubtitleMatchHintKind::SeriesImdbId));

        let same = [row("Sinteticka luka aka Synthetic Harbor", None)];
        assert!(has(&same, &by_title, SubtitleMatchHintKind::Title));
        assert!(!has(&same, &by_title, SubtitleMatchHintKind::SeriesImdbId));
        assert!(has(&same, &by_imdb, SubtitleMatchHintKind::SeriesImdbId));

        // The same name from another year is not the title the id names.
        let remake = [row("Synthetic Harbor", Some(1987))];
        assert!(has(&remake, &by_imdb, SubtitleMatchHintKind::Title));
        assert!(!has(&remake, &by_imdb, SubtitleMatchHintKind::SeriesImdbId));
    }

    #[test]
    fn references_come_from_titlovi_links_only() {
        assert_eq!(
            reference_from_link("https://titlovi.com/download/?type=1&mediaid=900001").as_deref(),
            Some("1-900001")
        );
        assert_eq!(
            reference_from_link("https://titlovi.com/download/?mediaid=9"),
            None
        );
        assert_eq!(
            reference_from_link("https://titlovi.com.example/download/?type=1&mediaid=9"),
            None
        );
        assert_eq!(parse_reference("1-900001"), Some(("1", "900001")));
        assert_eq!(parse_reference("1-90/01"), None);
        assert_eq!(parse_reference("900001"), None);
    }

    #[test]
    fn login_answers_become_a_session() {
        let session = parse_token(
            br#"{"Token":"synthetic-token","UserId":4242,"ExpirationDate":"2026-12-25T10:30:00"}"#,
            "synthetic-user",
            0,
        )
        .expect("parses");
        assert_eq!(session.token, "synthetic-token");
        assert_eq!(session.user_id, "4242");
        assert_eq!(
            session.expires_ms,
            parse_timestamp_ms("2026-12-25T10:30:00Z").unwrap()
        );
        let fallback =
            parse_token(br#"{"Token":"t","UserId":"7"}"#, "synthetic-user", 1_000).expect("parses");
        assert_eq!(fallback.expires_ms, 1_000 + TOKEN_FALLBACK_MS);
        assert!(matches!(
            parse_token(br#"{"UserId":7}"#, "u", 0),
            Err(Failure::InvalidResponse { .. })
        ));
    }

    #[test]
    fn timestamps_parse_with_and_without_offsets() {
        assert_eq!(parse_timestamp_ms("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            parse_timestamp_ms("2000-03-01T00:00:00"),
            Some(951_868_800_000)
        );
        assert_eq!(
            parse_timestamp_ms("2026-12-25T10:30:00.1234567+01:00"),
            parse_timestamp_ms("2026-12-25T09:30:00Z")
        );
        assert_eq!(parse_timestamp_ms("not a date"), None);
        assert_eq!(parse_timestamp_ms("2026-13-01T00:00:00"), None);
    }

    #[test]
    fn failures_reach_the_host_as_codes() {
        assert_eq!(
            Failure::AuthFailed.into_plugin_error().code,
            PluginErrorCode::AuthFailed
        );
        assert_eq!(
            Failure::AuthFailed.validation_status(),
            SubtitleValidateConfigStatus::AuthFailed
        );
        let limited = Failure::RateLimited {
            retry_after_seconds: 300,
        }
        .into_plugin_error();
        assert_eq!(limited.code, PluginErrorCode::RateLimited);
        assert_eq!(limited.retry_after_seconds, Some(300));
        assert_eq!(
            Failure::MissingCredentials.into_plugin_error().code,
            PluginErrorCode::InvalidConfig
        );
    }

    #[test]
    fn downloads_name_and_classify_the_file() {
        assert_eq!(
            content_disposition_filename(r#"attachment; filename="Synthetic.Harbor.zip""#)
                .as_deref(),
            Some("Synthetic.Harbor.zip")
        );
        assert_eq!(
            content_disposition_filename("attachment; filename=../"),
            None
        );
        assert_eq!(file_format(b"PK\x03\x04", None), "zip");
        assert_eq!(file_format(b"Rar!\x1a\x07\x01", None), "rar");
        assert_eq!(file_format(b"1\n00:00", Some("a.srt")), "srt");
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
}
