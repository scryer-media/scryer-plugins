use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use newznab_common::{
    NewznabConfig, NewznabHitBudget, NewznabHttpBehavior, SearchRequest, SearchResult,
    current_sdk_constraint, execute_full_search, execute_raw_search,
};
use scryer_plugin_pdk::component::StructuredPluginError;
use scryer_plugin_pdk::error::plugin_error_from;
use scryer_plugin_pdk::held::{self, HeldBody, HeldPayload};
use scryer_plugin_pdk::runtime::{self, PluginHttpRequest};
#[cfg(not(test))]
use scryer_plugin_pdk::var;
use scryer_plugin_pdk::{Error, HttpRequest, PluginSubtitleCommand, PluginSubtitleCommandResult};
use scryer_plugin_pdk::{codes, plugin_error as pdk_error};
use scryer_plugin_sdk::{
    ConfigFieldDef, ConfigFieldRole, ConfigFieldType, ConfigFieldValueSource,
    IndexerSearchIncompleteReason, IndexerSearchPluginError, PluginDescriptor, PluginError,
    PluginErrorCode, PluginErrorDetails, PluginResult, ProviderDescriptor, SDK_VERSION,
    SubtitleCapabilities, SubtitleDescriptor, SubtitleMatchHint, SubtitleMatchHintKind,
    SubtitlePluginCandidate, SubtitlePluginDownloadRequest, SubtitlePluginDownloadResponse,
    SubtitlePluginSearchRequest, SubtitlePluginSearchResponse,
    SubtitlePluginValidateConfigResponse, SubtitleProviderMode, SubtitleQueryMediaKind,
    SubtitleValidateConfigStatus,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use url::Url;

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
    descriptor = build_descriptor,
    handler = handle_subtitle_command,
);

const PROVIDER_ID: &str = "amenzb-subtitles";
const PROVIDER_TYPE: &str = "amenzb";
const DEFAULT_BASE_URL: &str = "https://amenzb.moe";
const DEFAULT_API_PATH: &str = "/api";
const DEFAULT_CATEGORY: &str = "5070";
const DEFAULT_MAX_RESULTS: usize = 20;
const DEFAULT_MAX_DETAIL_FETCHES: usize = 10;
const API_MAX_RESULTS: usize = 100;
const DEFAULT_DAILY_HIT_CAP: u32 = 9_000;
const MAX_REDIRECTS: usize = 3;
const MAX_SUBTITLE_BYTES: usize = 2 * 1024 * 1024;
const RATE_LIMIT_BACKOFF_SECONDS: u64 = 30;
const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
    (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36";

/// Dispatch one `scryer:subtitle/subtitle-provider@1.2.0` operation.
///
/// One arm per former `#[plugin_fn]`, with the bodies unchanged. What changes
/// is the failure channel: before the move a failed search or a malformed
/// `provider_file_id` was an `FnResult` fault, so the host saw a string and a
/// generic ABI failure. Both are now typed `PluginResult::Err`s carrying the
/// classification `plugin_error` already made for `download`, which is how the
/// rate-limit `retry_after_seconds` reaches Scryer instead of being dropped.
async fn handle_subtitle_command(command: PluginSubtitleCommand) -> PluginSubtitleCommandResult {
    match command {
        PluginSubtitleCommand::ValidateConfig(_) => {
            PluginSubtitleCommandResult::ValidateConfig(PluginResult::Ok(validate_config()))
        }
        PluginSubtitleCommand::Search(request) => {
            PluginSubtitleCommandResult::Search(search_outcome(search(&request).await))
        }
        PluginSubtitleCommand::Download(request) => {
            PluginSubtitleCommandResult::Download(match download(&request).await {
                Ok(response) => PluginResult::Ok(response),
                Err(error) => PluginResult::Err(plugin_error(error)),
            })
        }
        // ameNZB is a `Catalog` provider, so the host never routes a generation
        // request here. The arm answers in-band rather than trapping, because a
        // missing capability is information the host can act on and an
        // `invocation-error` is not.
        PluginSubtitleCommand::Generate(_) => {
            PluginSubtitleCommandResult::Generate(PluginResult::Err(
                pdk_error(
                    PluginErrorCode::Unsupported,
                    "ameNZB does not generate subtitles",
                )
                .debug("amenzb-subtitles is a catalog provider; it has no generation mode")
                .build(),
            ))
        }
        // Alignment moved into this envelope when the subtitle-sync plugin
        // migrated off its own transport, so every subtitle provider now sees
        // the operation whether or not it can serve one. ameNZB cannot: it has
        // no audio decoder and advertises no `sync` capability. Same in-band
        // refusal as `Generate`, for the same reason.
        PluginSubtitleCommand::Sync(_) => PluginSubtitleCommandResult::Sync(PluginResult::Err(
            pdk_error(
                PluginErrorCode::Unsupported,
                "ameNZB cannot align subtitles",
            )
            .debug("SubtitleCapabilities::sync is None for this provider")
            .build(),
        )),
        PluginSubtitleCommand::Cleanup(_) => {
            PluginSubtitleCommandResult::Cleanup(PluginResult::Err(
                pdk_error(
                    PluginErrorCode::Unsupported,
                    "ameNZB cannot repair subtitles",
                )
                .debug("SubtitleCapabilities::supports_text_cleanup is false for this provider")
                .build(),
            ))
        }
    }
}

fn validate_config() -> SubtitlePluginValidateConfigResponse {
    match AmenzbConfig::from_host() {
        Ok(config) if config.api_key.trim().is_empty() => SubtitlePluginValidateConfigResponse {
            status: SubtitleValidateConfigStatus::InvalidConfig,
            message: Some("ameNZB API key is required".to_string()),
            retry_after_seconds: None,
        },
        Ok(_) => SubtitlePluginValidateConfigResponse {
            status: SubtitleValidateConfigStatus::Valid,
            message: None,
            retry_after_seconds: None,
        },
        Err(error) => SubtitlePluginValidateConfigResponse {
            status: SubtitleValidateConfigStatus::InvalidConfig,
            message: Some(error),
            retry_after_seconds: None,
        },
    }
}

async fn search(
    request: &SubtitlePluginSearchRequest,
) -> Result<Vec<SubtitlePluginCandidate>, AmenzbError> {
    let config = AmenzbConfig::from_host().map_err(AmenzbError::Message)?;
    subtitle_search_impl(&config, request).await
}

/// What a search answers across the component boundary.
///
/// A pacing failure that carries a retry delay or typed details (the engine's
/// deadline deferral, an upstream 429 with its `Deferred` detail) is returned
/// unchanged, so the host can cool this provider down for the delay instead of
/// calling it again at once. Only an unstructured "not right now" (the local
/// hit budget, a 429 the engine could not describe further) still answers with
/// no candidates.
fn search_outcome(
    outcome: Result<Vec<SubtitlePluginCandidate>, AmenzbError>,
) -> PluginResult<SubtitlePluginSearchResponse> {
    match outcome {
        Ok(results) => PluginResult::Ok(SubtitlePluginSearchResponse { results }),
        Err(AmenzbError::RateLimited(_)) => {
            PluginResult::Ok(SubtitlePluginSearchResponse::default())
        }
        // A used-up request allowance with no pacing structure is the same
        // "not right now"; the engine reports it as `quota_exceeded`.
        Err(AmenzbError::Plugin(error))
            if error.code == PluginErrorCode::from(codes::QUOTA_EXCEEDED)
                && !carries_pacing(&error) =>
        {
            PluginResult::Ok(SubtitlePluginSearchResponse::default())
        }
        Err(error) => PluginResult::Err(plugin_error(error)),
    }
}

/// Whether a classified error tells the host when to try again.
fn carries_pacing(error: &PluginError) -> bool {
    error.details.is_some() || error.retry_after_seconds.is_some()
}

/// An upstream 429 this plugin saw itself, in the shape the shared engine
/// reports one: `RateLimited`, with the `Deferred` detail the host turns into
/// a cooldown, and the upstream's `Retry-After` when it sent one.
fn upstream_rate_limited(retry_after_seconds: Option<u64>) -> AmenzbError {
    let retry_after_seconds =
        retry_after_seconds.map(|seconds| i64::try_from(seconds).unwrap_or(i64::MAX));
    let builder = pdk_error(PluginErrorCode::RateLimited, "ameNZB rate limit reached")
        .debug("ameNZB answered HTTP 429")
        .details(PluginErrorDetails::IndexerSearch(
            IndexerSearchPluginError::Deferred {
                reason: IndexerSearchIncompleteReason::RateLimited,
                retry_after_seconds,
            },
        ));
    AmenzbError::Plugin(
        match retry_after_seconds {
            Some(seconds) => builder.retry_after_seconds(seconds),
            None => builder,
        }
        .build(),
    )
}

async fn download(
    request: &SubtitlePluginDownloadRequest,
) -> Result<SubtitlePluginDownloadResponse, AmenzbError> {
    let config = AmenzbConfig::from_host().map_err(AmenzbError::Message)?;
    let reference: AmenzbDownloadRef = scryer_plugin_pdk::json::from_str(&request.provider_file_id)
        .map_err(|error| AmenzbError::Message(format!("invalid ameNZB file reference: {error}")))?;
    subtitle_download_impl(&config, &reference).await
}

fn build_descriptor() -> PluginDescriptor {
    PluginDescriptor {
        id: PROVIDER_ID.to_string(),
        name: "ameNZB Subtitles".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        sdk_version: SDK_VERSION.to_string(),
        sdk_constraint: current_sdk_constraint(),
        socket_permissions: vec![],
        settings: Vec::new(),
        provider: ProviderDescriptor::Subtitle(SubtitleDescriptor {
            provider_type: PROVIDER_TYPE.to_string(),
            provider_aliases: vec!["amenzb.moe".to_string()],
            config_fields: config_fields(),
            default_base_url: Some(DEFAULT_BASE_URL.to_string()),
            allowed_hosts: vec![],
            capabilities: SubtitleCapabilities {
                mode: SubtitleProviderMode::Catalog,
                supported_media_kinds: vec![SubtitleQueryMediaKind::Episode],
                recommended_facets: vec!["anime".to_string()],
                supports_hash_lookup: false,
                supports_forced: false,
                supports_hearing_impaired: false,
                supports_ai_translated: false,
                supports_machine_translated: false,
                supported_languages: vec![],
                ..SubtitleCapabilities::default()
            },
        }),
    }
}

fn config_fields() -> Vec<ConfigFieldDef> {
    vec![
        connection_field(
            "base_url",
            "Base URL",
            true,
            Some(DEFAULT_BASE_URL),
            Some("ameNZB site URL"),
        ),
        field(
            "api_key",
            "API Key",
            ConfigFieldType::Password,
            true,
            None,
            Some("ameNZB API key. Required for Newznab search; keys are IP-pinned by ameNZB."),
        ),
        field(
            "api_path",
            "API Path",
            ConfigFieldType::String,
            false,
            Some(DEFAULT_API_PATH.to_string()),
            Some("Newznab API endpoint path"),
        ),
        field(
            "max_results",
            "Max Results",
            ConfigFieldType::Number,
            false,
            Some(DEFAULT_MAX_RESULTS.to_string()),
            Some("Default search result count; hard-capped at 100"),
        ),
        field(
            "max_detail_fetches",
            "Max Detail Fetches",
            ConfigFieldType::Number,
            false,
            Some(DEFAULT_MAX_DETAIL_FETCHES.to_string()),
            Some("Maximum release pages fetched during one subtitle search"),
        ),
        field(
            "category",
            "Category",
            ConfigFieldType::String,
            false,
            Some(DEFAULT_CATEGORY.to_string()),
            Some("Default Newznab category. 5070 is anime."),
        ),
        field(
            "healthy_only",
            "Healthy Only",
            ConfigFieldType::Bool,
            false,
            Some("false".to_string()),
            Some("Send healthy=1 to filter for releases ameNZB considers healthy"),
        ),
        field(
            "hourly_hit_cap",
            "Hourly Hit Cap",
            ConfigFieldType::Number,
            false,
            Some("450".to_string()),
            Some("Maximum ameNZB API requests per hour before searches return no results"),
        ),
        field(
            "daily_hit_cap",
            "Daily Hit Cap",
            ConfigFieldType::Number,
            false,
            Some(DEFAULT_DAILY_HIT_CAP.to_string()),
            Some("Maximum ameNZB API requests per day before searches return no results"),
        ),
    ]
}

#[derive(Debug, Clone)]
struct AmenzbConfig {
    base_url: String,
    api_key: String,
    api_path: String,
    max_results: usize,
    max_detail_fetches: usize,
    category: Option<String>,
    healthy_only: bool,
}

impl AmenzbConfig {
    fn from_host() -> Result<Self, String> {
        Ok(Self {
            base_url: config_value("base_url").unwrap_or_else(|| DEFAULT_BASE_URL.to_string()),
            api_key: config_value("api_key").unwrap_or_default(),
            api_path: config_value("api_path").unwrap_or_else(|| DEFAULT_API_PATH.to_string()),
            max_results: config_usize("max_results", DEFAULT_MAX_RESULTS).clamp(1, API_MAX_RESULTS),
            max_detail_fetches: config_usize("max_detail_fetches", DEFAULT_MAX_DETAIL_FETCHES),
            category: config_value("category").or_else(|| Some(DEFAULT_CATEGORY.to_string())),
            healthy_only: config_bool("healthy_only", false),
        })
    }

    fn site_url(&self) -> &str {
        self.base_url.trim_end_matches('/')
    }

    fn newznab_config(&self, additional_params: &str) -> NewznabConfig {
        let mut config = NewznabConfig {
            base_url: self.base_url.clone(),
            api_key: self.api_key.clone(),
            api_path: self.api_path.clone(),
            additional_params: additional_params.to_string(),
            page_size: self.max_results,
            http_behavior: NewznabHttpBehavior::default(),
        };
        apply_http_behavior(&mut config);
        config
    }

    fn http_behavior(&self) -> NewznabHttpBehavior {
        let mut config = NewznabConfig {
            base_url: self.base_url.clone(),
            api_key: self.api_key.clone(),
            api_path: self.api_path.clone(),
            additional_params: String::new(),
            page_size: self.max_results,
            http_behavior: NewznabHttpBehavior::default(),
        };
        apply_http_behavior(&mut config);
        config.http_behavior
    }
}

fn apply_http_behavior(config: &mut NewznabConfig) {
    config.http_behavior = NewznabHttpBehavior {
        plugin_id: PROVIDER_ID.to_string(),
        canonical_imdb_ids: newznab_common::host_canonical_imdb_ids(),
        user_agent: USER_AGENT.to_string(),
        pre_request_delay: Duration::from_millis(250),
        retry_total_budget: Duration::from_secs(30),
        retry_default_delay: Duration::from_secs(RATE_LIMIT_BACKOFF_SECONDS),
        retry_max_delay: Duration::from_secs(120),
        retry_max_attempts: 2,
        max_search_pages: 1,
        hit_budget: Some(NewznabHitBudget {
            var_key: "amenzb_subtitles.http_hits".to_string(),
            hourly_limit: config_u32("hourly_hit_cap", 450),
            daily_limit: config_u32("daily_hit_cap", DEFAULT_DAILY_HIT_CAP),
        }),
    };
}

async fn subtitle_search_impl(
    config: &AmenzbConfig,
    request: &SubtitlePluginSearchRequest,
) -> Result<Vec<SubtitlePluginCandidate>, AmenzbError> {
    if request.media_kind != SubtitleQueryMediaKind::Episode {
        return Ok(vec![]);
    }

    let releases = run_search_ladder(search_rungs(config, request), |rung| {
        execute_rung_search(config, rung)
    })
    .await?;

    let requested_languages = requested_languages(&request.languages);
    let behavior = config.http_behavior();
    let mut results = Vec::new();
    let mut detail_fetches = 0usize;

    for release in releases {
        if detail_fetches >= config.max_detail_fetches || results.len() >= config.max_results {
            break;
        }
        if !release_matches_requested_languages(&release, &requested_languages) {
            continue;
        }
        let Some(release_id) = release_id(&release) else {
            continue;
        };
        detail_fetches += 1;
        let url = format!("{}/release/{release_id}", config.site_url());
        // A throttle or deferral part-way through the detail pages keeps the
        // candidates already found; with none found yet it is the answer.
        let page = match http_get_follow(&url, "text/html, */*", &behavior).await {
            Ok(page) => page,
            Err(AmenzbError::RateLimited(_)) => return Ok(results),
            Err(AmenzbError::Plugin(error)) if carries_pacing(&error) && !results.is_empty() => {
                return Ok(results);
            }
            Err(error) => return Err(error),
        };
        if page.status >= 400 {
            if page.status == 429 {
                if !results.is_empty() {
                    return Ok(results);
                }
                return Err(upstream_rate_limited(retry_after_seconds(&page)));
            }
            continue;
        }
        for link in parse_subtitle_links(&page.body, config.site_url()) {
            if !requested_language_matches(&requested_languages, &link.language) {
                continue;
            }
            results.push(candidate_for_link(request, &release, link)?);
            if results.len() >= config.max_results {
                break;
            }
        }
    }

    Ok(results)
}

/// Which upstream filter one search rung leans on.
///
/// ameNZB files each release under one of a title's AniDB entries, and not
/// consistently: a single season's episodes can be spread across two AniDB ids,
/// so an `anime_id` search misses whatever landed on the sibling entry. Its
/// `season`/`ep` filters, though, read the release's own TVDB-style numbering,
/// which is why a TVDB series id finds every episode in one place and leads the
/// ladder. The AniDB id is the fallback for titles without a TVDB id, and the
/// title query catches whatever neither id reaches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SearchRung {
    Tvdb,
    Anidb,
    Title,
}

/// One planned upstream search: the engine request plus the ameNZB-specific
/// query parameters that ride along with it.
#[derive(Debug, Clone)]
struct RungSearch {
    rung: SearchRung,
    request: SearchRequest,
    additional_params: String,
}

/// Plan the rungs this request can use, in the order they are tried.
///
/// The id rungs never carry a title query: ameNZB ANDs its filters, so a noisy
/// parsed title would only narrow an exact id match. For the same reason the
/// TVDB and AniDB ids are never combined in one request.
fn search_rungs(config: &AmenzbConfig, request: &SubtitlePluginSearchRequest) -> Vec<RungSearch> {
    let mut rungs = Vec::new();
    if let Some(tvdb_id) = external_tvdb_id(request) {
        let mut search_request = base_search_request(config, request, String::new());
        // The engine's TV shape turns these into `t=tvsearch&tvdbid=…&season=…&ep=…`.
        // Without the anime facet it keeps the season alongside the episode,
        // which ameNZB needs because both filters read the release's own
        // numbering.
        search_request.ids = HashMap::from([("tvdb_id".to_string(), tvdb_id)]);
        search_request.facet = Some("series".to_string());
        search_request.category = Some("series".to_string());
        search_request.episode = requested_episode(request);
        search_request.absolute_episode = None;
        rungs.push(RungSearch {
            rung: SearchRung::Tvdb,
            request: search_request,
            additional_params: provider_params(config, request, SearchRung::Tvdb),
        });
    }
    if external_anidb_id(request).is_some() {
        rungs.push(RungSearch {
            rung: SearchRung::Anidb,
            request: base_search_request(config, request, String::new()),
            additional_params: provider_params(config, request, SearchRung::Anidb),
        });
    }
    // An info hash names one release exactly, so the title query stays off
    // whenever one is present; it would only narrow that match.
    let query = if external_info_hash(request).is_some() {
        String::new()
    } else {
        search_query(request)
    };
    rungs.push(RungSearch {
        rung: SearchRung::Title,
        request: base_search_request(config, request, query),
        additional_params: provider_params(config, request, SearchRung::Title),
    });
    rungs
}

fn base_search_request(
    config: &AmenzbConfig,
    request: &SubtitlePluginSearchRequest,
    query: String,
) -> SearchRequest {
    let categories = config
        .category
        .as_ref()
        .map(|category| vec![category.clone()])
        .unwrap_or_default();
    SearchRequest {
        query,
        ids: HashMap::new(),
        facet: Some("anime".to_string()),
        category: Some("anime".to_string()),
        categories,
        limit: config.max_results,
        season: request.season.and_then(i32_to_u32),
        episode: request.episode.and_then(i32_to_u32),
        absolute_episode: request.absolute_episode.and_then(i32_to_u32),
        tagged_aliases: vec![],
        context: None,
        rss_catch_up: None,
        page_cursor: None,
        ..Default::default()
    }
}

/// Walk the rungs in order and return the first non-empty release list.
///
/// An empty rung moves on to the next; any error, a rate limit included, ends
/// the search, exactly as a failed single query did.
async fn run_search_ladder<F, Fut>(
    rungs: Vec<RungSearch>,
    mut execute: F,
) -> Result<Vec<SearchResult>, AmenzbError>
where
    F: FnMut(RungSearch) -> Fut,
    Fut: Future<Output = Result<Vec<SearchResult>, AmenzbError>>,
{
    for rung in rungs {
        let releases = execute(rung).await?;
        if !releases.is_empty() {
            return Ok(releases);
        }
    }
    Ok(Vec::new())
}

async fn execute_rung_search(
    config: &AmenzbConfig,
    rung: RungSearch,
) -> Result<Vec<SearchResult>, AmenzbError> {
    let newznab_config = config.newznab_config(&rung.additional_params);
    let response = match rung.rung {
        // The only rung that needs a `t=tvsearch` id lookup, which the full
        // engine plans (against the cached caps) and the raw search cannot.
        SearchRung::Tvdb => {
            execute_full_search(&newznab_config, &rung.request, amenzb_metadata_extractor).await
        }
        SearchRung::Anidb | SearchRung::Title => {
            execute_raw_search(&newznab_config, &rung.request, amenzb_metadata_extractor).await
        }
    }
    .map_err(AmenzbError::from_search_error)?;
    Ok(response.results)
}

async fn subtitle_download_impl(
    config: &AmenzbConfig,
    reference: &AmenzbDownloadRef,
) -> Result<SubtitlePluginDownloadResponse, AmenzbError> {
    validate_download_url(config, &reference.url)?;
    let response: HttpResponse<HeldPayload> = http_get_follow_checked(
        &reference.url,
        "application/octet-stream, text/plain, */*",
        &config.http_behavior(),
        |url| validate_download_url(config, url),
    )
    .await?;
    if response.status == 429 {
        return Err(AmenzbError::RateLimited(retry_after_seconds(&response)));
    }
    if response.status >= 400 {
        return Err(download_status_error(response.status));
    }
    if response.body.len() > MAX_SUBTITLE_BYTES as u64 {
        return Err(AmenzbError::Plugin(
            pdk_error(
                PluginErrorCode::Permanent,
                "the ameNZB subtitle is larger than the size limit",
            )
            .debug(format_args!(
                "ameNZB subtitle is {} bytes",
                response.body.len()
            ))
            .build(),
        ));
    }
    let filename = content_disposition_filename(&response)
        .or_else(|| Some(reference.filename.clone()))
        .filter(|filename| !filename.trim().is_empty());
    let format = {
        let bytes = response
            .body
            .read_all(MAX_SUBTITLE_BYTES)
            .map_err(typed_error)?;
        resolve_download_format(
            filename.as_deref(),
            &String::from_utf8_lossy(&bytes),
            &reference.format,
        )
    };
    let content_type = header_value(&response, "content-type")
        .or_else(|| Some("application/octet-stream".to_string()));

    Ok(SubtitlePluginDownloadResponse {
        content_base64: String::new(),
        held_content: Some(response.body.into_reply()),
        format,
        filename,
        content_type,
    })
}

fn provider_params(
    config: &AmenzbConfig,
    request: &SubtitlePluginSearchRequest,
    rung: SearchRung,
) -> String {
    let mut pairs = Vec::new();
    if config.healthy_only {
        pairs.push(("healthy".to_string(), "1".to_string()));
    }
    if let Some(info_hash) = external_info_hash(request) {
        pairs.push(("info_hash".to_string(), info_hash.to_ascii_lowercase()));
    }
    // The TVDB rung's id, season and episode travel as engine parameters. The
    // AniDB and title rungs go through the raw search, which sends neither, so
    // they spell the episode filter here; the AniDB rung adds `anime_id`, which
    // the engine has no parameter for.
    let spells_episode_filter = match rung {
        SearchRung::Tvdb => false,
        SearchRung::Anidb => match external_anidb_id(request) {
            Some(anidb_id) => {
                pairs.push(("anime_id".to_string(), anidb_id));
                true
            }
            None => false,
        },
        SearchRung::Title => true,
    };
    if spells_episode_filter {
        if let Some(season) = request.season.and_then(i32_to_u32) {
            pairs.push(("season".to_string(), season.to_string()));
        }
        if let Some(episode) = requested_episode(request) {
            pairs.push(("ep".to_string(), episode.to_string()));
        }
    }
    if let Some(language) = single_requested_language(&request.languages) {
        pairs.push((
            "sub_lang".to_string(),
            amenzb_language(&language).to_string(),
        ));
    }
    if let Some(source) = request
        .source
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        pairs.push(("source".to_string(), source.to_string()));
    }
    if let Some(resolution) = request
        .resolution
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        pairs.push(("resolution".to_string(), resolution.to_string()));
    }
    if let Some(group) = request
        .release_group
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        pairs.push(("release_group".to_string(), group.to_string()));
    }
    encode_query_pairs(pairs)
}

fn amenzb_metadata_extractor(
    pairs: &[(String, String)],
    _profile: Option<&newznab_common::PluginNewznabProfile>,
) -> newznab_common::ExtractedMetadata {
    let mut languages = Vec::new();
    let mut grabs = None;
    let mut extra = HashMap::new();
    for (name, value) in pairs {
        let normalized = normalize_attr_name(name);
        match normalized.as_str() {
            "language" | "audio" | "audiolang" => languages.extend(split_metadata_list(value)),
            "subs" | "subtitles" | "sublang" => {
                let values = split_metadata_list(value);
                if !values.is_empty() {
                    extra.insert("subtitle_languages".to_string(), json!(values));
                }
            }
            "grabs" => grabs = value.trim().replace(',', "").parse::<i64>().ok(),
            "guid" | "season" | "episode" | "source" | "resolution" | "releasegroup"
                if !value.trim().is_empty() =>
            {
                extra.insert(normalized, json!(value.trim()));
            }
            _ => {}
        }
    }
    (languages, grabs, extra)
}

#[derive(Debug, Clone)]
struct SubtitleLink {
    url: String,
    subtitle_id: String,
    release_id: String,
    language: String,
    label: String,
    row_format: String,
    size_label: Option<String>,
    default_track: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AmenzbDownloadRef {
    url: String,
    release_id: String,
    subtitle_id: String,
    filename: String,
    language: String,
    format: String,
    label: String,
}

fn parse_subtitle_links(html: &str, site_url: &str) -> Vec<SubtitleLink> {
    let Some(section_start) = html.find("id=\"subtitlesBody\"") else {
        return vec![];
    };
    let section = &html[section_start..];
    let section_end = section
        .find("</table>")
        .map(|offset| offset + "</table>".len())
        .unwrap_or(section.len());
    let table = &section[..section_end];
    let mut links = Vec::new();
    let mut cursor = 0;
    while let Some(row_offset) = table[cursor..].find("<tr") {
        let row_start = cursor + row_offset;
        let Some(row_end_offset) = table[row_start..].find("</tr>") else {
            break;
        };
        let row_end = row_start + row_end_offset + "</tr>".len();
        let row = &table[row_start..row_end];
        if let Some(link) = parse_subtitle_row(row, site_url) {
            links.push(link);
        }
        cursor = row_end;
    }
    links
}

fn parse_subtitle_row(row: &str, site_url: &str) -> Option<SubtitleLink> {
    let href = attr_value(row, "href")?;
    if !href.contains("/subtitles/") {
        return None;
    }
    let cells = table_cells(row);
    if cells.len() < 4 {
        return None;
    }
    let language = text_content(&cells[0]);
    let label = text_content(&cells[1]);
    let row_format = text_content(&cells[2]).to_ascii_lowercase();
    let size_label = Some(text_content(&cells[3])).filter(|value| !value.is_empty());
    let (release_id, subtitle_id) = subtitle_path_ids(&href)?;
    Some(SubtitleLink {
        url: absolutize_url(site_url, &href),
        subtitle_id,
        release_id,
        language: language_to_scryer(&language).to_string(),
        label,
        row_format,
        size_label,
        default_track: row.contains("Default"),
    })
}

fn candidate_for_link(
    request: &SubtitlePluginSearchRequest,
    release: &SearchResult,
    link: SubtitleLink,
) -> Result<SubtitlePluginCandidate, AmenzbError> {
    let format = normalized_row_format(&link)
        .or_else(|| format_from_label(&link.label))
        .unwrap_or_else(|| "txt".to_string());
    let filename = format!("amenzb-{}-{}.{}", link.release_id, link.subtitle_id, format);
    let provider_file_id = scryer_plugin_pdk::json::to_string(&AmenzbDownloadRef {
        url: link.url.clone(),
        release_id: link.release_id.clone(),
        subtitle_id: link.subtitle_id.clone(),
        filename,
        language: link.language.clone(),
        format: format.clone(),
        label: link.label.clone(),
    })
    .map_err(|error| {
        AmenzbError::Message(format!("failed to encode ameNZB subtitle ref: {error}"))
    })?;

    let mut match_hints = release_match_hints(request, release);
    match_hints.push(SubtitleMatchHint {
        kind: SubtitleMatchHintKind::Language,
        value: Some(link.language.clone()),
    });
    let track_label = if link.default_track {
        format!("{} (default)", link.label)
    } else {
        link.label.clone()
    };
    let release_info = if let Some(size) = link.size_label.as_deref() {
        Some(format!("{} / {track_label} / {size}", release.title))
    } else {
        Some(format!("{} / {track_label}", release.title))
    };

    Ok(SubtitlePluginCandidate {
        provider_file_id,
        language: link.language,
        release_info,
        hearing_impaired: false,
        forced: false,
        ai_translated: false,
        machine_translated: false,
        uploader: release
            .provider_extra
            .get("releasegroup")
            .and_then(|value| value.as_str())
            .map(ToString::to_string),
        download_count: release.grabs,
        match_hints,
    })
}

fn search_query(request: &SubtitlePluginSearchRequest) -> String {
    request
        .title_candidates
        .iter()
        .chain(request.title_aliases.iter())
        .find(|candidate| !candidate.trim().is_empty())
        .map(|candidate| candidate.trim().to_string())
        .unwrap_or_else(|| request.title.trim().to_string())
}

fn release_id(release: &SearchResult) -> Option<String> {
    release
        .provider_extra
        .get("guid")
        .and_then(|value| value.as_str())
        .map(ToString::to_string)
        .or_else(|| {
            release
                .guid
                .as_deref()
                .and_then(|guid| guid.rsplit('/').next())
                .map(ToString::to_string)
        })
        .filter(|value| !value.is_empty() && value.chars().all(|ch| ch.is_ascii_digit()))
}

fn release_matches_requested_languages(release: &SearchResult, requested: &[String]) -> bool {
    if requested.is_empty() {
        return true;
    }
    let subtitles = release
        .provider_extra
        .get("subtitle_languages")
        .and_then(|value| value.as_array())
        .into_iter()
        .flatten()
        .filter_map(|value| value.as_str())
        .map(language_to_scryer)
        .collect::<Vec<_>>();
    subtitles.is_empty()
        || subtitles
            .iter()
            .any(|language| requested.iter().any(|req| language_matches(req, language)))
}

fn requested_language_matches(requested: &[String], language: &str) -> bool {
    requested.is_empty()
        || requested
            .iter()
            .any(|requested| language_matches(requested, language))
}

fn language_matches(requested: &str, actual: &str) -> bool {
    let requested = language_to_scryer(requested);
    let actual = language_to_scryer(actual);
    requested == actual || actual == "und"
}

fn requested_languages(languages: &[String]) -> Vec<String> {
    languages
        .iter()
        .map(|language| language_to_scryer(language).to_string())
        .collect()
}

/// Match hints backed by the release's own numbering.
///
/// ameNZB tags every item with `season` and `episode` attributes, and the host
/// reads a `SeasonEpisode` hint as a full season-and-episode match. A search
/// rung can still return other episodes (the title rung in particular), so an
/// episode hint is only claimed when the release's attributes say so; a
/// release without them gets none.
fn release_match_hints(
    request: &SubtitlePluginSearchRequest,
    release: &SearchResult,
) -> Vec<SubtitleMatchHint> {
    let mut hints = vec![SubtitleMatchHint {
        kind: SubtitleMatchHintKind::ExternalId,
        value: external_anidb_id(request).map(|value| format!("anidb:{value}")),
    }];
    let release_season = release_number_attr(release, "season");
    let release_episode = release_number_attr(release, "episode");
    let requested_season = request.season.and_then(i32_to_u32);

    if let (Some(season), Some(episode)) = (release_season, release_episode)
        && requested_season == Some(season)
        && request.episode.and_then(i32_to_u32) == Some(episode)
    {
        hints.push(SubtitleMatchHint {
            kind: SubtitleMatchHintKind::SeasonEpisode,
            value: Some(format!("S{season:02}E{episode:02}")),
        });
    }

    let season_agrees = match (release_season, requested_season) {
        (Some(release), Some(requested)) => release == requested,
        _ => true,
    };
    if let (Some(episode), Some(absolute)) = (
        release_episode,
        request.absolute_episode.and_then(i32_to_u32),
    ) && episode == absolute
        && season_agrees
    {
        hints.push(SubtitleMatchHint {
            kind: SubtitleMatchHintKind::AbsoluteEpisode,
            value: Some(absolute.to_string()),
        });
    }
    hints
}

/// A numeric newznab attribute the metadata extractor kept, read leniently so
/// `1`, `01` and `S01`/`E01` spellings all parse.
fn release_number_attr(release: &SearchResult, key: &str) -> Option<u32> {
    let raw = release.provider_extra.get(key)?.as_str()?.trim();
    raw.trim_start_matches(|ch: char| ch.is_ascii_alphabetic())
        .parse::<u32>()
        .ok()
}

#[derive(Debug, Clone)]
struct HttpResponse<B = String> {
    status: u16,
    headers: HashMap<String, String>,
    body: B,
}

/// Where a response's body goes.
trait ResponseBody: Sized {
    /// One upstream attempt.
    async fn fetch(
        url: &str,
        headers: BTreeMap<String, String>,
    ) -> Result<HttpResponse<Self>, AmenzbError>;
}

/// Text, in the plugin's memory.
///
/// Through the typed `scryer:runtime/host` door, the same one the shared
/// newznab engine uses for its own requests, so a search and the detail fetches
/// that follow it are subject to one egress policy and one set of host-side
/// limits rather than two.
impl ResponseBody for String {
    async fn fetch(
        url: &str,
        mut headers: BTreeMap<String, String>,
    ) -> Result<HttpResponse, AmenzbError> {
        headers.insert("Accept-Encoding".to_string(), "gzip".to_string());
        let response = runtime::http_fields(PluginHttpRequest {
            url: url.to_string(),
            method: Some("GET".to_string()),
            headers,
            body: Vec::new(),
        })
        .await
        .map_err(typed_error)?;
        Ok(HttpResponse {
            status: response.status,
            headers: first_values(&response.headers),
            body: String::from_utf8_lossy(&response.body).to_string(),
        })
    }
}

/// A file, left on the host.
impl ResponseBody for HeldPayload {
    async fn fetch(
        url: &str,
        headers: BTreeMap<String, String>,
    ) -> Result<HttpResponse<Self>, AmenzbError> {
        let request = headers.into_iter().fold(
            HttpRequest::new(url).with_method("GET"),
            |request, (name, value)| request.with_header(name, value),
        );
        let response = held::http(&request, HeldBody::new(), None)
            .await
            .map_err(typed_error)?;
        Ok(HttpResponse {
            status: response.status,
            headers: first_values(&response.headers),
            body: response.body,
        })
    }
}

fn typed_error(error: impl Into<Error>) -> AmenzbError {
    AmenzbError::Plugin(plugin_error_from(&error.into()))
}

/// First value wins per field, which is what the previous map-shaped
/// response gave: `location` and `retry-after` are single-valued in practice,
/// and taking the first keeps a repeated field from silently changing which
/// redirect this follows.
fn first_values(fields: &[(String, String)]) -> HashMap<String, String> {
    let mut headers = HashMap::new();
    for (name, value) in fields {
        headers
            .entry(name.to_ascii_lowercase())
            .or_insert_with(|| value.clone());
    }
    headers
}

async fn http_get_follow(
    url: &str,
    accept: &str,
    behavior: &NewznabHttpBehavior,
) -> Result<HttpResponse, AmenzbError> {
    http_get_follow_checked(url, accept, behavior, |_| Ok(())).await
}

async fn http_get_follow_checked<F, B>(
    url: &str,
    accept: &str,
    behavior: &NewznabHttpBehavior,
    mut validate_url: F,
) -> Result<HttpResponse<B>, AmenzbError>
where
    F: FnMut(&str) -> Result<(), AmenzbError>,
    B: ResponseBody,
{
    let mut current = url.to_string();
    validate_url(&current)?;
    for _ in 0..=MAX_REDIRECTS {
        let response = http_get_with_retry(&current, accept, behavior).await?;
        if !matches!(response.status, 300..=399) {
            return Ok(response);
        }
        let Some(location) = header_value(&response, "location") else {
            return Ok(response);
        };
        current = resolve_location(&current, &location)?;
        validate_url(&current)?;
        // A courtesy pause between hops. It yields the invocation now instead
        // of blocking the component's thread, which is the difference between
        // a redirect chain that shares the host's executor and one that pins
        // it.
        runtime::sleep(100).await;
    }
    Err(AmenzbError::Message(
        "ameNZB request exceeded redirect limit".to_string(),
    ))
}

async fn http_get_with_retry<B: ResponseBody>(
    url: &str,
    accept: &str,
    behavior: &NewznabHttpBehavior,
) -> Result<HttpResponse<B>, AmenzbError> {
    let mut total_wait = Duration::ZERO;
    let mut attempt = 1usize;
    loop {
        if !behavior.pre_request_delay.is_zero() {
            runtime::sleep(duration_ms(behavior.pre_request_delay)).await;
        }
        record_http_hit_budget_use(behavior)?;
        let response = http_get_once(url, accept, behavior).await?;
        if response.status == 429 || matches!(response.status, 500 | 502 | 503 | 504) {
            let delay = retry_after_seconds(&response)
                .map(Duration::from_secs)
                .or_else(|| (response.status == 429).then_some(behavior.retry_default_delay))
                .unwrap_or(Duration::ZERO)
                .min(behavior.retry_max_delay);
            if !delay.is_zero()
                && attempt < behavior.retry_max_attempts.max(1)
                && total_wait + delay <= behavior.retry_total_budget
            {
                // The host ends the invocation at its deadline, so a wait that
                // cannot finish before it is not taken: the call ends with the
                // PDK's typed deferral and its delay instead of a timeout.
                if let Err(wait) = runtime::sleep_until_deadline(duration_ms(delay)).await {
                    return Err(AmenzbError::from_search_error(
                        runtime::deadline_deferred_error(wait),
                    ));
                }
                total_wait += delay;
                attempt += 1;
                continue;
            }
        }
        return Ok(response);
    }
}

async fn http_get_once<B: ResponseBody>(
    url: &str,
    accept: &str,
    behavior: &NewznabHttpBehavior,
) -> Result<HttpResponse<B>, AmenzbError> {
    let headers = BTreeMap::from([
        ("Accept".to_string(), accept.to_string()),
        ("Accept-Language".to_string(), "en-US,en;q=0.9".to_string()),
        ("Cache-Control".to_string(), "no-cache".to_string()),
        ("Pragma".to_string(), "no-cache".to_string()),
        ("User-Agent".to_string(), behavior.user_agent.clone()),
    ]);
    B::fetch(url, headers).await
}

/// Saturating milliseconds, for handing a `Duration` to the host's sleep.
fn duration_ms(duration: Duration) -> u64 {
    duration.as_millis().try_into().unwrap_or(u64::MAX)
}

fn validate_download_url(config: &AmenzbConfig, url: &str) -> Result<(), AmenzbError> {
    let parsed = Url::parse(url)
        .map_err(|error| AmenzbError::Message(format!("invalid ameNZB subtitle URL: {error}")))?;
    let base = Url::parse(config.site_url()).map_err(|error| {
        AmenzbError::Plugin(
            pdk_error(
                PluginErrorCode::InvalidConfig,
                "base_url is not a valid ameNZB address",
            )
            .debug(error)
            .build(),
        )
    })?;
    if parsed.scheme() != base.scheme() || parsed.host_str() != base.host_str() {
        return Err(AmenzbError::Message(
            "invalid ameNZB subtitle download host".to_string(),
        ));
    }
    let segments = parsed
        .path_segments()
        .map(|segments| segments.collect::<Vec<_>>());
    let valid_path = matches!(
        segments.as_deref(),
        Some(["release", release_id, "subtitles", subtitle_id])
            if release_id.chars().all(|ch| ch.is_ascii_digit())
                && subtitle_id.chars().all(|ch| ch.is_ascii_digit())
    );
    if !valid_path {
        return Err(AmenzbError::Message(
            "invalid ameNZB subtitle download path".to_string(),
        ));
    }
    Ok(())
}

fn retry_after_seconds<B>(response: &HttpResponse<B>) -> Option<u64> {
    header_value(response, "retry-after").and_then(|value| value.parse::<u64>().ok())
}

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize)]
struct StoredHitBudget {
    hour_bucket: u64,
    hourly_count: u32,
    day_bucket: u64,
    daily_count: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct HitBudgetSnapshot {
    hourly_count: u32,
    hourly_limit: u32,
    daily_count: u32,
    daily_limit: u32,
}

impl HitBudgetSnapshot {
    fn exhausted(self) -> bool {
        self.hourly_count >= self.hourly_limit || self.daily_count >= self.daily_limit
    }
}

fn record_http_hit_budget_use(behavior: &NewznabHttpBehavior) -> Result<(), AmenzbError> {
    let Some(budget) = &behavior.hit_budget else {
        return Ok(());
    };
    let state = load_hit_budget_state(budget)?;
    let (state, _) = advance_hit_budget_state(budget, state, current_epoch_seconds())?;
    save_hit_budget_state(budget, &state)
}

fn advance_hit_budget_state(
    budget: &NewznabHitBudget,
    mut state: StoredHitBudget,
    now_seconds: u64,
) -> Result<(StoredHitBudget, HitBudgetSnapshot), AmenzbError> {
    let hour_bucket = now_seconds / 3_600;
    let day_bucket = now_seconds / 86_400;
    if state.hour_bucket != hour_bucket {
        state.hour_bucket = hour_bucket;
        state.hourly_count = 0;
    }
    if state.day_bucket != day_bucket {
        state.day_bucket = day_bucket;
        state.daily_count = 0;
    }

    let snapshot = HitBudgetSnapshot {
        hourly_count: state.hourly_count,
        hourly_limit: budget.hourly_limit,
        daily_count: state.daily_count,
        daily_limit: budget.daily_limit,
    };
    if snapshot.exhausted() {
        return Err(AmenzbError::RateLimited(None));
    }

    state.hourly_count = state.hourly_count.saturating_add(1);
    state.daily_count = state.daily_count.saturating_add(1);
    Ok((
        state,
        HitBudgetSnapshot {
            hourly_count: state.hourly_count,
            hourly_limit: budget.hourly_limit,
            daily_count: state.daily_count,
            daily_limit: budget.daily_limit,
        },
    ))
}

fn load_hit_budget_state(budget: &NewznabHitBudget) -> Result<StoredHitBudget, AmenzbError> {
    let Some(raw) = var::get::<String>(&budget.var_key).map_err(|error| {
        AmenzbError::Message(format!("failed to read ameNZB hit budget: {error}"))
    })?
    else {
        return Ok(StoredHitBudget::default());
    };
    scryer_plugin_pdk::json::from_str(&raw).map_err(|error| {
        AmenzbError::Message(format!("failed to parse ameNZB hit budget: {error}"))
    })
}

fn save_hit_budget_state(
    budget: &NewznabHitBudget,
    state: &StoredHitBudget,
) -> Result<(), AmenzbError> {
    let rendered = scryer_plugin_pdk::json::to_string(state).map_err(|error| {
        AmenzbError::Message(format!("failed to encode ameNZB hit budget: {error}"))
    })?;
    var::set(&budget.var_key, rendered).map_err(|error| {
        AmenzbError::Message(format!("failed to store ameNZB hit budget: {error}"))
    })
}

fn current_epoch_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs()
}

fn header_value<B>(response: &HttpResponse<B>, key: &str) -> Option<String> {
    response.headers.get(&key.to_ascii_lowercase()).cloned()
}

fn content_disposition_filename<B>(response: &HttpResponse<B>) -> Option<String> {
    let header = header_value(response, "content-disposition")?;
    for part in header.split(';').map(str::trim) {
        if let Some(value) = part.strip_prefix("filename*=") {
            return Some(decode_rfc5987_filename(value));
        }
        if let Some(value) = part.strip_prefix("filename=") {
            return Some(value.trim_matches('"').to_string());
        }
    }
    None
}

fn decode_rfc5987_filename(value: &str) -> String {
    let value = value.trim_matches('"');
    if let Some((_, encoded)) = value.split_once("''") {
        percent_decode(encoded)
    } else {
        percent_decode(value)
    }
}

fn resolve_location(current: &str, location: &str) -> Result<String, AmenzbError> {
    Url::parse(current)
        .and_then(|base| base.join(location))
        .map(|url| url.to_string())
        .map_err(|error| AmenzbError::Message(format!("invalid ameNZB redirect: {error}")))
}

fn subtitle_path_ids(href: &str) -> Option<(String, String)> {
    let segments = href
        .split('?')
        .next()
        .unwrap_or(href)
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>();
    match segments.as_slice() {
        ["release", release_id, "subtitles", subtitle_id]
            if release_id.chars().all(|ch| ch.is_ascii_digit())
                && subtitle_id.chars().all(|ch| ch.is_ascii_digit()) =>
        {
            Some((release_id.to_string(), subtitle_id.to_string()))
        }
        _ => None,
    }
}

fn absolutize_url(site_url: &str, href: &str) -> String {
    if href.starts_with("http://") || href.starts_with("https://") {
        href.to_string()
    } else {
        format!("{}{}", site_url.trim_end_matches('/'), href)
    }
}

fn table_cells(row: &str) -> Vec<String> {
    let mut cells = Vec::new();
    let mut cursor = 0;
    while let Some(td_offset) = row[cursor..].find("<td") {
        let tag_start = cursor + td_offset;
        let Some(content_start_offset) = row[tag_start..].find('>') else {
            break;
        };
        let content_start = tag_start + content_start_offset + 1;
        let Some(content_end_offset) = row[content_start..].find("</td>") else {
            break;
        };
        let content_end = content_start + content_end_offset;
        cells.push(row[content_start..content_end].to_string());
        cursor = content_end + "</td>".len();
    }
    cells
}

fn attr_value(html: &str, attr: &str) -> Option<String> {
    let needle = format!("{attr}=\"");
    let start = html.find(&needle)? + needle.len();
    let end = html[start..].find('"')? + start;
    Some(html_unescape(&html[start..end]))
}

fn text_content(html: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    for ch in html.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => {
                in_tag = false;
                out.push(' ');
            }
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    html_unescape(&out)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn html_unescape(value: &str) -> String {
    value
        .replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#34;", "\"")
        .replace("&#39;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&nbsp;", " ")
}

fn normalized_row_format(link: &SubtitleLink) -> Option<String> {
    match link.row_format.trim().to_ascii_lowercase().as_str() {
        "ass" | "ssa" | "srt" | "vtt" => Some(link.row_format.trim().to_ascii_lowercase()),
        _ => None,
    }
}

fn format_from_label(label: &str) -> Option<String> {
    let lowered = label.to_ascii_lowercase();
    ["ass", "ssa", "srt", "vtt"]
        .into_iter()
        .find(|format| lowered.contains(format))
        .map(ToString::to_string)
}

fn format_from_filename(filename: &str) -> Option<String> {
    let lowered = filename.to_ascii_lowercase();
    ["ass", "ssa", "srt", "vtt", "txt"]
        .into_iter()
        .find(|format| lowered.ends_with(&format!(".{format}")))
        .map(|format| {
            if format == "txt" {
                "txt".to_string()
            } else {
                format.to_string()
            }
        })
}

fn resolve_download_format(filename: Option<&str>, body: &str, fallback: &str) -> String {
    sniff_subtitle_format(body)
        .or_else(|| filename.and_then(format_from_filename))
        .unwrap_or_else(|| fallback.to_string())
}

fn sniff_subtitle_format(body: &str) -> Option<String> {
    let trimmed = body.trim_start_matches('\u{feff}').trim_start();
    if trimmed.starts_with("WEBVTT") {
        Some("vtt".to_string())
    } else if trimmed.contains("[Script Info]") || trimmed.contains("[V4+ Styles]") {
        Some("ass".to_string())
    } else if trimmed.lines().take(5).any(|line| line.contains("-->")) {
        Some("srt".to_string())
    } else {
        None
    }
}

fn encode_query_pairs(pairs: Vec<(String, String)>) -> String {
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    for (key, value) in pairs {
        serializer.append_pair(&key, &value);
    }
    let encoded = serializer.finish();
    if encoded.is_empty() {
        String::new()
    } else {
        format!("&{encoded}")
    }
}

fn split_metadata_list(value: &str) -> Vec<String> {
    value
        .split([',', '/', '|'])
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
        .collect()
}

fn normalize_attr_name(value: &str) -> String {
    value
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .collect::<String>()
        .to_ascii_lowercase()
}

fn language_to_scryer(language: &str) -> &str {
    normalize_language(language)
}

fn amenzb_language(language: &str) -> &str {
    match language_to_scryer(language) {
        "eng" => "en",
        "jpn" => "ja",
        "deu" => "de",
        "fra" => "fr",
        "spa" => "es",
        "zho" => "zh",
        other => other,
    }
}

fn normalize_language(language: &str) -> &str {
    match language.trim().to_ascii_lowercase().as_str() {
        "ar" | "ara" | "arabic" => "ara",
        "de" | "deu" | "ger" | "german" => "deu",
        "en" | "en-us" | "en-gb" | "eng" | "english" => "eng",
        "es" | "es-419" | "es-es" | "spa" | "spanish" => "spa",
        "fr" | "fra" | "fre" | "french" => "fra",
        "it" | "ita" | "italian" => "ita",
        "ja" | "jp" | "jpn" | "japanese" => "jpn",
        "pt" | "pt-br" | "por" | "portuguese" => "por",
        "ru" | "rus" | "russian" => "rus",
        "zh" | "zho" | "chi" | "zh-hans" | "zh-hant" | "chinese" => "zho",
        _ => language,
    }
}

fn external_id(request: &SubtitlePluginSearchRequest, key: &str) -> Option<String> {
    request
        .external_ids
        .get(key)
        .and_then(|values| values.first())
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn external_anidb_id(request: &SubtitlePluginSearchRequest) -> Option<String> {
    external_id(request, "anidb_id").or_else(|| external_id(request, "anidb"))
}

/// The series TVDB id. Scryer sends it first under `tvdb`, where an
/// episode-level id may follow it, so only the first value is read.
fn external_tvdb_id(request: &SubtitlePluginSearchRequest) -> Option<String> {
    external_id(request, "tvdb").or_else(|| external_id(request, "tvdb_id"))
}

/// The episode number ameNZB filters on. Its `ep` reads the release's own
/// TVDB-style episode attribute, so the season episode leads and the absolute
/// number stands in only when the request has no season episode.
fn requested_episode(request: &SubtitlePluginSearchRequest) -> Option<u32> {
    request
        .episode
        .and_then(i32_to_u32)
        .or_else(|| request.absolute_episode.and_then(i32_to_u32))
}

fn external_info_hash(request: &SubtitlePluginSearchRequest) -> Option<String> {
    external_id(request, "info_hash")
        .or_else(|| external_id(request, "info_hash_v1"))
        .or_else(|| external_id(request, "btih"))
        .map(|value| {
            value
                .trim()
                .trim_start_matches("urn:btih:")
                .to_ascii_lowercase()
        })
        .filter(|value| value.len() == 40 && value.chars().all(|ch| ch.is_ascii_hexdigit()))
}

fn single_requested_language(languages: &[String]) -> Option<String> {
    let mut languages = requested_languages(languages);
    languages.sort();
    languages.dedup();
    match languages.as_slice() {
        [language] => Some(language.clone()),
        _ => None,
    }
}

fn i32_to_u32(value: i32) -> Option<u32> {
    (value > 0).then_some(value as u32)
}

fn percent_decode(value: &str) -> String {
    url::form_urlencoded::parse(value.as_bytes())
        .map(|(key, value)| {
            if value.is_empty() {
                key.into_owned()
            } else {
                format!("{key}={value}")
            }
        })
        .collect::<Vec<_>>()
        .join("&")
}

fn field(
    key: &str,
    label: &str,
    field_type: ConfigFieldType,
    required: bool,
    default_value: Option<String>,
    help_text: Option<&str>,
) -> ConfigFieldDef {
    ConfigFieldDef {
        key: key.to_string(),
        label: label.to_string(),
        field_type,
        required,
        default_value,
        value_source: ConfigFieldValueSource::User,
        role: None,
        host_binding: None,
        options: vec![],
        help_text: help_text.map(str::to_string),
        ..Default::default()
    }
}

fn connection_field(
    key: &str,
    label: &str,
    required: bool,
    default_value: Option<&str>,
    help_text: Option<&str>,
) -> ConfigFieldDef {
    ConfigFieldDef {
        role: Some(ConfigFieldRole::ConnectionUrl),
        ..field(
            key,
            label,
            ConfigFieldType::String,
            required,
            default_value.map(str::to_string),
            help_text,
        )
    }
}

/// The public sentence for a failure this plugin describes only in its debug
/// detail (a malformed reference, redirect or stored state).
const REQUEST_FAILED: &str = "the ameNZB request could not be completed";

fn plugin_error(error: AmenzbError) -> PluginError {
    match error {
        AmenzbError::RateLimited(retry_after_seconds) => {
            let builder = pdk_error(PluginErrorCode::RateLimited, "ameNZB rate limit reached");
            match retry_after_seconds.and_then(|value| i64::try_from(value).ok()) {
                Some(seconds) => builder.retry_after_seconds(seconds),
                None => builder,
            }
            .build()
        }
        AmenzbError::Plugin(error) => error,
        AmenzbError::Message(message) => pdk_error(PluginErrorCode::Permanent, REQUEST_FAILED)
            .debug(message)
            .build(),
    }
}

/// A subtitle download the site answered with an error status.
fn download_status_error(status: u16) -> AmenzbError {
    let builder = match status {
        404 | 410 => pdk_error(
            codes::ITEM_NOT_FOUND,
            "the ameNZB subtitle no longer exists",
        ),
        500..=599 => pdk_error(
            PluginErrorCode::UpstreamUnavailable,
            "ameNZB answered with a server error",
        ),
        _ => pdk_error(
            PluginErrorCode::Permanent,
            "ameNZB refused the subtitle download",
        ),
    };
    AmenzbError::Plugin(
        builder
            .debug(format_args!(
                "ameNZB subtitle download returned HTTP {status}"
            ))
            .build(),
    )
}

#[derive(Debug, Clone)]
enum AmenzbError {
    RateLimited(Option<u64>),
    /// A failure already classified, by the shared newznab engine (a rejected
    /// API key, an exhausted quota) or by this plugin.
    Plugin(PluginError),
    /// A failure with no better classification; the text is debug detail.
    Message(String),
}

impl AmenzbError {
    fn from_search_error(error: Error) -> Self {
        // The shared engine classifies its own failures. A rate limit, a spent
        // local hit budget or a deadline is a pacing deferral with its delay
        // and details; a rejected API key, a disabled account, an exhausted
        // quota or an unreadable answer has its own code.
        if let Some(structured) = error.downcast_ref::<StructuredPluginError>() {
            let plugin_error = structured.plugin_error();
            // A bare rate limit with nothing to say about when to retry keeps
            // the "no candidates right now" answer.
            if plugin_error.code == PluginErrorCode::RateLimited && !carries_pacing(plugin_error) {
                return Self::RateLimited(None);
            }
            // The rest reaches the host with the engine's own code, sentence,
            // delay and details.
            return Self::Plugin(plugin_error.clone());
        }
        Self::Plugin(plugin_error_from(&error))
    }
}

impl std::fmt::Display for AmenzbError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RateLimited(_) => write!(formatter, "ameNZB rate limit reached"),
            Self::Plugin(error) => write!(formatter, "{}", error.public_message),
            Self::Message(message) => write!(formatter, "{message}"),
        }
    }
}

// Qualified rather than imported at the top: the `#[cfg(test)]` twin below
// replaces this whole function, so a top-level `use` would be unused in the
// test build. The former blanket PDK glob import hid that.
#[cfg(not(test))]
fn config_value(key: &str) -> Option<String> {
    scryer_plugin_pdk::config::get(key)
        .ok()
        .flatten()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

#[cfg(test)]
fn config_value(_key: &str) -> Option<String> {
    None
}

#[cfg(not(test))]
fn config_bool(key: &str, default: bool) -> bool {
    config_value(key)
        .and_then(|value| match value.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" => Some(true),
            "0" | "false" | "no" => Some(false),
            _ => None,
        })
        .unwrap_or(default)
}

#[cfg(test)]
fn config_bool(_key: &str, default: bool) -> bool {
    default
}

#[cfg(not(test))]
fn config_usize(key: &str, default: usize) -> usize {
    config_value(key)
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(default)
}

#[cfg(test)]
fn config_usize(_key: &str, default: usize) -> usize {
    default
}

#[cfg(not(test))]
fn config_u32(key: &str, default: u32) -> u32 {
    config_value(key)
        .and_then(|value| value.parse::<u32>().ok())
        .unwrap_or(default)
}

#[cfg(test)]
fn config_u32(_key: &str, default: u32) -> u32 {
    default
}

/// Plugin variables only exist inside a component; tests keep them in the
/// scripted host's state instead.
#[cfg(test)]
mod var {
    use scryer_plugin_pdk::runtime::{state_cas, state_get};

    pub(super) fn get<T: From<String>>(key: &str) -> Result<Option<T>, std::string::FromUtf8Error> {
        state_get(key)
            .map(|raw| String::from_utf8(raw).map(T::from))
            .transpose()
    }

    pub(super) fn set(key: &str, value: String) -> Result<(), &'static str> {
        state_cas(key, state_get(key), Some(value.into_bytes()))
            .then_some(())
            .ok_or("the stored value changed")
    }
}

#[cfg(test)]
mod wire_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn subtitle_request() -> SubtitlePluginSearchRequest {
        SubtitlePluginSearchRequest {
            media_kind: SubtitleQueryMediaKind::Episode,
            community_entry: None,
            facet: Some("anime".to_string()),
            file_hash: None,
            imdb_id: None,
            series_imdb_id: None,
            title: "Kinomi Master".to_string(),
            title_aliases: vec![],
            title_candidates: vec![],
            year: None,
            season: Some(1),
            episode: Some(12),
            absolute_episode: None,
            external_ids: BTreeMap::new(),
            languages: vec!["eng".to_string()],
            release_group: Some("SubsPlease".to_string()),
            source: Some("WEB-DL".to_string()),
            video_codec: None,
            audio_codec: None,
            resolution: Some("1080p".to_string()),
            hearing_impaired: None,
            include_ai_translated: false,
            include_machine_translated: false,
        }
    }

    fn amenzb_config() -> AmenzbConfig {
        AmenzbConfig {
            base_url: DEFAULT_BASE_URL.to_string(),
            api_key: "key".to_string(),
            api_path: DEFAULT_API_PATH.to_string(),
            max_results: DEFAULT_MAX_RESULTS,
            max_detail_fetches: DEFAULT_MAX_DETAIL_FETCHES,
            category: Some(DEFAULT_CATEGORY.to_string()),
            healthy_only: false,
        }
    }

    #[test]
    fn descriptor_is_catalog_subtitle_provider_with_required_api_key() {
        let descriptor = build_descriptor();
        let ProviderDescriptor::Subtitle(subtitle) = descriptor.provider else {
            panic!("expected subtitle descriptor");
        };
        assert_eq!(descriptor.id, PROVIDER_ID);
        assert_eq!(subtitle.provider_type, PROVIDER_TYPE);
        assert_eq!(subtitle.default_base_url.as_deref(), Some(DEFAULT_BASE_URL));
        assert!(!subtitle.capabilities.supports_hash_lookup);
        assert_eq!(
            subtitle.capabilities.supported_media_kinds,
            vec![SubtitleQueryMediaKind::Episode]
        );
        let api_key = subtitle
            .config_fields
            .iter()
            .find(|field| field.key == "api_key")
            .expect("api key field");
        assert!(api_key.required);
    }

    #[test]
    fn provider_params_map_explicit_hash_ids_language_and_filters() {
        let mut request = subtitle_request();
        request.file_hash = Some("1234567890abcdef".to_string());
        request
            .external_ids
            .insert("anidb_id".to_string(), vec!["14821".to_string()]);
        request.external_ids.insert(
            "btih".to_string(),
            vec!["A1B2C3D4E5F6789012345678901234567890ABCD".to_string()],
        );
        let mut config = amenzb_config();
        config.healthy_only = true;

        let params = provider_params(&config, &request, SearchRung::Anidb);

        assert!(params.contains("healthy=1"));
        assert!(params.contains("info_hash=a1b2c3d4e5f6789012345678901234567890abcd"));
        assert!(params.contains("anime_id=14821"));
        assert!(params.contains("season=1"));
        assert!(params.contains("ep=12"));
        assert!(params.contains("sub_lang=en"));
        assert!(params.contains("source=WEB-DL"));
        assert!(params.contains("resolution=1080p"));
        assert!(params.contains("release_group=SubsPlease"));
    }

    #[test]
    fn provider_params_do_not_map_media_file_hash_to_info_hash() {
        let mut request = subtitle_request();
        request.file_hash = Some("A1B2C3D4E5F6789012345678901234567890ABCD".to_string());

        let params = provider_params(&amenzb_config(), &request, SearchRung::Title);

        assert!(!params.contains("info_hash="));
    }

    fn param_pairs(params: &str) -> Vec<(String, String)> {
        url::form_urlencoded::parse(params.trim_start_matches('&').as_bytes())
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect()
    }

    fn has_param(params: &str, key: &str) -> bool {
        param_pairs(params).iter().any(|(name, _)| name == key)
    }

    fn param(params: &str, key: &str) -> Option<String> {
        param_pairs(params)
            .into_iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value)
    }

    fn release(title: &str) -> SearchResult {
        SearchResult {
            title: title.to_string(),
            ..SearchResult::default()
        }
    }

    /// Drive a future whose every await resolves immediately, which is all the
    /// ladder's test executors do.
    fn block_on<F: Future>(future: F) -> F::Output {
        let mut future = std::pin::pin!(future);
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        match future.as_mut().poll(&mut context) {
            std::task::Poll::Ready(output) => output,
            std::task::Poll::Pending => panic!("test executor never suspends"),
        }
    }

    /// Run the ladder against canned per-rung results, recording which rungs
    /// reached upstream.
    fn run_ladder(
        rungs: Vec<RungSearch>,
        results: &[(SearchRung, Vec<SearchResult>)],
    ) -> (Vec<SearchResult>, Vec<SearchRung>) {
        let mut calls = Vec::new();
        let releases = block_on(run_search_ladder(rungs, |rung| {
            calls.push(rung.rung);
            let releases = results
                .iter()
                .find(|(kind, _)| *kind == rung.rung)
                .map(|(_, releases)| releases.clone())
                .unwrap_or_default();
            std::future::ready(Ok(releases))
        }))
        .expect("ladder succeeds");
        (releases, calls)
    }

    fn request_with_both_ids() -> SubtitlePluginSearchRequest {
        let mut request = subtitle_request();
        request.title_candidates = vec!["Synthetic Harbor Tales".to_string()];
        request.external_ids.insert(
            "tvdb".to_string(),
            vec!["900001".to_string(), "900777".to_string()],
        );
        request
            .external_ids
            .insert("anidb".to_string(), vec!["14821".to_string()]);
        request
    }

    #[test]
    fn tvdb_rung_leads_with_series_id_season_and_episode_only() {
        let request = request_with_both_ids();

        let rungs = search_rungs(&amenzb_config(), &request);

        assert_eq!(
            rungs.iter().map(|rung| rung.rung).collect::<Vec<_>>(),
            vec![SearchRung::Tvdb, SearchRung::Anidb, SearchRung::Title]
        );
        let tvdb = &rungs[0];
        assert_eq!(
            tvdb.request.ids,
            HashMap::from([("tvdb_id".to_string(), "900001".to_string())])
        );
        assert!(tvdb.request.query.is_empty());
        assert_eq!(tvdb.request.season, Some(1));
        assert_eq!(tvdb.request.episode, Some(12));
        assert_eq!(tvdb.request.absolute_episode, None);
        assert_eq!(tvdb.request.categories, vec![DEFAULT_CATEGORY.to_string()]);
        assert!(!has_param(&tvdb.additional_params, "anime_id"));
        assert!(!has_param(&tvdb.additional_params, "q"));
        assert!(!has_param(&tvdb.additional_params, "season"));
        assert!(!has_param(&tvdb.additional_params, "ep"));
        assert_eq!(
            param(&tvdb.additional_params, "sub_lang").as_deref(),
            Some("en")
        );
        assert_eq!(
            param(&tvdb.additional_params, "release_group").as_deref(),
            Some("SubsPlease")
        );
    }

    #[test]
    fn id_rungs_prefer_season_episode_over_absolute_number() {
        let mut request = request_with_both_ids();
        request.season = Some(2);
        request.episode = Some(1);
        request.absolute_episode = Some(13);

        let rungs = search_rungs(&amenzb_config(), &request);

        assert_eq!(rungs[0].request.season, Some(2));
        assert_eq!(rungs[0].request.episode, Some(1));
        assert_eq!(
            param(&rungs[1].additional_params, "ep").as_deref(),
            Some("1")
        );
    }

    #[test]
    fn tvdb_rung_accepts_tvdb_id_key_and_sends_absolute_only_without_episode() {
        let mut request = subtitle_request();
        request
            .external_ids
            .insert("tvdb_id".to_string(), vec!["900002".to_string()]);
        request.episode = None;
        request.absolute_episode = Some(37);

        let rungs = search_rungs(&amenzb_config(), &request);

        assert_eq!(rungs[0].rung, SearchRung::Tvdb);
        assert_eq!(rungs[0].request.ids["tvdb_id"], "900002");
        assert_eq!(rungs[0].request.season, Some(1));
        assert_eq!(rungs[0].request.episode, Some(37));
    }

    #[test]
    fn anidb_rung_filters_by_anime_id_without_title_or_tvdb() {
        let request = request_with_both_ids();

        let rungs = search_rungs(&amenzb_config(), &request);
        let anidb = &rungs[1];

        assert_eq!(anidb.rung, SearchRung::Anidb);
        assert!(anidb.request.query.is_empty());
        assert!(anidb.request.ids.is_empty());
        assert_eq!(
            param(&anidb.additional_params, "anime_id").as_deref(),
            Some("14821")
        );
        assert_eq!(
            param(&anidb.additional_params, "season").as_deref(),
            Some("1")
        );
        assert_eq!(param(&anidb.additional_params, "ep").as_deref(), Some("12"));
        assert!(!has_param(&anidb.additional_params, "tvdbid"));
    }

    #[test]
    fn title_rung_keeps_title_query_when_ids_are_present() {
        let request = request_with_both_ids();

        let rungs = search_rungs(&amenzb_config(), &request);
        let title = &rungs[2];

        assert_eq!(title.rung, SearchRung::Title);
        assert_eq!(title.request.query, "Synthetic Harbor Tales");
        assert!(title.request.ids.is_empty());
        assert!(!has_param(&title.additional_params, "anime_id"));
        assert!(!has_param(&title.additional_params, "tvdbid"));
        assert_eq!(
            param(&title.additional_params, "season").as_deref(),
            Some("1")
        );
        assert_eq!(param(&title.additional_params, "ep").as_deref(), Some("12"));
    }

    #[test]
    fn title_rung_omits_episode_filter_without_numbering() {
        let mut request = subtitle_request();
        request.season = None;
        request.episode = None;

        let rungs = search_rungs(&amenzb_config(), &request);

        assert!(!has_param(&rungs[0].additional_params, "season"));
        assert!(!has_param(&rungs[0].additional_params, "ep"));
    }

    fn numbered_release(season: Option<&str>, episode: Option<&str>) -> SearchResult {
        let mut release = release("Synthetic Harbor Tales - numbered");
        if let Some(season) = season {
            release
                .provider_extra
                .insert("season".to_string(), json!(season));
        }
        if let Some(episode) = episode {
            release
                .provider_extra
                .insert("episode".to_string(), json!(episode));
        }
        release
    }

    fn hint_value(hints: &[SubtitleMatchHint], kind: SubtitleMatchHintKind) -> Option<String> {
        hints
            .iter()
            .find(|hint| hint.kind == kind)
            .map(|hint| hint.value.clone().unwrap_or_default())
    }

    #[test]
    fn release_with_matching_attrs_gets_season_episode_hint() {
        let request = subtitle_request();

        let hints = release_match_hints(&request, &numbered_release(Some("1"), Some("12")));

        assert_eq!(
            hint_value(&hints, SubtitleMatchHintKind::SeasonEpisode).as_deref(),
            Some("S01E12")
        );
        assert_eq!(
            hint_value(&hints, SubtitleMatchHintKind::AbsoluteEpisode),
            None
        );
    }

    #[test]
    fn release_with_other_episode_attr_gets_no_episode_hint() {
        let mut request = subtitle_request();
        request.absolute_episode = Some(12);

        let hints = release_match_hints(&request, &numbered_release(Some("1"), Some("3")));

        assert_eq!(
            hint_value(&hints, SubtitleMatchHintKind::SeasonEpisode),
            None
        );
        assert_eq!(
            hint_value(&hints, SubtitleMatchHintKind::AbsoluteEpisode),
            None
        );
    }

    #[test]
    fn release_without_numbering_attrs_gets_no_episode_hint() {
        let mut request = subtitle_request();
        request.absolute_episode = Some(12);

        let hints = release_match_hints(&request, &numbered_release(None, None));

        assert_eq!(
            hint_value(&hints, SubtitleMatchHintKind::SeasonEpisode),
            None
        );
        assert_eq!(
            hint_value(&hints, SubtitleMatchHintKind::AbsoluteEpisode),
            None
        );
    }

    #[test]
    fn absolute_hint_needs_matching_episode_and_agreeing_season() {
        let mut request = subtitle_request();
        request.season = Some(2);
        request.episode = Some(1);
        request.absolute_episode = Some(13);

        let agreeing = release_match_hints(&request, &numbered_release(Some("2"), Some("13")));
        let unnumbered_season = release_match_hints(&request, &numbered_release(None, Some("13")));
        let other_season = release_match_hints(&request, &numbered_release(Some("1"), Some("13")));

        assert_eq!(
            hint_value(&agreeing, SubtitleMatchHintKind::AbsoluteEpisode).as_deref(),
            Some("13")
        );
        assert_eq!(
            hint_value(&agreeing, SubtitleMatchHintKind::SeasonEpisode),
            None
        );
        assert_eq!(
            hint_value(&unnumbered_season, SubtitleMatchHintKind::AbsoluteEpisode).as_deref(),
            Some("13")
        );
        assert_eq!(
            hint_value(&other_season, SubtitleMatchHintKind::AbsoluteEpisode),
            None
        );
    }

    #[test]
    fn info_hash_filter_rides_every_rung_and_keeps_title_query_off() {
        let mut request = request_with_both_ids();
        request.external_ids.insert(
            "btih".to_string(),
            vec!["A1B2C3D4E5F6789012345678901234567890ABCD".to_string()],
        );

        let rungs = search_rungs(&amenzb_config(), &request);

        assert_eq!(rungs.len(), 3);
        for rung in &rungs {
            assert_eq!(
                param(&rung.additional_params, "info_hash").as_deref(),
                Some("a1b2c3d4e5f6789012345678901234567890abcd")
            );
            assert!(rung.request.query.is_empty());
        }
    }

    #[test]
    fn empty_tvdb_rung_falls_through_to_anidb() {
        let rungs = search_rungs(&amenzb_config(), &request_with_both_ids());

        let (releases, calls) = run_ladder(
            rungs,
            &[(
                SearchRung::Anidb,
                vec![release("Synthetic Harbor Tales - S01E12")],
            )],
        );

        assert_eq!(calls, vec![SearchRung::Tvdb, SearchRung::Anidb]);
        assert_eq!(releases.len(), 1);
        assert_eq!(releases[0].title, "Synthetic Harbor Tales - S01E12");
    }

    #[test]
    fn empty_id_rungs_fall_through_to_title_query() {
        let rungs = search_rungs(&amenzb_config(), &request_with_both_ids());

        let (releases, calls) = run_ladder(
            rungs,
            &[(
                SearchRung::Title,
                vec![release("Synthetic Harbor Tales - 12")],
            )],
        );

        assert_eq!(
            calls,
            vec![SearchRung::Tvdb, SearchRung::Anidb, SearchRung::Title]
        );
        assert_eq!(releases[0].title, "Synthetic Harbor Tales - 12");
    }

    #[test]
    fn non_empty_first_rung_stops_the_ladder() {
        let rungs = search_rungs(&amenzb_config(), &request_with_both_ids());

        let (releases, calls) = run_ladder(
            rungs,
            &[
                (
                    SearchRung::Tvdb,
                    vec![
                        release("Synthetic Harbor Tales - S01E12 [1080p]"),
                        release("Synthetic Harbor Tales - S01E12 [720p]"),
                    ],
                ),
                (
                    SearchRung::Anidb,
                    vec![release("Synthetic Harbor Tales - S01E12 other")],
                ),
            ],
        );

        assert_eq!(calls, vec![SearchRung::Tvdb]);
        assert_eq!(releases.len(), 2);
    }

    #[test]
    fn ladder_error_stops_without_trying_later_rungs() {
        let rungs = search_rungs(&amenzb_config(), &request_with_both_ids());
        let mut calls = Vec::new();

        let outcome = block_on(run_search_ladder(rungs, |rung| {
            calls.push(rung.rung);
            std::future::ready(Err(AmenzbError::RateLimited(Some(30))))
        }));

        assert!(matches!(outcome, Err(AmenzbError::RateLimited(Some(30)))));
        assert_eq!(calls, vec![SearchRung::Tvdb]);
    }

    #[test]
    fn request_without_ids_searches_title_only() {
        let mut request = subtitle_request();
        request.title_candidates = vec!["Synthetic Harbor Tales".to_string()];

        let rungs = search_rungs(&amenzb_config(), &request);

        assert_eq!(rungs.len(), 1);
        assert_eq!(rungs[0].rung, SearchRung::Title);
        assert_eq!(rungs[0].request.query, "Synthetic Harbor Tales");
        assert!(!has_param(&rungs[0].additional_params, "anime_id"));
        assert!(!has_param(&rungs[0].additional_params, "tvdbid"));

        let (releases, calls) = run_ladder(rungs, &[]);
        assert_eq!(calls, vec![SearchRung::Title]);
        assert!(releases.is_empty());
    }

    #[test]
    fn multi_language_request_omits_api_language_filter() {
        let mut request = subtitle_request();
        request.languages = vec!["eng".to_string(), "spa".to_string()];

        let params = provider_params(&amenzb_config(), &request, SearchRung::Title);

        assert!(!params.contains("sub_lang="));
    }

    #[test]
    fn metadata_extractor_splits_subtitle_languages() {
        let pairs = vec![
            ("language".to_string(), "Japanese,English".to_string()),
            ("subs".to_string(), "English / Spanish".to_string()),
            ("guid".to_string(), "172993653".to_string()),
            ("grabs".to_string(), "1,234".to_string()),
        ];

        let (languages, grabs, extra) = amenzb_metadata_extractor(&pairs, None);

        assert_eq!(languages, vec!["Japanese", "English"]);
        assert_eq!(grabs, Some(1234));
        assert_eq!(extra["subtitle_languages"], json!(["English", "Spanish"]));
        assert_eq!(extra["guid"], json!("172993653"));
    }

    #[test]
    fn parses_subtitle_table_rows_and_related_release_hrefs() {
        let html = r#"
        <div id="subtitlesBody" class="collapse">
          <table><tbody>
            <tr>
              <td><code>eng</code></td>
              <td>English subs <span class="badge">Default</span></td>
              <td><code>other</code></td>
              <td>36 KB</td>
              <td><a href="/release/172993653/subtitles/10857">Download</a></td>
            </tr>
            <tr>
              <td><code>jpn</code></td>
              <td>SRT</td>
              <td><code>srt</code></td>
              <td>2 KB</td>
              <td><a href="/release/173016274/subtitles/41601">Download</a></td>
            </tr>
          </tbody></table>
        </div>
        "#;

        let links = parse_subtitle_links(html, DEFAULT_BASE_URL);

        assert_eq!(links.len(), 2);
        assert_eq!(links[0].language, "eng");
        assert_eq!(links[0].release_id, "172993653");
        assert_eq!(links[0].subtitle_id, "10857");
        assert!(links[0].default_track);
        assert_eq!(
            links[1].url,
            "https://amenzb.moe/release/173016274/subtitles/41601"
        );
    }

    #[test]
    fn candidate_keeps_authoritative_download_ref() {
        let request = subtitle_request();
        let release = SearchResult {
            title: "[SubsPlease] Kinomi Master - 12".to_string(),
            grabs: Some(42),
            provider_extra: HashMap::from([("releasegroup".to_string(), json!("SubsPlease"))]),
            ..SearchResult::default()
        };
        let link = SubtitleLink {
            url: "https://amenzb.moe/release/172993653/subtitles/10857".to_string(),
            subtitle_id: "10857".to_string(),
            release_id: "172993653".to_string(),
            language: "eng".to_string(),
            label: "English subs".to_string(),
            row_format: "other".to_string(),
            size_label: Some("36 KB".to_string()),
            default_track: true,
        };

        let candidate = candidate_for_link(&request, &release, link).expect("candidate");
        let reference: AmenzbDownloadRef =
            serde_json::from_str(&candidate.provider_file_id).expect("download ref");

        assert_eq!(candidate.language, "eng");
        assert_eq!(candidate.uploader.as_deref(), Some("SubsPlease"));
        assert_eq!(reference.release_id, "172993653");
        assert_eq!(reference.subtitle_id, "10857");
        assert!(
            reference
                .url
                .ends_with("/release/172993653/subtitles/10857")
        );
    }

    #[test]
    fn validates_same_origin_subtitle_download_urls() {
        let config = amenzb_config();
        assert!(validate_download_url(&config, "https://amenzb.moe/release/1/subtitles/2").is_ok());
        assert!(
            validate_download_url(&config, "https://example.com/release/1/subtitles/2").is_err()
        );
        assert!(validate_download_url(&config, "https://amenzb.moe/download/1").is_err());
    }

    #[test]
    fn validates_redirect_targets_for_subtitle_downloads() {
        let config = amenzb_config();
        let same_origin = resolve_location(
            "https://amenzb.moe/release/1/subtitles/2",
            "/release/3/subtitles/4",
        )
        .expect("same-origin redirect");
        let cross_origin = resolve_location(
            "https://amenzb.moe/release/1/subtitles/2",
            "https://example.com/release/3/subtitles/4",
        )
        .expect("cross-origin redirect");

        assert!(validate_download_url(&config, &same_origin).is_ok());
        assert!(validate_download_url(&config, &cross_origin).is_err());
    }

    #[test]
    fn local_hit_budget_exhaustion_maps_to_rate_limited() {
        let budget = NewznabHitBudget {
            var_key: "amenzb_subtitles.test_hits".to_string(),
            hourly_limit: 1,
            daily_limit: 10,
        };
        let exhausted = StoredHitBudget {
            hour_bucket: 1,
            hourly_count: 1,
            day_bucket: 1,
            daily_count: 1,
        };

        assert!(matches!(
            advance_hit_budget_state(&budget, exhausted, 3_600),
            Err(AmenzbError::RateLimited(None))
        ));

        let prior_hour = StoredHitBudget {
            hour_bucket: 0,
            hourly_count: 1,
            day_bucket: 0,
            daily_count: 1,
        };
        let reset = advance_hit_budget_state(&budget, prior_hour, 3_600).expect("new hour resets");
        assert_eq!(reset.0.hourly_count, 1);
        assert_eq!(reset.0.daily_count, 2);
    }

    fn deferred_details(
        error: &PluginError,
    ) -> Option<(IndexerSearchIncompleteReason, Option<i64>)> {
        match &error.details {
            Some(PluginErrorDetails::IndexerSearch(IndexerSearchPluginError::Deferred {
                reason,
                retry_after_seconds,
            })) => Some((*reason, *retry_after_seconds)),
            _ => None,
        }
    }

    fn search_error(outcome: PluginResult<SubtitlePluginSearchResponse>) -> PluginError {
        match outcome {
            PluginResult::Err(error) => error,
            PluginResult::Ok(response) => {
                panic!("expected a typed search error, got {response:?}")
            }
        }
    }

    fn assert_no_candidates(outcome: PluginResult<SubtitlePluginSearchResponse>) {
        match outcome {
            PluginResult::Ok(response) => assert!(response.results.is_empty(), "{response:?}"),
            PluginResult::Err(error) => panic!("expected an empty search, got {error:?}"),
        }
    }

    #[test]
    fn engine_deadline_deferral_reaches_the_component_boundary_intact() {
        let deferral = runtime::deadline_deferred_error(runtime::DeadlineExceeded {
            retry_after_ms: 29_001,
        });

        let error = search_error(search_outcome(Err(AmenzbError::from_search_error(
            deferral,
        ))));

        assert_eq!(error.code, PluginErrorCode::UpstreamUnavailable);
        assert_eq!(error.retry_after_seconds, Some(30));
        assert_eq!(
            deferred_details(&error),
            Some((IndexerSearchIncompleteReason::RateLimited, Some(30)))
        );
    }

    #[test]
    fn local_retry_wait_past_the_deadline_defers_instead_of_sleeping() {
        // No host runtime is installed under `cargo test`, so the operation
        // deadline reads as already expired and any wait must defer.
        let wait = block_on(runtime::sleep_until_deadline(30_000))
            .expect_err("an expired deadline admits no wait");

        let error = plugin_error(AmenzbError::from_search_error(
            runtime::deadline_deferred_error(wait),
        ));

        assert_eq!(error.code, PluginErrorCode::UpstreamUnavailable);
        assert_eq!(error.retry_after_seconds, Some(30));
        assert_eq!(
            deferred_details(&error),
            Some((IndexerSearchIncompleteReason::RateLimited, Some(30)))
        );
    }

    #[test]
    fn engine_rate_limit_with_deferred_details_is_passed_through() {
        let engine_error = pdk_error(PluginErrorCode::RateLimited, "synthetic throttle")
            .retry_after_seconds(60)
            .details(PluginErrorDetails::IndexerSearch(
                IndexerSearchPluginError::Deferred {
                    reason: IndexerSearchIncompleteReason::RateLimited,
                    retry_after_seconds: Some(60),
                },
            ))
            .into_error();

        let error = search_error(search_outcome(Err(AmenzbError::from_search_error(
            engine_error,
        ))));

        assert_eq!(error.code, PluginErrorCode::RateLimited);
        assert_eq!(error.public_message, "synthetic throttle");
        assert_eq!(error.retry_after_seconds, Some(60));
        assert_eq!(
            deferred_details(&error),
            Some((IndexerSearchIncompleteReason::RateLimited, Some(60)))
        );
    }

    #[test]
    fn detail_page_429_reports_a_typed_deferral() {
        let error = search_error(search_outcome(Err(upstream_rate_limited(Some(45)))));

        assert_eq!(error.code, PluginErrorCode::RateLimited);
        assert_eq!(error.retry_after_seconds, Some(45));
        assert_eq!(
            deferred_details(&error),
            Some((IndexerSearchIncompleteReason::RateLimited, Some(45)))
        );

        let without_header = search_error(search_outcome(Err(upstream_rate_limited(None))));
        assert_eq!(without_header.retry_after_seconds, None);
        assert_eq!(
            deferred_details(&without_header),
            Some((IndexerSearchIncompleteReason::RateLimited, None))
        );
    }

    #[test]
    fn unstructured_pacing_still_answers_with_no_candidates() {
        let bare_rate_limit =
            pdk_error(PluginErrorCode::RateLimited, "synthetic throttle").into_error();
        assert_no_candidates(search_outcome(Err(AmenzbError::from_search_error(
            bare_rate_limit,
        ))));

        let bare_quota = pdk_error(codes::QUOTA_EXCEEDED, "synthetic allowance").into_error();
        assert_no_candidates(search_outcome(Err(AmenzbError::from_search_error(
            bare_quota,
        ))));

        assert_no_candidates(search_outcome(Err(AmenzbError::RateLimited(None))));
    }

    #[test]
    fn plain_errors_map_as_before() {
        let message = search_error(search_outcome(Err(AmenzbError::Message(
            "synthetic local fault".to_string(),
        ))));
        assert_eq!(message.code, PluginErrorCode::Permanent);
        assert_eq!(message.public_message, REQUEST_FAILED);
        assert_eq!(
            message.debug_message.as_deref(),
            Some("synthetic local fault")
        );
        assert_eq!(message.retry_after_seconds, None);
        assert!(message.details.is_none());

        let unclassified = Error::msg("synthetic engine fault");
        let expected = plugin_error_from(&Error::msg("synthetic engine fault"));
        let mapped = search_error(search_outcome(Err(AmenzbError::from_search_error(
            unclassified,
        ))));
        assert_eq!(mapped.code, expected.code);
        assert_eq!(mapped.public_message, expected.public_message);
        assert_eq!(mapped.retry_after_seconds, None);
        assert!(mapped.details.is_none());
    }

    #[test]
    fn detects_format_from_filename_and_content() {
        assert_eq!(
            format_from_filename("episode.eng.ass").as_deref(),
            Some("ass")
        );
        assert_eq!(
            resolve_download_format(
                Some("[SubsPlease] Kinomi Master.eng.txt"),
                "[Script Info]\n[V4+ Styles]",
                "txt"
            ),
            "ass"
        );
        assert_eq!(
            sniff_subtitle_format("\u{feff}[Script Info]\n[V4+ Styles]").as_deref(),
            Some("ass")
        );
        assert_eq!(
            sniff_subtitle_format("1\n00:00:01,000 --> 00:00:02,000\nHello").as_deref(),
            Some("srt")
        );
        assert_eq!(
            sniff_subtitle_format("WEBVTT\n\n00:01 --> 00:02").as_deref(),
            Some("vtt")
        );
    }

    #[test]
    fn parses_content_disposition_filename() {
        let response = HttpResponse {
            status: 200,
            headers: HashMap::from([(
                "content-disposition".to_string(),
                "attachment; filename=\"episode.eng.txt\"".to_string(),
            )]),
            body: String::new(),
        };

        assert_eq!(
            content_disposition_filename(&response).as_deref(),
            Some("episode.eng.txt")
        );
    }
}
