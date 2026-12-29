use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::io::{self, BufRead, Read, Write};

use scryer_plugin_pdk::component::{self, GrabFile, HeldGrabReply, RowSink, RowSinkError};
use scryer_plugin_pdk::held::{self, HeldBody, HeldError, HeldHttpError, HeldPayload, HeldWriter};
use scryer_plugin_pdk::json::JsonError;
use scryer_plugin_pdk::json::lazy::{Document, Elements};
use scryer_plugin_pdk::*;
use scryer_plugin_sdk::command::PluginActionRequest;
use scryer_plugin_sdk::current_sdk_constraint;
use scryer_plugin_sdk::{
    ConfigFieldDef, ConfigFieldRole, ConfigFieldType, ConfigFieldValueSource, IndexerCapabilities,
    IndexerDescriptor, IndexerFeedMode, IndexerLimitCapabilities, IndexerProtocol,
    IndexerResponseFeatures, IndexerSearchIncompleteReason, IndexerSearchInput,
    IndexerSearchPluginError, IndexerSourceKind, IndexerTorrentCapabilities, PluginDescriptor,
    PluginErrorCode, PluginErrorDetails, PluginRssCatchUp, PluginSearchRequest as SearchRequest,
    PluginSearchResponse as SearchResponse, PluginSearchResult as SearchResult, ProviderDescriptor,
    SDK_VERSION,
};
use serde::Deserialize;
use serde_json::Value;

const PROVIDER_ID: &str = "tsukihime-indexer";
const PROVIDER_TYPE: &str = "tsukihime";
const DEFAULT_BASE_URL: &str = "https://api.tsukihime.org/v1";
const DEFAULT_USER_AGENT: &str = "Scryer Tsukihime Indexer/0.1";
const DEFAULT_MAX_RESULTS: usize = 50;
const API_MAX_RESULTS: usize = 100;
const RATE_LIMIT_HINT_SECONDS: u32 = 2;
const API_RATE_LIMIT_PER_MINUTE: u32 = 60;
const SEARCH_RATE_LIMIT_PER_MINUTE: u32 = 25;
const RATE_LIMIT_WINDOW_MS: u64 = 60_000;
const API_RATE_LIMIT_STATE_KEY: &str = "tsukihime-indexer-api-rate-limit-v2";
const SEARCH_RATE_LIMIT_STATE_KEY: &str = "tsukihime-indexer-search-rate-limit-v2";
const API_COOLDOWN_STATE_KEY: &str = "tsukihime-indexer-api-cooldown-v2";
const SEARCH_COOLDOWN_STATE_KEY: &str = "tsukihime-indexer-search-cooldown-v2";
const REQUEST_START_STATE_KEY: &str = "tsukihime-indexer-request-start-v2";
const NZB_STORAGE_HOST: &str = "storage.tsukihime.org";
const NZB_STORAGE_URL_PREFIX: &str = "https://storage.tsukihime.org/nzbs/";
/// The largest NZB a grab returns, compressed or not; a larger one is refused.
const MAX_NZB_BYTES: u64 = 128 * 1024 * 1024;

async fn search(request: SearchRequest, rows: &mut RowSink) -> FnResult<SearchResponse> {
    let response = match search_impl(&request, rows).await {
        Ok(response) => response,
        Err(TsukihimeError::RateLimited(retry_after_seconds)) => {
            return Err(rate_limited_error(retry_after_seconds).into_error());
        }
        Err(TsukihimeError::Incomplete {
            reason,
            retry_after_seconds,
            detail,
        }) => {
            return Err(partial_results_error(reason, retry_after_seconds, detail).into_error());
        }
        Err(error) => return Err(error.into_plugin_error()),
    };
    Ok(response)
}

fn rate_limited_error(retry_after_seconds: Option<i64>) -> PluginErrorBuilder {
    with_retry_after(
        plugin_error(
            PluginErrorCode::UpstreamUnavailable,
            "indexer search deferred by upstream rate limiting",
        )
        .debug("Tsukihime quota or cooldown deferred the search")
        .details(PluginErrorDetails::IndexerSearch(
            IndexerSearchPluginError::Deferred {
                reason: IndexerSearchIncompleteReason::RateLimited,
                retry_after_seconds,
            },
        )),
        retry_after_seconds,
    )
}

fn with_retry_after(
    builder: PluginErrorBuilder,
    retry_after_seconds: Option<i64>,
) -> PluginErrorBuilder {
    match retry_after_seconds {
        Some(seconds) => builder.retry_after_seconds(seconds),
        None => builder,
    }
}

/// The rows of the pages read are with the host, so the error carries none.
fn partial_results_error(
    reason: IndexerSearchIncompleteReason,
    retry_after_seconds: Option<i64>,
    detail: String,
) -> PluginErrorBuilder {
    let code = if reason == IndexerSearchIncompleteReason::RateLimited {
        PluginErrorCode::RateLimited
    } else {
        PluginErrorCode::UpstreamUnavailable
    };
    with_retry_after(
        plugin_error(code, "indexer search did not complete")
            .debug(detail)
            .details(PluginErrorDetails::IndexerSearch(
                IndexerSearchPluginError::PartialResults {
                    response: Box::default(),
                    reason,
                    retry_after_seconds,
                },
            )),
        retry_after_seconds,
    )
}

fn build_descriptor() -> PluginDescriptor {
    PluginDescriptor {
        id: PROVIDER_ID.to_string(),
        name: "Tsukihime Indexer".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        sdk_version: SDK_VERSION.to_string(),
        sdk_constraint: current_sdk_constraint(),
        socket_permissions: vec![],
        settings: vec![],
        provider: ProviderDescriptor::Indexer(IndexerDescriptor {
            provider_type: PROVIDER_TYPE.to_string(),
            provider_aliases: vec!["tsukihime.org".to_string()],
            provider_profiles: vec![],
            search_semantics_version: Some(2),
            strategy_plan: Some(scryer_plugin_sdk::IndexerStrategyPlanCapability {
                version: 1,
                max_parallel_strategies: 4,
            }),
            source_kind: IndexerSourceKind::Generic,
            capabilities: IndexerCapabilities {
                resolve_network_endpoints: false,
                http: None,
                dynamic_config_fields: None,
                supported_ids: HashMap::from([(
                    "anime".to_string(),
                    vec![
                        "anidb_id".to_string(),
                        "anilist_id".to_string(),
                        "mal_id".to_string(),
                    ],
                )]),
                deduplicates_aliases: false,
                season_param: Some("season".to_string()),
                episode_param: Some("episode".to_string()),
                query_param: Some("q".to_string()),
                supported_query_facets: vec!["anime".to_string()],
                search: true,
                anidb_search: true,
                rss: true,
                protocols: vec![
                    IndexerProtocol::Mixed,
                    IndexerProtocol::Torrent,
                    IndexerProtocol::Usenet,
                ],
                feed_modes: vec![
                    IndexerFeedMode::Recent,
                    IndexerFeedMode::Rss,
                    IndexerFeedMode::AutomaticSearch,
                    IndexerFeedMode::InteractiveSearch,
                ],
                search_inputs: vec![
                    IndexerSearchInput::TextQuery,
                    IndexerSearchInput::Season,
                    IndexerSearchInput::Episode,
                    IndexerSearchInput::AbsoluteEpisode,
                    IndexerSearchInput::Limit,
                ],
                supported_external_ids: vec![
                    "anidb_id".to_string(),
                    "anilist_id".to_string(),
                    "mal_id".to_string(),
                ],
                limits: Some(IndexerLimitCapabilities {
                    page_size: Some(DEFAULT_MAX_RESULTS as u32),
                    max_page_size: Some(API_MAX_RESULTS as u32),
                    rate_limit_hint_seconds: Some(RATE_LIMIT_HINT_SECONDS),
                    ..IndexerLimitCapabilities::default()
                }),
                torrent: Some(IndexerTorrentCapabilities {
                    reports_info_hash: true,
                    reports_magnet_uri: true,
                    ..IndexerTorrentCapabilities::default()
                }),
                response_features: Some(IndexerResponseFeatures {
                    languages: true,
                    subtitles: true,
                    info_url: true,
                    guid: true,
                    raw_provider_metadata: true,
                    ..IndexerResponseFeatures::default()
                }),
                ..IndexerCapabilities::default()
            },
            scoring_policies: vec![],
            config_fields: config_fields(),
            allowed_hosts: vec![
                "api.tsukihime.org".to_string(),
                NZB_STORAGE_HOST.to_string(),
            ],
            rate_limit_seconds: Some(RATE_LIMIT_HINT_SECONDS as i64),
        }),
    }
}

fn config_fields() -> Vec<ConfigFieldDef> {
    vec![
        connection_field(
            "base_url",
            "API URL",
            true,
            Some(DEFAULT_BASE_URL),
            Some("Tsukihime API URL"),
        ),
        field(
            "max_results",
            "Max Results",
            ConfigFieldType::Number,
            false,
            Some(DEFAULT_MAX_RESULTS.to_string()),
            Some("Default result count; hard-capped at 100 to match Tsukihime's public API"),
        ),
        field(
            "include_adult",
            "Include Adult",
            ConfigFieldType::Bool,
            false,
            Some("false".to_string()),
            Some("Include adult releases from Tsukihime"),
        ),
    ]
}

async fn search_impl(
    request: &SearchRequest,
    rows: &mut RowSink,
) -> Result<SearchResponse, TsukihimeError> {
    let config = TsukihimeConfig::from_host();
    let limit = config.limit_for_request(request.limit);
    if let Some(anime_id) = resolve_anime_id(&config, request).await? {
        let path = anime_torrents_path(anime_id, request, limit);
        push_page(&config, &path, ParentAnime::Adopted, limit, rows).await?;
    } else if let Some(pager) = catch_up_pager(request, config.include_adult) {
        return catch_up_recent_results(&config, pager, rows).await;
    } else if let Some(path) = text_or_recent_path(request, limit) {
        push_page(&config, &path, ParentAnime::Ignored, limit, rows).await?;
    }
    Ok(SearchResponse::default())
}

/// Whether a torrent that names no anime takes the one its page is about.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ParentAnime {
    Adopted,
    Ignored,
}

/// Pushes the rows of the first `limit` torrents of one page the configuration
/// keeps. The page's body and one torrent are in memory at a time.
async fn push_page(
    config: &TsukihimeConfig,
    path: &str,
    parent: ParentAnime,
    limit: usize,
    rows: &mut RowSink,
) -> Result<(), TsukihimeError> {
    let body = get_body(config, path).await?;
    let body = Document::new(&body);
    let page: TorrentPage<'_> = body.read().map_err(|error| unreadable_answer(&error))?;
    let parent_anime = page
        .anime
        .as_ref()
        .filter(|_| parent == ParentAnime::Adopted);
    let mut kept = 0;
    for torrent in page.torrents(&body) {
        // A torrent past the limit still has to be one that reads.
        let torrent = torrent?;
        if kept == limit || !include_torrent(&torrent, config.include_adult) {
            continue;
        }
        kept += 1;
        for row in torrent_to_search_results(&torrent, parent_anime) {
            rows.push(row).await?;
        }
    }
    Ok(())
}

async fn resolve_anime_id(
    config: &TsukihimeConfig,
    request: &SearchRequest,
) -> Result<Option<i64>, TsukihimeError> {
    for (key, endpoint) in [
        (["anidb_id", "anidb"].as_slice(), "anidb"),
        (["anilist_id", "anilist"].as_slice(), "anilist"),
        (["mal_id", "mal"].as_slice(), "mal"),
    ] {
        let Some(id) = first_request_id(request, key) else {
            continue;
        };
        let path = format!("animes/{endpoint}/{}", url_encode(&id));
        match get_json::<Anime>(config, &path).await {
            Ok(anime) => return Ok(Some(anime.id)),
            Err(TsukihimeError::NotFound) => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(None)
}

fn first_request_id(request: &SearchRequest, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        request
            .ids
            .get(*key)
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    })
}

fn anime_torrents_path(anime_id: i64, request: &SearchRequest, limit: usize) -> String {
    let episode = request.episode.or(request.absolute_episode);
    match episode.filter(|episode| *episode > 0) {
        Some(episode) => format!("animes/{anime_id}/episodes/{episode}"),
        None => format!("animes/{anime_id}?limit={limit}&offset=0"),
    }
}

/// The listing a search without an anime id reads; none for a text too short
/// to search for.
fn text_or_recent_path(request: &SearchRequest, limit: usize) -> Option<String> {
    let query = search_query(request);
    if query.trim().is_empty() {
        return Some(recent_torrents_path(limit, 0));
    }
    (query.chars().count() >= 2).then(|| {
        format!(
            "search/torrents?q={}&limit={limit}&offset=0",
            url_encode(&query)
        )
    })
}

/// The newest-first listing behind the recent/RSS feed. `/torrents` pages by
/// `limit` (1–100) and `offset`, per the API's published swagger document.
fn recent_torrents_path(limit: usize, offset: usize) -> String {
    format!("torrents?limit={limit}&offset={offset}&sort_by=source_date&order=desc")
}

/// Page size used while catching up: the API maximum, to spend as few of the
/// per-minute requests as possible.
const CATCH_UP_PAGE_SIZE: usize = API_MAX_RESULTS;
const CATCH_UP_MAX_PAGES: usize = 30;
const CATCH_UP_MAX_TORRENTS: usize = 1_000;
/// Time an RSS catch-up keeps in hand before the operation deadline. A page is
/// only started with at least this much left, so the pages already read are
/// returned instead of being lost to a host timeout.
const CATCH_UP_DEADLINE_RESERVE_MS: u64 = 20_000;

/// Whether the operation deadline leaves room to read one more catch-up page.
fn has_time_for_a_page() -> bool {
    component::operation_deadline_monotonic_ms().saturating_sub(component::monotonic_now_ms())
        >= CATCH_UP_DEADLINE_RESERVE_MS
}

/// A recent-feed poll that reads older pages until it reaches the release the
/// host saw on its previous poll.
struct CatchUpPager {
    marker: PluginRssCatchUp,
    marker_published_at: i64,
    include_adult: bool,
    seen: HashSet<i64>,
    /// The torrents seen on the page being read.
    page_len: usize,
    /// Whether the page being read holds the marked release or anything
    /// published before it.
    reached_marker: bool,
    /// The pages read to their end.
    pages: usize,
}

#[derive(Debug, PartialEq, Eq)]
enum CatchUpStep {
    NextPage { offset: usize },
    CaughtUp,
    CeilingReached,
}

/// A pager only for a plain recent poll that carries a usable marker; anything
/// else keeps the single-page behaviour.
fn catch_up_pager(request: &SearchRequest, include_adult: bool) -> Option<CatchUpPager> {
    if !search_query(request).trim().is_empty() {
        return None;
    }
    let marker = request.rss_catch_up.clone()?;
    let marker_published_at = parse_rfc3339_unix(&marker.last_seen_published_at)?;
    Some(CatchUpPager {
        marker,
        marker_published_at,
        include_adult,
        seen: HashSet::new(),
        page_len: 0,
        reached_marker: false,
        pages: 0,
    })
}

impl CatchUpPager {
    /// Takes the next torrent of a page into account, and gives the rows to
    /// push for it: none for one an earlier page repeated or the configuration
    /// leaves out.
    fn see(&mut self, torrent: &Torrent) -> Vec<SearchResult> {
        self.page_len += 1;
        let results = torrent_to_search_results(torrent, None);
        self.reached_marker |= torrent
            .source_date
            .or(torrent.added_date)
            .is_some_and(|published_at| published_at < self.marker_published_at)
            || results.iter().any(|result| self.marker.names(result));
        if self.seen.insert(torrent.id) && include_torrent(torrent, self.include_adult) {
            results
        } else {
            Vec::new()
        }
    }

    /// Ends the page being read and says what to do next.
    fn finish_page(&mut self) -> CatchUpStep {
        self.pages += 1;
        let page_len = std::mem::take(&mut self.page_len);
        let reached_marker = std::mem::take(&mut self.reached_marker);
        if reached_marker || page_len < CATCH_UP_PAGE_SIZE {
            return CatchUpStep::CaughtUp;
        }
        let offset = self.pages * CATCH_UP_PAGE_SIZE;
        if self.pages >= CATCH_UP_MAX_PAGES || offset >= CATCH_UP_MAX_TORRENTS {
            return CatchUpStep::CeilingReached;
        }
        CatchUpStep::NextPage { offset }
    }

    /// Stops the catch-up after a failed page. The first page failing is the
    /// same failure a single-page poll reports; a later one keeps what was read.
    fn interrupted(&self, error: TsukihimeError) -> TsukihimeError {
        if self.pages == 0 {
            return error;
        }
        let (reason, retry_after_seconds) = match &error {
            TsukihimeError::RateLimited(retry_after_seconds) => (
                IndexerSearchIncompleteReason::RateLimited,
                *retry_after_seconds,
            ),
            _ => (IndexerSearchIncompleteReason::UpstreamFailure, None),
        };
        TsukihimeError::Incomplete {
            reason,
            retry_after_seconds,
            detail: format!(
                "Tsukihime RSS catch-up stopped after {} page(s): {error}",
                self.pages
            ),
        }
    }
}

/// Reads the recent feed back to the marker. The body of one page and one of its
/// torrents are in memory at a time.
async fn catch_up_recent_results(
    config: &TsukihimeConfig,
    mut pager: CatchUpPager,
    rows: &mut RowSink,
) -> Result<SearchResponse, TsukihimeError> {
    let mut offset = 0;
    loop {
        if pager.pages > 0 && !has_time_for_a_page() {
            return Err(TsukihimeError::Incomplete {
                reason: IndexerSearchIncompleteReason::PageCeilingReached,
                retry_after_seconds: None,
                detail: format!(
                    "Tsukihime RSS catch-up stopped after {} page(s) before the operation deadline",
                    pager.pages
                ),
            });
        }
        let path = recent_torrents_path(CATCH_UP_PAGE_SIZE, offset);
        let body = match get_body(config, &path).await {
            Ok(body) => body,
            Err(error) => return Err(pager.interrupted(error)),
        };
        let body = Document::new(&body);
        // No row of a page that fails is in a partial answer, so a later page
        // is proved sound before its first row goes out.
        let page: Result<TorrentPage<'_>, JsonError> = if pager.pages > 0 {
            body.read_proved()
        } else {
            body.read()
        };
        let page = match page {
            Ok(page) => page,
            Err(error) => return Err(pager.interrupted(unreadable_answer(&error))),
        };
        for torrent in page.torrents(&body) {
            for row in pager.see(&torrent?) {
                rows.push(row).await?;
            }
        }
        let step = pager.finish_page();
        match step {
            CatchUpStep::NextPage { offset: next } => offset = next,
            CatchUpStep::CaughtUp => return Ok(SearchResponse::default()),
            CatchUpStep::CeilingReached => {
                return Err(TsukihimeError::Incomplete {
                    reason: IndexerSearchIncompleteReason::PageCeilingReached,
                    retry_after_seconds: None,
                    detail: format!(
                        "Tsukihime RSS catch-up reached its {}-page ceiling before the last-seen release",
                        pager.pages
                    ),
                });
            }
        }
    }
}

/// Unix seconds of an RFC 3339 timestamp (`Z` or a numeric offset, optional
/// fractional seconds, which are dropped).
fn parse_rfc3339_unix(value: &str) -> Option<i64> {
    let value = value.trim();
    let (date, rest) = value.split_once(['T', 't', ' '])?;
    let mut date_parts = date.splitn(3, '-');
    let year: i64 = date_parts.next()?.parse().ok()?;
    let month: i64 = date_parts.next()?.parse().ok()?;
    let day: i64 = date_parts.next()?.parse().ok()?;

    let (time, offset_seconds) = if let Some(time) = rest.strip_suffix(['Z', 'z']) {
        (time, 0)
    } else {
        let split = rest.rfind(['+', '-'])?;
        let (time, zone) = rest.split_at(split);
        let sign = if zone.starts_with('-') { -1 } else { 1 };
        let (hours, minutes) = zone[1..].split_once(':')?;
        let hours: i64 = hours.parse().ok()?;
        let minutes: i64 = minutes.parse().ok()?;
        if hours > 23 || minutes > 59 {
            return None;
        }
        (time, sign * (hours * 3_600 + minutes * 60))
    };
    let time = time.split_once('.').map_or(time, |(whole, _)| whole);
    let mut time_parts = time.splitn(3, ':');
    let hour: i64 = time_parts.next()?.parse().ok()?;
    let minute: i64 = time_parts.next()?.parse().ok()?;
    let second: i64 = time_parts.next()?.parse().ok()?;

    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    Some(
        days_from_civil(year, month, day) * 86_400 + hour * 3_600 + minute * 60 + second
            - offset_seconds,
    )
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month_prime = if month > 2 { month - 3 } else { month + 9 };
    let day_of_year = (153 * month_prime + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn search_query(request: &SearchRequest) -> String {
    request.query.trim().to_string().or_else_empty(|| {
        request
            .tagged_aliases
            .iter()
            .find_map(|alias| {
                let name = alias.name.trim();
                (!name.is_empty()).then(|| name.to_string())
            })
            .unwrap_or_default()
    })
}

trait OrElseEmpty {
    fn or_else_empty<F: FnOnce() -> String>(self, fallback: F) -> String;
}

impl OrElseEmpty for String {
    fn or_else_empty<F: FnOnce() -> String>(self, fallback: F) -> String {
        if self.is_empty() { fallback() } else { self }
    }
}

fn include_torrent(torrent: &Torrent, include_adult: bool) -> bool {
    let completed = torrent.state.as_deref().unwrap_or("completed") == "completed";
    let adult = torrent.is_adult.unwrap_or(0) != 0;
    completed && (include_adult || !adult)
}

fn torrent_to_search_results(torrent: &Torrent, parent_anime: Option<&Anime>) -> Vec<SearchResult> {
    let mut results = vec![torrent_to_search_result(torrent, parent_anime)];
    if has_nzb(torrent) {
        results.push(nzb_to_search_result(torrent, parent_anime));
    }
    results
}

fn torrent_to_search_result(torrent: &Torrent, parent_anime: Option<&Anime>) -> SearchResult {
    let anime = torrent.anime.as_ref().or(parent_anime);
    let mut provider_extra = torrent_provider_extra(torrent, anime);
    insert_json(&mut provider_extra, "download_kind", "torrent");
    let external_ids = anime.map(anime_external_ids).unwrap_or_default();
    let info_url = torrent_info_url(torrent);
    let download_url = torrent_download_url(torrent);
    let magnet_url = torrent
        .btih
        .as_deref()
        .filter(|btih| btih.len() == 40)
        .map(|btih| magnet_uri(btih, &torrent.name));
    let published_at = torrent
        .source_date
        .or(torrent.added_date)
        .map(format_unix_timestamp);

    SearchResult {
        title: torrent.name.clone(),
        link: info_url.clone(),
        download_url,
        size_bytes: torrent.totalsize,
        published_at,
        languages: torrent.audiolangs.clone(),
        subtitles: torrent.sublangs.clone(),
        provider_extra,
        guid: Some(format!("tsukihime-{}", torrent.id)),
        info_url,
        source_kind: Some(IndexerSourceKind::Torrent),
        protocol: Some(IndexerProtocol::Torrent),
        external_ids,
        categories: vec!["anime".to_string()],
        magnet_url,
        info_hash_v1: torrent.btih.clone(),
        ..SearchResult::default()
    }
}

fn nzb_to_search_result(torrent: &Torrent, parent_anime: Option<&Anime>) -> SearchResult {
    let anime = torrent.anime.as_ref().or(parent_anime);
    let mut provider_extra = torrent_provider_extra(torrent, anime);
    insert_json(&mut provider_extra, "download_kind", "nzb");
    insert_json(
        &mut provider_extra,
        "mirrored_info_hash_v1",
        torrent.btih.as_deref(),
    );
    let external_ids = anime.map(anime_external_ids).unwrap_or_default();
    let info_url = torrent_info_url(torrent);
    let published_at = torrent
        .source_date
        .or(torrent.added_date)
        .map(format_unix_timestamp);

    SearchResult {
        title: torrent.name.clone(),
        link: info_url.clone(),
        download_url: Some(nzb_download_url(torrent)),
        size_bytes: torrent.totalsize,
        published_at,
        languages: torrent.audiolangs.clone(),
        subtitles: torrent.sublangs.clone(),
        provider_extra,
        guid: Some(format!("tsukihime-{}-nzb", torrent.id)),
        info_url,
        source_kind: Some(IndexerSourceKind::Usenet),
        protocol: Some(IndexerProtocol::Usenet),
        external_ids,
        categories: vec!["anime".to_string()],
        ..SearchResult::default()
    }
}

fn torrent_provider_extra(torrent: &Torrent, anime: Option<&Anime>) -> HashMap<String, Value> {
    let mut provider_extra = HashMap::new();
    insert_json(&mut provider_extra, "tsukihime_id", torrent.id);
    insert_json(&mut provider_extra, "state", torrent.state.as_deref());
    insert_json(&mut provider_extra, "has_nzb", torrent.has_nzb);
    insert_json(&mut provider_extra, "main_source", torrent.main_source);
    insert_json(
        &mut provider_extra,
        "nyaa_id",
        positive_i64(torrent.nyaa_id),
    );
    insert_json(
        &mut provider_extra,
        "sukebei_id",
        positive_i64(torrent.sukebei_id),
    );
    insert_json(
        &mut provider_extra,
        "nekobt_id",
        positive_i64(torrent.nekobt_id),
    );
    insert_json(&mut provider_extra, "tt_id", positive_i64(torrent.tt_id));
    insert_json(&mut provider_extra, "filecount", torrent.filecount);
    insert_json(&mut provider_extra, "episode_no", torrent.episode_no);
    if let Some(group) = &torrent.group {
        insert_json(&mut provider_extra, "group_id", group.id);
        insert_json(&mut provider_extra, "group", group.name.as_str());
        insert_json(&mut provider_extra, "group_is_fansub", group.is_fansub);
    }
    if let Some(anime) = anime {
        insert_json(&mut provider_extra, "anime_id", anime.id);
        insert_json(&mut provider_extra, "anime_title", anime.title.as_str());
        insert_json(
            &mut provider_extra,
            "anime_english_title",
            anime.english_title.as_deref(),
        );
    }

    provider_extra
}

fn torrent_info_url(torrent: &Torrent) -> Option<String> {
    Some(format!(
        "{}/torrents/{}",
        DEFAULT_BASE_URL.trim_end_matches('/'),
        torrent.id
    ))
}

fn anime_external_ids(anime: &Anime) -> HashMap<String, String> {
    let mut external_ids = HashMap::new();
    if let Some(id) = anime.anidb {
        external_ids.insert("anidb_id".to_string(), id.to_string());
    }
    if let Some(id) = anime.anilist {
        external_ids.insert("anilist_id".to_string(), id.to_string());
    }
    if let Some(id) = anime.mal {
        external_ids.insert("mal_id".to_string(), id.to_string());
    }
    external_ids
}

fn torrent_download_url(torrent: &Torrent) -> Option<String> {
    positive_i64(torrent.nyaa_id)
        .map(|id| format!("https://nyaa.si/download/{id}.torrent"))
        .or_else(|| {
            positive_i64(torrent.sukebei_id)
                .map(|id| format!("https://sukebei.nyaa.si/download/{id}.torrent"))
        })
}

fn nzb_download_url(torrent: &Torrent) -> String {
    format!(
        "https://storage.tsukihime.org/nzbs/{}/{}.nzb.gz",
        torrent.id,
        url_encode(&torrent.name)
    )
}

/// The component's named-action surface.
///
/// `grab` fetches a Tsukihime NZB for Scryer's download router. Tsukihime
/// serves NZBs gzip-compressed as a plain `application/gzip` file (no
/// `Content-Encoding`), so the plugin inflates the body, which stays on the
/// host, and names the NZB XML in its reply. Torrent and magnet links are reported as unsupported so the
/// host keeps fetching them itself.
async fn action(request: PluginActionRequest) -> FnResult<HeldGrabReply> {
    if request.action != "grab" {
        return Err(component::structured_plugin_error(
            component::action_unsupported(&request.action),
        ));
    }
    let url = grab_url(&request.payload).or_plugin_error(
        PluginErrorCode::Permanent,
        "the grab action needs a download address",
    )?;
    if !is_nzb_storage_url(&url) {
        return plugin_error(
            PluginErrorCode::Unsupported,
            "this indexer only resolves its own NZB downloads",
        )
        .err();
    }
    grab_nzb(&url)
        .await
        .map_err(TsukihimeError::into_plugin_error)
}

fn grab_url(payload: &Value) -> Result<String, String> {
    match payload {
        Value::String(url) => Some(url.as_str()),
        Value::Object(object) => object.get("url").and_then(Value::as_str),
        _ => None,
    }
    .map(str::trim)
    .filter(|url| !url.is_empty())
    .map(str::to_string)
    .ok_or_else(|| "grab action requires a non-empty URL payload".to_string())
}

fn is_nzb_storage_url(url: &str) -> bool {
    url.strip_prefix(NZB_STORAGE_URL_PREFIX)
        .is_some_and(|rest| !rest.is_empty())
}

async fn grab_nzb(url: &str) -> Result<HeldGrabReply, TsukihimeError> {
    let request = HttpRequest::new(url)
        .with_header(
            "Accept",
            "application/gzip, application/x-gzip, application/x-nzb, */*",
        )
        .with_header("User-Agent", DEFAULT_USER_AGENT);
    let response = held::http(&request, HeldBody::new(), Some(MAX_NZB_BYTES))
        .await
        .map_err(|error| match error {
            HeldHttpError::ResponseTooLarge(max_bytes)
            | HeldHttpError::Payload(HeldError::TooLarge(max_bytes)) => {
                NzbBodyError::TooLarge { max_bytes }.into()
            }
            error => not_fetched(error),
        })?;
    match response.status {
        200..=299 => {}
        429 => {
            let headers = response.headers.into_iter().collect();
            return Err(TsukihimeError::RateLimited(
                retry_after_delay_ms(&headers).map(retry_after_seconds_from_ms),
            ));
        }
        404 | 410 => {
            return Err(TsukihimeError::failed(
                PluginErrorCode::from(codes::ITEM_NOT_FOUND),
                "the NZB is no longer available from Tsukihime",
                format!(
                    "Tsukihime NZB download returned HTTP {status}",
                    status = response.status
                ),
            ));
        }
        status => {
            return Err(TsukihimeError::http_status(
                status,
                format!("Tsukihime NZB download returned HTTP {status}"),
            ));
        }
    }
    Ok(HeldGrabReply {
        url: url.to_string(),
        method: None,
        headers: None,
        body: read_nzb(response.body, MAX_NZB_BYTES)?,
        file: Some(GrabFile {
            file_name: Some(nzb_file_name(url)),
            content_type: "application/x-nzb".to_string(),
        }),
    })
}

/// Why a downloaded body is not an NZB this plugin can return.
#[derive(Debug, PartialEq, Eq)]
enum NzbBodyError {
    TooLarge {
        max_bytes: u64,
    },
    /// Not an NZB. The text is the debug detail.
    Unreadable(String),
    /// The host could not hold it.
    Held(HeldError),
}

impl NzbBodyError {
    fn neither() -> Self {
        Self::Unreadable(
            "Tsukihime NZB download was neither gzip-compressed nor NZB XML".to_string(),
        )
    }

    /// A failure to read the download or to write the NZB. The host's own
    /// refusal is inside the error; any other means the gzip data is damaged.
    fn from_io(error: &io::Error) -> Self {
        match error
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<HeldError>())
        {
            Some(error) => Self::from(*error),
            None => Self::Unreadable(format!("Tsukihime NZB download is not valid gzip: {error}")),
        }
    }
}

impl From<HeldError> for NzbBodyError {
    fn from(error: HeldError) -> Self {
        match error {
            HeldError::TooLarge(max_bytes) => Self::TooLarge { max_bytes },
            error => Self::Held(error),
        }
    }
}

impl From<NzbBodyError> for TsukihimeError {
    fn from(error: NzbBodyError) -> Self {
        match error {
            NzbBodyError::TooLarge { max_bytes } => Self::failed(
                PluginErrorCode::Permanent,
                format!(
                    "The NZB is larger than the {} MiB accepted",
                    max_bytes / (1024 * 1024)
                ),
                format!("Tsukihime NZB download exceeds {max_bytes} bytes"),
            ),
            NzbBodyError::Unreadable(detail) => Self::failed(
                PluginErrorCode::from(codes::INVALID_RESPONSE),
                "Tsukihime returned an NZB that could not be read",
                detail,
            ),
            NzbBodyError::Held(error) => Self::failed(
                PluginErrorCode::Temporary,
                "Scryer could not hold the NZB from Tsukihime",
                error.to_string(),
            ),
        }
    }
}

/// The NZB in `body`: inflated when it is gzip-compressed, `body` itself when
/// it is already XML.
///
/// Anything else, and any NZB larger than `max_bytes`, is refused with a
/// message the operator can act on.
fn read_nzb(body: HeldPayload, max_bytes: u64) -> Result<HeldPayload, NzbBodyError> {
    const START_BYTES: usize = 4096;

    let start = body.read(0, START_BYTES)?;
    if start.starts_with(&[0x1f, 0x8b]) {
        let mut nzb = HeldWriter::new()?;
        inflate(body.reader(), &mut nzb, max_bytes)?;
        return Ok(nzb.finish()?);
    }
    if body.len() > max_bytes {
        return Err(NzbBodyError::TooLarge { max_bytes });
    }
    if !starts_like_xml(&start) {
        return Err(NzbBodyError::neither());
    }
    Ok(body)
}

/// Inflate `compressed` into `nzb`, one buffer at a time, and stop past
/// `max_bytes`. The size a gzip trailer states is not used.
fn inflate(
    compressed: impl BufRead,
    nzb: &mut impl Write,
    max_bytes: u64,
) -> Result<(), NzbBodyError> {
    const BUFFER_BYTES: usize = 64 * 1024;

    let mut decoder = flate2::bufread::MultiGzDecoder::new(compressed);
    let mut buffer = vec![0; BUFFER_BYTES];
    let mut written: u64 = 0;
    loop {
        let read =
            fill(&mut decoder, &mut buffer).map_err(|error| NzbBodyError::from_io(&error))?;
        let inflated = &buffer[..read];
        if written == 0 && !starts_like_xml(inflated) {
            return Err(NzbBodyError::neither());
        }
        if read == 0 {
            return Ok(());
        }
        written = written.saturating_add(read as u64);
        if written > max_bytes {
            return Err(NzbBodyError::TooLarge { max_bytes });
        }
        nzb.write_all(inflated)
            .map_err(|error| NzbBodyError::from_io(&error))?;
    }
}

/// Read until `buffer` is full or `source` ends.
fn fill(source: &mut impl Read, buffer: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buffer.len() {
        match source.read(&mut buffer[filled..]) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(filled)
}

fn starts_like_xml(bytes: &[u8]) -> bool {
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    bytes
        .iter()
        .find(|byte| !byte.is_ascii_whitespace())
        .is_some_and(|byte| *byte == b'<')
}

/// `<release>.nzb` from the storage URL's last path segment.
fn nzb_file_name(url: &str) -> String {
    let segment = url
        .split(['?', '#'])
        .next()
        .unwrap_or_default()
        .rsplit('/')
        .next()
        .unwrap_or_default();
    let decoded = url_decode(segment);
    let without_gz = decoded.strip_suffix(".gz").unwrap_or(&decoded);
    let stem = without_gz.strip_suffix(".nzb").unwrap_or(without_gz);
    let stem: String = stem
        .chars()
        .map(|ch| match ch {
            '"' | '/' | '\\' => '_',
            ch if ch.is_control() => '_',
            ch => ch,
        })
        .collect();
    let stem = stem.trim();
    if stem.is_empty() {
        "tsukihime.nzb".to_string()
    } else {
        format!("{stem}.nzb")
    }
}

fn url_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && let Some(hex) = input.get(index + 1..index + 3)
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            output.push(byte);
            index += 3;
            continue;
        }
        output.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&output).into_owned()
}

fn has_nzb(torrent: &Torrent) -> bool {
    positive_i64(torrent.has_nzb).is_some()
}

fn positive_i64(value: Option<i64>) -> Option<i64> {
    value.filter(|value| *value > 0)
}

fn magnet_uri(btih: &str, title: &str) -> String {
    format!("magnet:?xt=urn:btih:{btih}&dn={}", url_encode(title))
}

fn insert_json<T: serde::Serialize>(target: &mut HashMap<String, Value>, key: &str, value: T) {
    if let Ok(value) = serde_json::to_value(value)
        && !value.is_null()
    {
        target.insert(key.to_string(), value);
    }
}

async fn get_json<T: for<'de> Deserialize<'de>>(
    config: &TsukihimeConfig,
    path: &str,
) -> Result<T, TsukihimeError> {
    let body = get_body(config, path).await?;
    scryer_plugin_pdk::json::from_slice(&body).map_err(|error| unreadable_answer(&error))
}

fn unreadable_answer(error: &JsonError) -> TsukihimeError {
    TsukihimeError::failed(
        PluginErrorCode::from(codes::INVALID_RESPONSE),
        "Tsukihime returned a response that could not be read",
        format!("Tsukihime JSON parse error: {error}"),
    )
}

/// The body the API answered `path` with.
async fn get_body(config: &TsukihimeConfig, path: &str) -> Result<Vec<u8>, TsukihimeError> {
    reserve_api_request(path).await?;
    let url = format!(
        "{}/{}",
        config.base_url.trim_end_matches('/'),
        path.trim_start_matches('/')
    );
    let response = http_get(&url).await?;
    defer_rate_limit_from_headers(path, &response.headers);
    match response.status {
        200..=299 => Ok(response.body),
        404 => Err(TsukihimeError::NotFound),
        429 => {
            let retry_after = retry_after_delay_ms(&response.headers);
            defer_api_rate_limit(path, retry_after);
            Err(TsukihimeError::RateLimited(
                retry_after.map(retry_after_seconds_from_ms),
            ))
        }
        status => Err(TsukihimeError::http_status(
            status,
            format!(
                "Tsukihime API returned {}",
                scryer_plugin_pdk::json::describe_answer(
                    status,
                    scryer_plugin_pdk::json::content_type(&response.headers),
                    response.body.len()
                )
            ),
        )),
    }
}

async fn http_get(url: &str) -> Result<TsukihimeHttpResponse, TsukihimeError> {
    let response = component::http(PluginHttpRequest {
        url: url.to_string(),
        method: Some("GET".to_string()),
        headers: BTreeMap::from([
            ("Accept".to_string(), "application/json".to_string()),
            ("User-Agent".to_string(), DEFAULT_USER_AGENT.to_string()),
        ]),
        body: Vec::new(),
    })
    .await
    .map_err(|error| unreachable_service(&error))?;
    Ok(TsukihimeHttpResponse {
        status: response.status,
        headers: response.headers,
        body: response.body,
    })
}

/// A request that got no answer.
fn unreachable_service(error: &impl fmt::Debug) -> TsukihimeError {
    TsukihimeError::failed(
        PluginErrorCode::UpstreamUnavailable,
        "Tsukihime could not be reached",
        format!("Tsukihime request failed: {error:?}"),
    )
}

/// An NZB the host did not hand over, by the host's own cause.
fn not_fetched(error: HeldHttpError) -> TsukihimeError {
    let code = scryer_plugin_pdk::error::plugin_error_from(&error.into()).code;
    let public = if code == PluginErrorCode::UpstreamUnavailable {
        "Tsukihime could not be reached"
    } else {
        "the NZB could not be fetched from Tsukihime"
    };
    TsukihimeError::failed(
        code,
        public,
        format!("Tsukihime NZB download failed: {error}"),
    )
}

async fn reserve_api_request(path: &str) -> Result<(), TsukihimeError> {
    component::CooldownGate::new(API_COOLDOWN_STATE_KEY)
        .wait()
        .await
        .map_err(|wait| {
            TsukihimeError::RateLimited(Some(retry_after_seconds_from_ms(wait.retry_after_ms)))
        })?;
    let is_search = is_search_torrents_path(path);
    if is_search {
        component::CooldownGate::new(SEARCH_COOLDOWN_STATE_KEY)
            .wait()
            .await
            .map_err(|wait| {
                TsukihimeError::RateLimited(Some(retry_after_seconds_from_ms(wait.retry_after_ms)))
            })?;
    }

    let quota = if is_search {
        component::WindowQuota::new(
            SEARCH_RATE_LIMIT_STATE_KEY,
            SEARCH_RATE_LIMIT_PER_MINUTE,
            RATE_LIMIT_WINDOW_MS,
        )
    } else {
        component::WindowQuota::new(
            API_RATE_LIMIT_STATE_KEY,
            API_RATE_LIMIT_PER_MINUTE,
            RATE_LIMIT_WINDOW_MS,
        )
    };
    quota.reserve(1).map_err(|error| {
        TsukihimeError::RateLimited(Some(retry_after_seconds_from_ms(error.retry_after_ms)))
    })?;
    component::StartRateGate::new(REQUEST_START_STATE_KEY, 1, 1_000)
        .acquire()
        .await
        .map_err(|wait| {
            TsukihimeError::RateLimited(Some(retry_after_seconds_from_ms(wait.retry_after_ms)))
        })?;
    Ok(())
}

fn defer_rate_limit_from_headers(path: &str, headers: &BTreeMap<String, String>) {
    defer_api_rate_limit(
        path,
        retry_after_from_remaining_headers(headers, component::wall_now_ms()),
    );
}

fn defer_api_rate_limit(path: &str, retry_after_ms: Option<u64>) {
    let Some(retry_after_ms) = retry_after_ms.filter(|duration| *duration > 0) else {
        return;
    };
    component::CooldownGate::new(API_COOLDOWN_STATE_KEY).defer_for(retry_after_ms);
    if is_search_torrents_path(path) {
        component::CooldownGate::new(SEARCH_COOLDOWN_STATE_KEY).defer_for(retry_after_ms);
    }
}

fn is_search_torrents_path(path: &str) -> bool {
    path.trim_start_matches('/')
        .split('?')
        .next()
        .is_some_and(|endpoint| endpoint == "search/torrents")
}

fn retry_after_delay_ms(headers: &BTreeMap<String, String>) -> Option<u64> {
    header_value(headers, "Retry-After")
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map(|seconds| seconds.saturating_mul(1_000))
        .or_else(|| retry_after_from_remaining_headers(headers, component::wall_now_ms()))
}

fn retry_after_from_remaining_headers(
    headers: &BTreeMap<String, String>,
    wall_now_ms: u64,
) -> Option<u64> {
    let remaining = header_value(headers, "X-RateLimit-Remaining")?
        .trim()
        .parse::<i64>()
        .ok()?;
    if remaining > 0 {
        return None;
    }
    let reset = header_value(headers, "X-RateLimit-Reset")?
        .trim()
        .parse::<u64>()
        .ok()?;
    let delay_ms = if reset >= 1_000_000_000_000 {
        reset.saturating_sub(wall_now_ms)
    } else if reset >= 1_000_000_000 {
        reset.saturating_mul(1_000).saturating_sub(wall_now_ms)
    } else {
        reset.saturating_mul(1_000)
    };
    (delay_ms > 0).then_some(delay_ms)
}

fn retry_after_seconds_from_ms(duration_ms: u64) -> i64 {
    duration_ms.div_ceil(1_000).min(i64::MAX as u64) as i64
}

fn header_value<'a>(headers: &'a BTreeMap<String, String>, name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

#[derive(Debug)]
enum TsukihimeError {
    /// A classified failure: the code and neutral sentence the host shows,
    /// plus the raw detail kept for the debug log.
    Failed {
        code: PluginErrorCode,
        public: String,
        detail: String,
    },
    NotFound,
    RateLimited(Option<i64>),
    /// Paging stopped before it finished; the rows read were pushed.
    Incomplete {
        reason: IndexerSearchIncompleteReason,
        retry_after_seconds: Option<i64>,
        detail: String,
    },
    /// The row sink takes no more releases.
    RowsEnded(RowSinkError),
}

impl From<RowSinkError> for TsukihimeError {
    fn from(ended: RowSinkError) -> Self {
        Self::RowsEnded(ended)
    }
}

impl fmt::Display for TsukihimeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Failed { detail, .. } => formatter.write_str(detail),
            Self::NotFound => formatter.write_str("Tsukihime API resource was not found"),
            Self::RateLimited(Some(seconds)) => {
                write!(
                    formatter,
                    "Tsukihime API rate limited; retry after {seconds}s"
                )
            }
            Self::RateLimited(None) => formatter.write_str("Tsukihime API rate limited"),
            Self::Incomplete { detail, .. } => formatter.write_str(detail),
            Self::RowsEnded(ended) => ended.fmt(formatter),
        }
    }
}

impl TsukihimeError {
    fn failed(code: PluginErrorCode, public: impl Into<String>, detail: impl Into<String>) -> Self {
        Self::Failed {
            code,
            public: public.into(),
            detail: detail.into(),
        }
    }

    /// An unexpected HTTP status: 401/403 is a refusal, 5xx an outage, and
    /// anything else a failure the host may retry.
    fn http_status(status: u16, detail: String) -> Self {
        let (code, public) = match status {
            401 | 403 => (PluginErrorCode::AuthFailed, "Tsukihime refused the request"),
            500..=599 => (
                PluginErrorCode::UpstreamUnavailable,
                "Tsukihime is temporarily unavailable",
            ),
            _ => (
                PluginErrorCode::Temporary,
                "Tsukihime answered with an unexpected status",
            ),
        };
        Self::failed(code, public, detail)
    }

    fn into_plugin_error(self) -> Error {
        match self {
            Self::Failed {
                code,
                public,
                detail,
            } => plugin_error(code, public).debug(detail).into_error(),
            Self::NotFound => plugin_error(
                codes::ENDPOINT_NOT_FOUND,
                "the Tsukihime API endpoint was not found",
            )
            .into_error(),
            Self::RateLimited(retry_after_seconds) => with_retry_after(
                plugin_error(
                    PluginErrorCode::RateLimited,
                    "Tsukihime is rate limiting requests",
                ),
                retry_after_seconds,
            )
            .into_error(),
            Self::Incomplete {
                reason,
                retry_after_seconds,
                detail,
            } => partial_results_error(reason, retry_after_seconds, detail).into_error(),
            Self::RowsEnded(ended) => ended.into(),
        }
    }
}

struct TsukihimeHttpResponse {
    status: u16,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

#[derive(Clone)]
struct TsukihimeConfig {
    base_url: String,
    max_results: usize,
    include_adult: bool,
}

impl TsukihimeConfig {
    fn from_host() -> Self {
        Self {
            base_url: config_value("base_url").unwrap_or_else(|| DEFAULT_BASE_URL.to_string()),
            max_results: config_usize("max_results", DEFAULT_MAX_RESULTS),
            include_adult: config_bool("include_adult", false),
        }
    }

    fn limit_for_request(&self, request_limit: usize) -> usize {
        let requested = if request_limit == 0 {
            self.max_results
        } else {
            request_limit.min(self.max_results)
        };
        requested.clamp(1, API_MAX_RESULTS)
    }
}

/// One page of torrents, still in the body they arrived in.
#[derive(Debug, Deserialize)]
struct TorrentPage<'a> {
    #[serde(borrow, default)]
    results: Elements<'a, Torrent>,
    #[serde(default)]
    anime: Option<Anime>,
}

impl<'a> TorrentPage<'a> {
    /// The torrents in order, each decoded when it is asked for. One that does
    /// not decode fails with the error of its page.
    fn torrents(
        &self,
        body: &'a Document<'_>,
    ) -> impl Iterator<Item = Result<Torrent, TsukihimeError>> + use<'a> {
        self.results.iter().map(move |torrent| {
            torrent.map_err(|_| unreadable_answer(&body.refusal::<TorrentPage<'a>>()))
        })
    }
}

#[derive(Debug, Deserialize)]
struct Torrent {
    id: i64,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    has_nzb: Option<i64>,
    #[serde(default)]
    main_source: Option<i64>,
    #[serde(default)]
    nyaa_id: Option<i64>,
    #[serde(default)]
    sukebei_id: Option<i64>,
    #[serde(default)]
    nekobt_id: Option<i64>,
    #[serde(default)]
    tt_id: Option<i64>,
    name: String,
    #[serde(default)]
    btih: Option<String>,
    #[serde(default)]
    is_adult: Option<i64>,
    #[serde(default)]
    totalsize: Option<i64>,
    #[serde(default)]
    filecount: Option<i64>,
    #[serde(default)]
    audiolangs: Vec<String>,
    #[serde(default)]
    sublangs: Vec<String>,
    #[serde(default)]
    episode_no: Option<i64>,
    #[serde(default)]
    source_date: Option<i64>,
    #[serde(default)]
    added_date: Option<i64>,
    #[serde(default)]
    anime: Option<Anime>,
    #[serde(default)]
    group: Option<Group>,
}

#[derive(Clone, Debug, Deserialize)]
struct Anime {
    id: i64,
    title: String,
    #[serde(default)]
    english_title: Option<String>,
    #[serde(default)]
    anilist: Option<i64>,
    #[serde(default)]
    mal: Option<i64>,
    #[serde(default)]
    anidb: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct Group {
    id: i64,
    name: String,
    #[serde(default)]
    is_fansub: Option<i64>,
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

fn config_value(key: &str) -> Option<String> {
    config::get(key)
        .ok()
        .flatten()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn config_bool(key: &str, default: bool) -> bool {
    config_value(key)
        .and_then(|value| match value.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => Some(true),
            "false" | "0" | "no" | "off" => Some(false),
            _ => None,
        })
        .unwrap_or(default)
}

fn config_usize(key: &str, default: usize) -> usize {
    config_value(key)
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(default)
}

fn url_encode(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                output.push(byte as char)
            }
            _ => output.push_str(&format!("%{byte:02X}")),
        }
    }
    output
}

fn format_unix_timestamp(seconds: i64) -> String {
    let days = seconds.div_euclid(86_400);
    let seconds_of_day = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = seconds_of_day / 3_600;
    let minute = (seconds_of_day % 3_600) / 60;
    let second = seconds_of_day % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = if days >= 0 { days } else { days - 146_096 } / 146_097;
    let day_of_era = days - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = month_prime + if month_prime < 10 { 3 } else { -9 };
    let year = year + if month <= 2 { 1 } else { 0 };
    (year, month, day)
}

scryer_indexer_v1_3_component_main!(
    descriptor = build_descriptor,
    search_rows = search,
    action = action,
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_nzb_that_was_not_fetched_keeps_the_host_s_cause() {
        for (cause, expected) in [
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
            let TsukihimeError::Failed { code, .. } = not_fetched(cause) else {
                panic!("{cause:?} is not a classified failure");
            };
            assert_eq!(code, expected, "{cause:?}");
        }
    }

    #[test]
    fn descriptor_exposes_kind_api_limits_and_anime_ids() {
        let descriptor = build_descriptor();
        assert_eq!(descriptor.id, "tsukihime-indexer");
        let ProviderDescriptor::Indexer(indexer) = descriptor.provider else {
            panic!("expected indexer descriptor");
        };

        assert_eq!(indexer.provider_type, "tsukihime");
        assert_eq!(indexer.source_kind, IndexerSourceKind::Generic);
        assert_eq!(indexer.rate_limit_seconds, Some(2));
        assert_eq!(
            indexer.capabilities.protocols,
            vec![
                IndexerProtocol::Mixed,
                IndexerProtocol::Torrent,
                IndexerProtocol::Usenet
            ]
        );
        assert_eq!(
            indexer.capabilities.supported_ids.get("anime"),
            Some(&vec![
                "anidb_id".to_string(),
                "anilist_id".to_string(),
                "mal_id".to_string()
            ])
        );
        assert!(
            indexer
                .capabilities
                .search_inputs
                .contains(&IndexerSearchInput::TextQuery)
        );
        assert_eq!(
            indexer.allowed_hosts,
            vec![
                "api.tsukihime.org".to_string(),
                "storage.tsukihime.org".to_string()
            ]
        );
    }

    const SYNTHETIC_NZB: &[u8] = br#"<?xml version="1.0" encoding="UTF-8"?>
<nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">
  <file poster="poster@example.invalid" date="1700000000" subject="Synthetic Show 01 [1080p].mkv">
    <groups><group>alt.binaries.example</group></groups>
    <segments><segment bytes="1024" number="1">part1@example.invalid</segment></segments>
  </file>
</nzb>
"#;

    fn gzip(bytes: &[u8]) -> Vec<u8> {
        use std::io::Write;
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    }

    fn held(bytes: &[u8]) -> HeldPayload {
        canned_host::answer(&[], 200, "");
        HeldPayload::from_bytes(bytes).unwrap()
    }

    /// The NZB in `body`, as Scryer takes it.
    fn read(body: &[u8], max_bytes: usize) -> Result<Vec<u8>, NzbBodyError> {
        let nzb = read_nzb(held(body), max_bytes as u64)?;
        Ok(nzb.read_all(max_bytes).unwrap())
    }

    #[test]
    fn a_gzip_nzb_is_inflated() {
        assert_eq!(read(&gzip(SYNTHETIC_NZB), 4096).unwrap(), SYNTHETIC_NZB);
    }

    #[test]
    fn a_plain_nzb_passes_through() {
        assert_eq!(read(SYNTHETIC_NZB, 4096).unwrap(), SYNTHETIC_NZB);

        let with_bom_and_space = [b"\xEF\xBB\xBF \n".as_slice(), SYNTHETIC_NZB].concat();
        assert_eq!(read(&with_bom_and_space, 4096).unwrap(), with_bom_and_space);
    }

    #[test]
    fn an_nzb_over_the_limit_is_refused() {
        let limit = SYNTHETIC_NZB.len() - 1;
        let too_large = Err(NzbBodyError::TooLarge {
            max_bytes: limit as u64,
        });
        assert_eq!(read(&gzip(SYNTHETIC_NZB), limit), too_large);
        assert_eq!(read(SYNTHETIC_NZB, limit), too_large);
        assert!(read(&gzip(SYNTHETIC_NZB), SYNTHETIC_NZB.len()).is_ok());
    }

    #[test]
    fn corrupt_gzip_and_non_xml_are_refused() {
        let detail = |body: &[u8]| match read(body, 4096).unwrap_err() {
            NzbBodyError::Unreadable(detail) => detail,
            error => panic!("an unreadable body expected, not {error:?}"),
        };
        let mut truncated = gzip(SYNTHETIC_NZB);
        truncated.truncate(truncated.len() / 2);
        assert!(detail(&truncated).contains("not valid gzip"));

        for body in [
            b"{\"error\":\"nope\"}".to_vec(),
            gzip(b"PK\x03\x04binary"),
            gzip(b""),
            Vec::new(),
        ] {
            assert!(detail(&body).contains("neither"));
        }
    }

    #[test]
    fn a_large_nzb_is_inflated_whole() {
        let mut nzb = SYNTHETIC_NZB.to_vec();
        while nzb.len() < 24 * 1024 * 1024 {
            nzb.extend_from_slice(SYNTHETIC_NZB);
        }
        let compressed = gzip(&nzb);
        let size = nzb.len() as u64;
        let mut inflated = Vec::new();
        inflate(compressed.as_slice(), &mut inflated, size).unwrap();
        assert!(inflated == nzb, "the NZB changed");
        assert_eq!(
            inflate(compressed.as_slice(), &mut io::sink(), size - 1),
            Err(NzbBodyError::TooLarge {
                max_bytes: size - 1
            })
        );
    }

    #[test]
    #[ignore = "reports a measurement"]
    fn measure_inflating_an_nzb() {
        let nzb = SYNTHETIC_NZB.repeat(24 * 1024 * 1024 / SYNTHETIC_NZB.len());
        let compressed = gzip(&nzb);
        let (result, peak, _) = scryer_plugin_measure::measure_once(|| {
            inflate(compressed.as_slice(), &mut io::sink(), nzb.len() as u64)
        });
        assert_eq!(result, Ok(()));
        println!("inflating an NZB of {} B: peak_heap={peak} B", nzb.len());
    }

    #[test]
    fn grab_accepts_only_tsukihime_nzb_storage_urls() {
        assert_eq!(
            grab_url(
                &serde_json::json!({"url": " https://storage.tsukihime.org/nzbs/1/a.nzb.gz "})
            )
            .unwrap(),
            "https://storage.tsukihime.org/nzbs/1/a.nzb.gz"
        );
        assert_eq!(
            grab_url(&serde_json::json!(
                "https://storage.tsukihime.org/nzbs/1/a.nzb.gz"
            ))
            .unwrap(),
            "https://storage.tsukihime.org/nzbs/1/a.nzb.gz"
        );
        assert!(grab_url(&serde_json::json!({"url": "  "})).is_err());
        assert!(grab_url(&serde_json::json!(42)).is_err());

        assert!(is_nzb_storage_url(
            "https://storage.tsukihime.org/nzbs/7/Synthetic%20Show.nzb.gz"
        ));
        assert!(!is_nzb_storage_url("https://storage.tsukihime.org/nzbs/"));
        assert!(!is_nzb_storage_url(
            "https://nyaa.example/download/7.torrent"
        ));
        assert!(!is_nzb_storage_url("magnet:?xt=urn:btih:00"));
        assert!(!is_nzb_storage_url(
            "https://storage.tsukihime.org.example/nzbs/7/a.nzb.gz"
        ));
        assert!(!is_nzb_storage_url(
            "http://storage.tsukihime.org/nzbs/7/a.nzb.gz"
        ));
    }

    #[test]
    fn grab_file_name_comes_from_the_storage_url() {
        let torrent: Torrent =
            serde_json::from_str(r#"{"id": 7, "name": "[Group] Synthetic Show - 01 [1080p]"}"#)
                .unwrap();
        assert_eq!(
            nzb_file_name(&nzb_download_url(&torrent)),
            "[Group] Synthetic Show - 01 [1080p].nzb"
        );
        assert_eq!(
            nzb_file_name("https://storage.tsukihime.org/nzbs/7/a%22b%2Fc.nzb.gz?x=1"),
            "a_b_c.nzb"
        );
        assert_eq!(
            nzb_file_name("https://storage.tsukihime.org/nzbs/7/"),
            "tsukihime.nzb"
        );
    }

    #[test]
    fn torrent_fixture_maps_to_magnet_download_and_external_ids() {
        let body = Document::from_text(
            r#"{
                "results": [{
                    "id": 10062,
                    "state": "completed",
                    "has_nzb": 1,
                    "main_source": 1,
                    "nyaa_id": 2127842,
                    "name": "[Feibanyama] Wistoria Wand and Sword S02E12 [BILIBILI WebRip 2160p NVENC AAC Multi-Subs]",
                    "btih": "8139954265daaedac6e24aef7ef4034b59b1b91e",
                    "is_adult": 0,
                    "totalsize": 1130485424,
                    "filecount": 1,
                    "audiolangs": ["ja"],
                    "sublangs": ["zh-Hans", "en"],
                    "episode_no": 12,
                    "source_date": 1783111465,
                    "anime": {"id": 75, "title": "Tsue to Tsurugi no Wistoria Season 2", "anilist": 182300, "mal": 59983, "anidb": 18889},
                    "group": {"id": 6, "name": "Feibanyama", "is_fansub": 0}
                }]
            }"#,
        );
        let page: TorrentPage<'_> = body.read().expect("fixture parses");
        let torrent = page
            .torrents(&body)
            .next()
            .unwrap()
            .expect("torrent parses");
        let results = torrent_to_search_results(&torrent, None);
        assert_eq!(results.len(), 2);

        let result = &results[0];
        let nzb = &results[1];

        assert_eq!(
            result.download_url.as_deref(),
            Some("https://nyaa.si/download/2127842.torrent")
        );
        assert_eq!(
            result.info_hash_v1.as_deref(),
            Some("8139954265daaedac6e24aef7ef4034b59b1b91e")
        );
        assert!(
            result
                .magnet_url
                .as_deref()
                .unwrap()
                .starts_with("magnet:?xt=urn:btih:8139954265daaedac6e24aef7ef4034b59b1b91e&dn=")
        );
        assert_eq!(
            result.external_ids.get("anidb_id").map(String::as_str),
            Some("18889")
        );
        assert_eq!(
            result.subtitles,
            vec!["zh-Hans".to_string(), "en".to_string()]
        );
        assert_eq!(result.source_kind, Some(IndexerSourceKind::Torrent));
        assert_eq!(result.protocol, Some(IndexerProtocol::Torrent));
        assert_eq!(
            result
                .provider_extra
                .get("download_kind")
                .and_then(|value| value.as_str()),
            Some("torrent")
        );

        assert_eq!(
            nzb.download_url.as_deref(),
            Some(
                "https://storage.tsukihime.org/nzbs/10062/%5BFeibanyama%5D%20Wistoria%20Wand%20and%20Sword%20S02E12%20%5BBILIBILI%20WebRip%202160p%20NVENC%20AAC%20Multi-Subs%5D.nzb.gz"
            )
        );
        assert_eq!(nzb.source_kind, Some(IndexerSourceKind::Usenet));
        assert_eq!(nzb.protocol, Some(IndexerProtocol::Usenet));
        assert_eq!(nzb.guid.as_deref(), Some("tsukihime-10062-nzb"));
        assert_eq!(
            nzb.provider_extra
                .get("download_kind")
                .and_then(|value| value.as_str()),
            Some("nzb")
        );
    }

    #[test]
    fn one_character_search_is_not_sent_to_api() {
        let request = SearchRequest {
            query: "a".to_string(),
            ..SearchRequest::default()
        };

        assert_eq!(search_query(&request), "a");
        assert!(search_query(&request).chars().count() < 2);
    }

    #[test]
    fn component_rate_policy_keeps_the_provider_minute_budgets() {
        assert_eq!(RATE_LIMIT_WINDOW_MS, 60_000);
        assert_eq!(API_RATE_LIMIT_PER_MINUTE, 60);
        assert_eq!(SEARCH_RATE_LIMIT_PER_MINUTE, 25);
    }

    #[test]
    fn rate_limited_searches_return_typed_deferred_error() {
        let error = rate_limited_error(Some(17)).build();

        assert_eq!(error.code, PluginErrorCode::UpstreamUnavailable);
        assert_eq!(error.retry_after_seconds, Some(17));
        assert!(matches!(
            error.details,
            Some(PluginErrorDetails::IndexerSearch(
                IndexerSearchPluginError::Deferred {
                    reason: IndexerSearchIncompleteReason::RateLimited,
                    retry_after_seconds: Some(17),
                }
            ))
        ));
    }

    #[test]
    fn search_torrent_requests_use_dedicated_lower_budget() {
        assert!(is_search_torrents_path("search/torrents?q=wistoria"));
        assert!(is_search_torrents_path("/search/torrents?limit=50"));
        assert!(!is_search_torrents_path("torrents?limit=50"));
        assert_eq!(SEARCH_RATE_LIMIT_PER_MINUTE, 25);
    }

    #[test]
    fn rate_limit_headers_are_case_insensitive() {
        let mut headers = BTreeMap::new();
        headers.insert("x-ratelimit-remaining".to_string(), "0".to_string());
        headers.insert("X-RateLimit-Reset".to_string(), "12".to_string());
        headers.insert("retry-after".to_string(), "9".to_string());

        assert_eq!(retry_after_delay_ms(&headers), Some(9_000));
        assert_eq!(
            retry_after_from_remaining_headers(&headers, 100_000),
            Some(12_000)
        );
    }

    #[test]
    fn timestamp_formatter_outputs_rfc3339_utc() {
        assert_eq!(format_unix_timestamp(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_unix_timestamp(1_783_111_465), "2026-07-03T20:44:25Z");
    }

    const MARKER_TIME: &str = "2026-03-01T12:00:00Z";
    const MARKER_UNIX: i64 = 1_772_366_400;

    fn synthetic_torrent(id: i64, source_date: i64) -> Torrent {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "state": "completed",
            "name": format!("[SyntheticGroup] Example Show - {id:03} [1080p]"),
            "is_adult": 0,
            "source_date": source_date,
        }))
        .expect("synthetic torrent parses")
    }

    /// A full page of `CATCH_UP_PAGE_SIZE` torrents, newest first, with ids
    /// counting down from `first_id` and every release after `newest_after`.
    fn full_page(first_id: i64, newest_after: i64) -> Vec<Torrent> {
        (0..CATCH_UP_PAGE_SIZE as i64)
            .map(|index| synthetic_torrent(first_id - index, newest_after + 10_000 - index))
            .collect()
    }

    fn recent_request(marker: Option<PluginRssCatchUp>) -> SearchRequest {
        SearchRequest {
            rss_catch_up: marker,
            ..SearchRequest::default()
        }
    }

    fn marker(identity: Option<&str>) -> PluginRssCatchUp {
        PluginRssCatchUp {
            last_seen_published_at: MARKER_TIME.to_string(),
            last_seen_identity: identity.map(str::to_string),
        }
    }

    /// A pager and the rows it gave.
    struct Poll {
        pager: CatchUpPager,
        rows: Vec<SearchResult>,
    }

    impl Poll {
        fn accept(&mut self, page: Vec<Torrent>) -> CatchUpStep {
            for torrent in &page {
                self.rows.extend(self.pager.see(torrent));
            }
            self.pager.finish_page()
        }
    }

    fn pager(identity: Option<&str>) -> Poll {
        let pager = catch_up_pager(&recent_request(Some(marker(identity))), false)
            .expect("a recent poll with a marker pages");
        Poll {
            pager,
            rows: Vec::new(),
        }
    }

    fn result_guids(poll: &Poll) -> Vec<String> {
        poll.rows
            .iter()
            .filter_map(|result| result.guid.clone())
            .collect()
    }

    #[test]
    fn a_recent_poll_without_a_marker_reads_one_page_as_before() {
        assert!(catch_up_pager(&recent_request(None), false).is_none());
        assert_eq!(
            recent_torrents_path(50, 0),
            "torrents?limit=50&offset=0&sort_by=source_date&order=desc"
        );
    }

    #[test]
    fn a_marker_on_a_text_search_is_ignored() {
        let request = SearchRequest {
            query: "Example Show".to_string(),
            ..recent_request(Some(marker(None)))
        };
        assert!(catch_up_pager(&request, false).is_none());
    }

    #[test]
    fn an_unreadable_marker_time_keeps_the_single_page_poll() {
        let request = recent_request(Some(PluginRssCatchUp {
            last_seen_published_at: "yesterday".to_string(),
            last_seen_identity: None,
        }));
        assert!(catch_up_pager(&request, false).is_none());
    }

    #[test]
    fn catch_up_pages_until_a_page_holds_the_last_seen_release() {
        let mut pager = pager(Some("tsukihime-850"));

        assert_eq!(
            pager.accept(full_page(1_000, MARKER_UNIX)),
            CatchUpStep::NextPage {
                offset: CATCH_UP_PAGE_SIZE
            }
        );
        // The marker sits mid-page; everything on the page is still newer by
        // time, so only the identity ends the run.
        assert_eq!(
            pager.accept(full_page(900, MARKER_UNIX)),
            CatchUpStep::CaughtUp
        );

        let guids = result_guids(&pager);
        assert_eq!(guids.len(), 2 * CATCH_UP_PAGE_SIZE);
        assert_eq!(guids.first().map(String::as_str), Some("tsukihime-1000"));
        assert!(guids.contains(&"tsukihime-850".to_string()));
    }

    #[test]
    fn the_usenet_mirror_guid_also_names_the_last_seen_release() {
        let mut pager = pager(Some("tsukihime-990-nzb"));
        let mut page = full_page(1_000, MARKER_UNIX);
        page[10].has_nzb = Some(1);
        assert_eq!(pager.accept(page), CatchUpStep::CaughtUp);
    }

    #[test]
    fn catch_up_stops_once_a_page_reaches_back_past_the_marker_time() {
        let mut pager = pager(None);
        let mut page = full_page(1_000, MARKER_UNIX);
        page.last_mut().expect("full page").source_date = Some(MARKER_UNIX - 1);
        assert_eq!(pager.accept(page), CatchUpStep::CaughtUp);
    }

    #[test]
    fn a_release_published_exactly_at_the_marker_time_does_not_end_the_run() {
        let mut pager = pager(None);
        let mut page = full_page(1_000, MARKER_UNIX);
        page.last_mut().expect("full page").source_date = Some(MARKER_UNIX);
        assert_eq!(
            pager.accept(page),
            CatchUpStep::NextPage {
                offset: CATCH_UP_PAGE_SIZE
            }
        );
    }

    #[test]
    fn a_short_or_empty_page_ends_the_run() {
        let mut short = pager(Some("tsukihime-1"));
        let mut page = full_page(1_000, MARKER_UNIX);
        page.truncate(3);
        assert_eq!(short.accept(page), CatchUpStep::CaughtUp);
        assert_eq!(result_guids(&short).len(), 3);

        let mut empty = pager(Some("tsukihime-1"));
        assert_eq!(empty.accept(Vec::new()), CatchUpStep::CaughtUp);
        assert!(empty.rows.is_empty());
    }

    #[test]
    fn catch_up_reports_the_ceiling_when_the_marker_is_never_reached() {
        let mut pager = pager(Some("tsukihime-1"));
        let mut offsets = Vec::new();
        let mut first_id = 100_000;
        let step = loop {
            match pager.accept(full_page(first_id, MARKER_UNIX)) {
                CatchUpStep::NextPage { offset } => offsets.push(offset),
                other => break other,
            }
            first_id -= CATCH_UP_PAGE_SIZE as i64;
        };

        assert_eq!(step, CatchUpStep::CeilingReached);
        let pages = CATCH_UP_MAX_TORRENTS / CATCH_UP_PAGE_SIZE;
        assert_eq!(pager.pager.pages, pages);
        assert_eq!(
            offsets,
            (1..pages)
                .map(|page| page * CATCH_UP_PAGE_SIZE)
                .collect::<Vec<_>>()
        );
        assert_eq!(
            pager.rows.len(),
            CATCH_UP_MAX_TORRENTS,
            "partial results are kept"
        );
    }

    #[test]
    fn releases_repeated_by_a_shifted_offset_are_reported_once() {
        let mut pager = pager(Some("tsukihime-850"));
        assert!(matches!(
            pager.accept(full_page(1_000, MARKER_UNIX)),
            CatchUpStep::NextPage { .. }
        ));
        // New releases arrived between requests, so the second page starts
        // five releases before where the first one ended.
        assert_eq!(
            pager.accept(full_page(905, MARKER_UNIX)),
            CatchUpStep::CaughtUp
        );

        let guids = result_guids(&pager);
        let unique: HashSet<&String> = guids.iter().collect();
        assert_eq!(unique.len(), guids.len());
        assert_eq!(guids.len(), 2 * CATCH_UP_PAGE_SIZE - 5);
    }

    #[test]
    fn filtered_releases_still_count_toward_reaching_the_marker() {
        let mut pager = pager(Some("tsukihime-995"));
        let mut page = full_page(1_000, MARKER_UNIX);
        page[5].is_adult = Some(1);
        assert_eq!(pager.accept(page), CatchUpStep::CaughtUp);
        assert!(
            !result_guids(&pager).contains(&"tsukihime-995".to_string()),
            "include_adult still applies to what is returned"
        );
    }

    #[test]
    fn a_failure_on_the_first_page_is_reported_as_before() {
        let pager = pager(None);
        assert!(matches!(
            pager
                .pager
                .interrupted(TsukihimeError::RateLimited(Some(30))),
            TsukihimeError::RateLimited(Some(30))
        ));
    }

    #[test]
    fn a_failure_after_the_first_page_keeps_the_pages_already_read() {
        let mut pager = pager(Some("tsukihime-1"));
        pager.accept(full_page(1_000, MARKER_UNIX));

        let TsukihimeError::Incomplete {
            reason,
            retry_after_seconds,
            ..
        } = pager
            .pager
            .interrupted(TsukihimeError::RateLimited(Some(30)))
        else {
            panic!("expected partial results");
        };
        assert_eq!(reason, IndexerSearchIncompleteReason::RateLimited);
        assert_eq!(retry_after_seconds, Some(30));
        assert_eq!(pager.rows.len(), CATCH_UP_PAGE_SIZE);

        let TsukihimeError::Incomplete { reason, .. } = pager
            .pager
            .interrupted(TsukihimeError::http_status(502, "HTTP 502".to_string()))
        else {
            panic!("expected partial results");
        };
        assert_eq!(reason, IndexerSearchIncompleteReason::UpstreamFailure);
    }

    #[test]
    fn the_page_ceiling_is_reported_as_typed_partial_results() {
        let error = partial_results_error(
            IndexerSearchIncompleteReason::PageCeilingReached,
            None,
            "ceiling".to_string(),
        )
        .build();
        assert_eq!(error.code, PluginErrorCode::UpstreamUnavailable);
        let Some(PluginErrorDetails::IndexerSearch(IndexerSearchPluginError::PartialResults {
            response,
            reason,
            ..
        })) = error.details
        else {
            panic!("expected typed partial results");
        };
        assert_eq!(reason, IndexerSearchIncompleteReason::PageCeilingReached);
        assert!(response.results.is_empty(), "the rows were pushed");
    }

    #[test]
    fn rfc3339_marker_times_parse_to_unix_seconds() {
        assert_eq!(parse_rfc3339_unix(MARKER_TIME), Some(MARKER_UNIX));
        assert_eq!(
            parse_rfc3339_unix("2026-03-01T13:30:00+01:30"),
            Some(MARKER_UNIX)
        );
        assert_eq!(
            parse_rfc3339_unix("2026-03-01T07:00:00.250-05:00"),
            Some(MARKER_UNIX)
        );
        assert_eq!(parse_rfc3339_unix("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            parse_rfc3339_unix(&format_unix_timestamp(1_783_111_465)),
            Some(1_783_111_465)
        );
        assert_eq!(parse_rfc3339_unix("2026-03-01T12:00:00"), None);
        assert_eq!(parse_rfc3339_unix("2026-13-01T12:00:00Z"), None);
    }

    #[test]
    fn adult_and_incomplete_releases_are_filtered_by_default() {
        let mut torrent: Torrent = serde_json::from_str(
            r#"{"id": 1, "state": "processing", "name": "Example", "is_adult": 0}"#,
        )
        .expect("torrent parses");
        assert!(!include_torrent(&torrent, false));

        torrent.state = Some("completed".to_string());
        torrent.is_adult = Some(1);
        assert!(!include_torrent(&torrent, false));
        assert!(include_torrent(&torrent, true));
    }

    /// A host that answers every HTTP request on this thread with one canned
    /// response, so a handler runs end to end without a network.
    mod canned_host {
        use std::cell::RefCell;
        use std::collections::HashMap;
        use std::future::Future;
        use std::pin::Pin;
        use std::task::{Context, Poll, Waker};

        use scryer_plugin_pdk::held::{
            HeldError, HeldHost, HeldHttpError, HeldHttpHost, HostHttpRequest, HostHttpResponse,
            install_held_host, install_held_http_host,
        };
        use scryer_plugin_pdk::runtime::{
            HostError, HostRuntime, PluginHttpFieldsResponse, PluginHttpRequest,
            install_host_runtime,
        };

        #[derive(Default)]
        struct Canned {
            active: bool,
            config: HashMap<String, String>,
            status: u16,
            body: Vec<u8>,
            /// What the host holds, by number.
            held: Vec<Vec<u8>>,
            /// Monotonic time; a sleep advances it by exactly its duration.
            now_ms: u64,
        }

        thread_local! {
            static CANNED: RefCell<Canned> = RefCell::new(Canned::default());
        }

        struct CannedHost;

        static HOST: CannedHost = CannedHost;

        impl HostRuntime for CannedHost {
            fn http_fields(
                &self,
                _request: PluginHttpRequest,
            ) -> Pin<Box<dyn Future<Output = Result<PluginHttpFieldsResponse, HostError>> + '_>>
            {
                Box::pin(async move {
                    CANNED.with(|canned| {
                        let canned = canned.borrow();
                        if !canned.active {
                            return Err(HostError::Transport);
                        }
                        Ok(PluginHttpFieldsResponse {
                            status: canned.status,
                            headers: Vec::new(),
                            body: canned.body.clone(),
                        })
                    })
                })
            }

            fn sleep(&self, duration_ms: u64) -> Pin<Box<dyn Future<Output = ()> + '_>> {
                CANNED.with(|canned| {
                    let mut canned = canned.borrow_mut();
                    canned.now_ms = canned.now_ms.saturating_add(duration_ms);
                });
                Box::pin(async {})
            }

            fn monotonic_now_ms(&self) -> u64 {
                CANNED.with(|canned| canned.borrow().now_ms)
            }

            fn operation_deadline_monotonic_ms(&self) -> u64 {
                u64::MAX
            }

            fn wall_now_ms(&self) -> u64 {
                0
            }

            fn config_get(&self, key: &str) -> Option<String> {
                CANNED.with(|canned| canned.borrow().config.get(key).cloned())
            }

            fn provider_profile_bytes(&self) -> Option<Vec<u8>> {
                None
            }

            fn state_get(&self, _key: &str) -> Option<Vec<u8>> {
                None
            }

            fn state_cas(
                &self,
                _key: &str,
                _expected: Option<&[u8]>,
                _replacement: Option<&[u8]>,
            ) -> bool {
                true
            }

            fn log(&self, _level: scryer_plugin_pdk::log::LogLevel, _message: &str) {}
        }

        /// The file the host holds under `number`.
        pub fn held(number: usize) -> Vec<u8> {
            CANNED.with(|canned| canned.borrow().held[number].clone())
        }

        fn with_held<T>(
            payload: u32,
            read: impl FnOnce(&mut Vec<u8>) -> T,
        ) -> Result<T, HeldError> {
            CANNED.with(|canned| {
                canned
                    .borrow_mut()
                    .held
                    .get_mut(payload as usize)
                    .map(read)
                    .ok_or(HeldError::UnknownPayload)
            })
        }

        fn hold(bytes: Vec<u8>) -> u32 {
            CANNED.with(|canned| {
                let held = &mut canned.borrow_mut().held;
                held.push(bytes);
                u32::try_from(held.len() - 1).unwrap()
            })
        }

        impl HeldHost for CannedHost {
            fn length(&self, payload: u32) -> Result<u64, HeldError> {
                with_held(payload, |bytes| bytes.len() as u64)
            }

            fn read(&self, payload: u32, offset: u64, length: u32) -> Result<Vec<u8>, HeldError> {
                with_held(payload, |bytes| {
                    let rest = bytes.get(offset as usize..).unwrap_or_default();
                    rest[..rest.len().min(length as usize)].to_vec()
                })
            }

            fn create(&self) -> Result<u32, HeldError> {
                Ok(hold(Vec::new()))
            }

            fn append(&self, payload: u32, bytes: &[u8]) -> Result<(), HeldError> {
                with_held(payload, |held| held.extend_from_slice(bytes))
            }

            fn release(&self, payload: u32) {
                let _ = with_held(payload, Vec::clear);
            }
        }

        impl HeldHttpHost for CannedHost {
            fn http(
                &self,
                request: HostHttpRequest,
            ) -> Pin<Box<dyn Future<Output = Result<HostHttpResponse, HeldHttpError>> + '_>>
            {
                let (status, body) =
                    CANNED.with(|canned| (canned.borrow().status, canned.borrow().body.clone()));
                let length = body.len() as u64;
                Box::pin(async move {
                    match request.max_response_bytes {
                        Some(limit) if length > limit => {
                            Err(HeldHttpError::ResponseTooLarge(limit))
                        }
                        _ => Ok(HostHttpResponse {
                            status,
                            headers: Vec::new(),
                            body: hold(body),
                            length,
                        }),
                    }
                })
            }
        }

        /// Answer every request on this thread with `status` and `body`, and
        /// serve `config` as the instance settings.
        pub fn answer(config: &[(&str, &str)], status: u16, body: impl AsRef<[u8]>) {
            let body = body.as_ref();
            install_host_runtime(&HOST);
            install_held_host(&HOST);
            install_held_http_host(&HOST);
            CANNED.with(|canned| {
                *canned.borrow_mut() = Canned {
                    active: true,
                    config: config
                        .iter()
                        .map(|(key, value)| (key.to_string(), value.to_string()))
                        .collect(),
                    status,
                    body: body.to_vec(),
                    held: Vec::new(),
                    now_ms: 1_000_000,
                }
            });
        }

        /// Drive `future` to completion; the canned host never suspends.
        pub fn run<T>(future: impl Future<Output = T>) -> T {
            let mut future = std::pin::pin!(future);
            match future
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
            {
                Poll::Ready(output) => output,
                Poll::Pending => panic!("the canned host never suspends"),
            }
        }
    }

    fn grab(url: &str) -> PluginError {
        let request = PluginActionRequest {
            action: "grab".to_string(),
            payload: serde_json::json!({ "url": url }),
        };
        let error = canned_host::run(action(request)).expect_err("the grab fails");
        scryer_plugin_pdk::error::plugin_error_from(&error)
    }

    /// The reply names the NZB, which stays on the host.
    #[test]
    fn a_grab_names_the_held_nzb() {
        let nzb = "<nzb>\u{e9}</nzb>";
        for (body, number) in [(nzb.as_bytes().to_vec(), 0), (gzip(nzb.as_bytes()), 1)] {
            canned_host::answer(&[], 200, body);
            let encoded = canned_host::run(component::dispatch_action(
                br#"{"action":"grab","payload":{"url":"https://storage.tsukihime.org/nzbs/Synthetic.Title.S01E01.nzb.gz"}}"#.to_vec(),
                action,
            ))
            .unwrap();
            assert_eq!(
                serde_json::from_slice::<Value>(&encoded).unwrap(),
                serde_json::json!({"ok": {"payload": {
                    "url": "https://storage.tsukihime.org/nzbs/Synthetic.Title.S01E01.nzb.gz",
                    "held_body": number,
                    "file_name": "Synthetic.Title.S01E01.nzb",
                    "content_type": "application/x-nzb",
                }}})
            );
            assert_eq!(canned_host::held(number), nzb.as_bytes());
        }
    }

    #[test]
    fn an_oversized_nzb_is_refused_with_the_limit() {
        let error = TsukihimeError::from(NzbBodyError::TooLarge {
            max_bytes: MAX_NZB_BYTES,
        });
        let error = scryer_plugin_pdk::error::plugin_error_from(&error.into_plugin_error());
        assert_eq!(error.code, PluginErrorCode::Permanent);
        assert_eq!(
            error.public_message,
            "The NZB is larger than the 128 MiB accepted"
        );
    }

    #[test]
    fn a_missing_nzb_is_item_not_found() {
        canned_host::answer(&[], 404, "");
        let error = grab("https://storage.tsukihime.org/nzbs/Synthetic.Title.S01E01.nzb.gz");
        assert_eq!(error.code, PluginErrorCode::from(codes::ITEM_NOT_FOUND));
    }

    #[test]
    fn an_unreadable_nzb_is_invalid_response() {
        canned_host::answer(&[], 200, "synthetic garbage");
        let error = grab("https://storage.tsukihime.org/nzbs/Synthetic.Title.S01E01.nzb.gz");
        assert_eq!(error.code, PluginErrorCode::from(codes::INVALID_RESPONSE));
        assert!(!error.public_message.contains("gzip"));
    }

    #[test]
    fn a_refused_nzb_download_is_auth_failed() {
        canned_host::answer(&[], 403, "");
        let error = grab("https://storage.tsukihime.org/nzbs/Synthetic.Title.S01E01.nzb.gz");
        assert_eq!(error.code, PluginErrorCode::AuthFailed);
    }

    #[test]
    fn an_unreadable_api_answer_is_invalid_response() {
        canned_host::answer(&[], 200, "<html>synthetic</html>");
        let request = SearchRequest {
            query: "Synthetic Title".to_string(),
            ..SearchRequest::default()
        };
        let error = canned_host::run(search(request, &mut RowSink::collecting()))
            .expect_err("the body is not JSON");
        let error = scryer_plugin_pdk::error::plugin_error_from(&error);
        assert_eq!(error.code, PluginErrorCode::from(codes::INVALID_RESPONSE));
    }

    #[test]
    fn rows_are_pushed_in_answer_order_up_to_the_limit() {
        canned_host::answer(
            &[],
            200,
            r#"{"results":[{"id":1,"name":"One","has_nzb":1},{"id":2,"name":"Two"},{"id":3,"name":"Three"}]}"#,
        );
        let request = SearchRequest {
            query: "Synthetic Title".to_string(),
            limit: 2,
            ..SearchRequest::default()
        };
        let mut rows = RowSink::collecting();
        let response = canned_host::run(search(request, &mut rows)).expect("the answer is read");
        assert!(response.results.is_empty());
        let guids: Vec<Option<String>> = rows
            .into_collected()
            .into_iter()
            .map(|row| row.guid)
            .collect();
        assert_eq!(
            guids,
            ["tsukihime-1", "tsukihime-1-nzb", "tsukihime-2"].map(|guid| Some(guid.to_string()))
        );
    }

    /// A search answered with `body`: the guids pushed, and the outcome.
    fn search_page(
        body: &str,
        request: SearchRequest,
    ) -> (Vec<String>, Result<SearchResponse, Error>) {
        canned_host::answer(&[], 200, body);
        let mut rows = RowSink::collecting();
        let outcome = canned_host::run(search(request, &mut rows));
        let guids = rows
            .into_collected()
            .into_iter()
            .filter_map(|row| row.guid)
            .collect();
        (guids, outcome)
    }

    fn text_request(limit: usize) -> SearchRequest {
        SearchRequest {
            query: "Synthetic Title".to_string(),
            limit,
            ..SearchRequest::default()
        }
    }

    fn unreadable(outcome: Result<SearchResponse, Error>) -> Option<String> {
        let error = scryer_plugin_pdk::error::plugin_error_from(
            &outcome.expect_err("the answer is refused"),
        );
        assert_eq!(error.code, PluginErrorCode::from(codes::INVALID_RESPONSE));
        error.debug_message
    }

    #[test]
    fn a_page_cut_inside_a_torrent_fails_with_its_place() {
        let (guids, outcome) = search_page(
            r#"{"results":[{"id":1,"name":"One"},{"id":2,"na"#,
            text_request(0),
        );
        assert!(guids.is_empty());
        assert_eq!(
            unreadable(outcome).as_deref(),
            Some(
                "Tsukihime JSON parse error: JSON input ended early at line 1 column 45: EOF while parsing"
            )
        );
    }

    #[test]
    fn a_bad_torrent_past_the_limit_still_fails_the_search() {
        let (_, outcome) = search_page(
            r#"{"results":[{"id":1,"name":"One"},{"id":2,"name":"Two"},{"id":3}]}"#,
            text_request(1),
        );
        assert_eq!(
            unreadable(outcome).as_deref(),
            Some(
                "Tsukihime JSON parse error: JSON does not match the expected shape at line 1 column 64: missing field `name`"
            )
        );
    }

    /// The anime a page is about stands behind its torrents. The canned answer
    /// serves the anime lookup too.
    #[test]
    fn torrents_take_the_anime_their_page_is_about() {
        let body = r#"{"id":75,"title":"Synthetic","results":[{"id":1,"name":"One"},{"id":2,"name":"Two","anime":{"id":8,"title":"Other","anidb":8}}],"anime":{"id":75,"title":"Synthetic","anidb":18889}}"#;
        canned_host::answer(&[], 200, body);
        let request = SearchRequest {
            ids: HashMap::from([("anidb_id".to_string(), "18889".to_string())]),
            ..SearchRequest::default()
        };
        let mut rows = RowSink::collecting();
        canned_host::run(search(request, &mut rows)).expect("the answer is read");
        let anidb: Vec<Option<String>> = rows
            .into_collected()
            .into_iter()
            .map(|row| row.external_ids.get("anidb_id").cloned())
            .collect();
        assert_eq!(anidb, ["18889", "8"].map(|id| Some(id.to_string())));

        // A text search reads the same page without it.
        canned_host::answer(&[], 200, body);
        let mut rows = RowSink::collecting();
        canned_host::run(search(text_request(0), &mut rows)).expect("the answer is read");
        assert_eq!(rows.into_collected()[0].external_ids.get("anidb_id"), None);
    }

    #[test]
    fn a_first_catch_up_page_that_fails_is_the_plain_error() {
        let (_, outcome) = search_page(
            r#"{"results":[{"id":1,"name":"One"},{"id":3}]}"#,
            recent_request(Some(marker(None))),
        );
        assert_eq!(
            unreadable(outcome).as_deref(),
            Some(
                "Tsukihime JSON parse error: JSON does not match the expected shape at line 1 column 42: missing field `name`"
            )
        );
    }
}
