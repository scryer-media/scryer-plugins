use std::collections::{BTreeMap, HashMap, HashSet};

use chrono::{DateTime, FixedOffset};
use scryer_plugin_pdk::component::{RowSink, StructuredPluginError};
use scryer_plugin_pdk::json::lazy::{Document, Members};
use scryer_plugin_pdk::json::{JsonError, content_type, describe_answer};
use scryer_plugin_pdk::*;
use scryer_plugin_sdk::current_sdk_constraint;
use scryer_plugin_sdk::{
    ConfigFieldDef, ConfigFieldRole, ConfigFieldType, IndexerCapabilities as Capabilities,
    IndexerCategoryModel, IndexerCategoryValueKind, IndexerDescriptor, IndexerFeedMode,
    IndexerLimitCapabilities, IndexerProtocol, IndexerResponseFeatures,
    IndexerSearchIncompleteReason, IndexerSearchInput, IndexerSearchPluginError, IndexerSourceKind,
    IndexerTorrentCapabilities, PluginDescriptor, PluginErrorCode, PluginErrorDetails,
    PluginRssCatchUp, PluginSearchRequest as SearchRequest, PluginSearchResponse as SearchResponse,
    PluginSearchResult as SearchResult, ProviderDescriptor, SDK_VERSION,
};
use serde::{Deserialize, Serialize};

const DEFAULT_BASE_URL: &str = "https://api.broadcasthe.net/";
const PAGE_SIZE: usize = 100;
/// Sonarr's `BroadcastheNetRequestGenerator.MaxPages`, which also bounds its
/// recent-feed paging.
const MAX_PAGES: usize = 10;
/// Sonarr's recent-feed id tier asks for torrents from this many ids below the
/// last one it saw (`BroadcastheNetRequestGenerator.GetRecentRequests`).
const CATCH_UP_ID_LOOKBACK: i64 = 100;
/// The `guid` prefix every BTN result carries ahead of its torrent id.
const GUID_PREFIX: &str = "BTN-";

fn build_descriptor() -> PluginDescriptor {
    PluginDescriptor {
        id: "broadcasthe-net".to_string(),
        name: "BroadcasTheNet Indexer".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        sdk_version: SDK_VERSION.to_string(),
        sdk_constraint: current_sdk_constraint(),
        socket_permissions: vec![],
        settings: vec![],
        provider: ProviderDescriptor::Indexer(IndexerDescriptor {
            provider_type: "broadcasthe_net".to_string(),
            provider_aliases: vec!["btn".to_string(), "broadcasthe.net".to_string()],
            provider_profiles: vec![],
            search_semantics_version: Some(2),
            strategy_plan: Some(scryer_plugin_sdk::IndexerStrategyPlanCapability {
                version: 1,
                max_parallel_strategies: 4,
            }),
            source_kind: IndexerSourceKind::Torrent,
            capabilities: Capabilities {
                resolve_network_endpoints: false,
                http: None,
                dynamic_config_fields: None,
                supported_ids: HashMap::from([
                    (
                        "series".to_string(),
                        vec!["tvdb_id".to_string(), "tvrage_id".to_string()],
                    ),
                    (
                        "anime".to_string(),
                        vec!["tvdb_id".to_string(), "tvrage_id".to_string()],
                    ),
                ]),
                deduplicates_aliases: false,
                season_param: Some("season".to_string()),
                episode_param: Some("episode".to_string()),
                query_param: Some("Search".to_string()),
                supported_query_facets: vec![],
                search: true,
                imdb_search: false,
                tvdb_search: true,
                anidb_search: false,
                rss: true,
                protocols: vec![IndexerProtocol::Torrent],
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
                    IndexerSearchInput::Limit,
                ],
                supported_external_ids: vec!["tvdb_id".to_string(), "tvrage_id".to_string()],
                category_model: Some(IndexerCategoryModel {
                    value_kinds: vec![IndexerCategoryValueKind::String],
                    provider_category_metadata: true,
                    ..IndexerCategoryModel::default()
                }),
                limits: Some(IndexerLimitCapabilities {
                    page_size: Some(PAGE_SIZE as u32),
                    max_page_size: Some(PAGE_SIZE as u32),
                    rate_limit_hint_seconds: Some(5),
                    ..IndexerLimitCapabilities::default()
                }),
                torrent: Some(IndexerTorrentCapabilities {
                    reports_seeders: true,
                    reports_peers: true,
                    reports_info_hash: true,
                    reports_magnet_uri: false,
                    supports_private_tracker_flags: true,
                    supports_seed_requirements: true,
                    ..IndexerTorrentCapabilities::default()
                }),
                response_features: Some(IndexerResponseFeatures {
                    info_url: true,
                    guid: true,
                    raw_provider_metadata: true,
                    ..IndexerResponseFeatures::default()
                }),
                ..Capabilities::default()
            },
            scoring_policies: vec![],
            config_fields: config_fields(),
            allowed_hosts: vec![],
            rate_limit_seconds: Some(5),
        }),
    }
}

async fn search(req: SearchRequest, rows: &mut RowSink) -> FnResult<SearchResponse> {
    let base_url = config_value("base_url").unwrap_or_else(|| DEFAULT_BASE_URL.to_string());
    let api_key = required_config("api_key")?;
    if let Some(marker) = catch_up_marker(&req) {
        return catch_up_search(
            marker,
            &base_url,
            async |query, offset| post_query(&base_url, &api_key, query, offset).await,
            has_time_for_a_page,
            rows,
        )
        .await;
    }
    search_tiers(&base_url, &api_key, &req, rows).await
}

async fn search_tiers(
    base_url: &str,
    api_key: &str,
    req: &SearchRequest,
    rows: &mut RowSink,
) -> FnResult<SearchResponse> {
    let limit = request_limit(req);
    let queries = build_queries(req);
    let mut seen = SeenReleases::default();
    // Every release BTN sent, repeats included: the page limit counts those.
    let mut read = 0;

    for query in queries {
        for page in 0..MAX_PAGES {
            let offset = page * PAGE_SIZE;
            let body = post_query(base_url, api_key, &query, offset).await?;
            let body = Document::from_text(&body);
            let answer = read_answer(&body, false)?;
            // BTN reports the total match count; stop once this page reaches it
            // instead of spending another round trip to discover an empty page.
            // BTN cannot filter some series server-side (it returns the whole
            // series), and each call can take >10s, which overran Scryer's
            // search timeout on a 161-torrent series (observed 2026-08-22).
            let total = answer.results as usize;
            let before = read;
            for result in response_rows(base_url, &body, &answer) {
                let result = result?;
                read += 1;
                if rows.pushed() < limit && seen.is_new(&result) {
                    rows.push(result).await?;
                }
            }
            if read == before || read >= limit || offset + PAGE_SIZE >= total {
                break;
            }
        }
        // Tier semantics: the first query that produces anything wins, so the
        // expensive whole-series fallback never runs when a Name tier matched.
        if read > 0 {
            break;
        }
    }

    Ok(SearchResponse::default())
}

/// The recent (RSS) poll carries no search criteria at all.
fn is_recent_request(req: &SearchRequest) -> bool {
    req.query.trim().is_empty()
        && req.ids.is_empty()
        && req.season.is_none()
        && req.episode.is_none()
        && req.absolute_episode.is_none()
}

/// Sonarr's recent-feed query: everything uploaded in the last 24 hours.
fn recent_query() -> BtnQuery {
    BtnQuery {
        age: Some("<=86400".to_string()),
        ..BtnQuery::default()
    }
}

/// Where the previous RSS poll stopped, when the host sent one on a recent
/// poll. Any other request ignores it and keeps its usual single pass.
fn catch_up_marker(req: &SearchRequest) -> Option<&PluginRssCatchUp> {
    req.rss_catch_up.as_ref().filter(|_| is_recent_request(req))
}

/// The recent-feed tiers for a catch-up poll, as Sonarr's
/// `GetRecentRequests` builds them: when the marker names a BTN torrent, first
/// every torrent from just below that id, then the last 24 hours. A tier only
/// runs when the one before it returned nothing.
fn catch_up_queries(marker: &PluginRssCatchUp) -> Vec<BtnQuery> {
    let mut queries = Vec::with_capacity(2);
    if let Some(torrent_id) = marker
        .last_seen_identity
        .as_deref()
        .and_then(|identity| identity.trim().strip_prefix(GUID_PREFIX))
        .and_then(|id| id.parse::<i64>().ok())
        .filter(|id| *id > 0)
    {
        queries.push(BtnQuery {
            id: Some(format!(">={}", (torrent_id - CATCH_UP_ID_LOOKBACK).max(0))),
            ..BtnQuery::default()
        });
    }
    queries.push(recent_query());
    queries
}

/// Time an RSS catch-up keeps in hand before the operation deadline. A page is
/// only started with at least this much left, so the pages already read are
/// returned instead of being lost to a host timeout.
const CATCH_UP_DEADLINE_RESERVE_MS: u64 = 20_000;

/// Whether the operation deadline leaves room to read one more catch-up page.
fn has_time_for_a_page() -> bool {
    scryer_plugin_pdk::component::operation_deadline_monotonic_ms()
        .saturating_sub(scryer_plugin_pdk::component::monotonic_now_ms())
        >= CATCH_UP_DEADLINE_RESERVE_MS
}

/// Page the recent feed back to the host's marker. Stops at the first page
/// that holds the marked release or anything published before it, at a page
/// BTN reports as the last, at `MAX_PAGES`, or when `has_time` says the
/// operation deadline is too close for another page. Only those last two, or
/// an upstream failure after at least one page was read, report the poll as
/// incomplete, carrying every release read so far. The body of one page and one
/// of its torrents are in memory at a time.
async fn catch_up_search(
    marker: &PluginRssCatchUp,
    base_url: &str,
    fetch: impl AsyncFn(&BtnQuery, usize) -> Result<String, Error>,
    has_time: impl Fn() -> bool,
    rows: &mut RowSink,
) -> Result<SearchResponse, Error> {
    for query in catch_up_queries(marker) {
        let mut seen = SeenReleases::default();
        let mut read = 0;
        let mut stopped: Option<(IndexerSearchIncompleteReason, Option<i64>, String)> = None;
        for page in 0..MAX_PAGES {
            if page > 0 && !has_time() {
                stopped = Some((
                    IndexerSearchIncompleteReason::PageCeilingReached,
                    None,
                    format!(
                        "BTN RSS catch-up stopped after {page} page(s) before the operation deadline"
                    ),
                ));
                break;
            }
            // A first page that fails is the whole answer; a later one ends a
            // partial answer.
            let failed = |error: Error| {
                if page == 0 {
                    return Err(error);
                }
                let (reason, retry_after_seconds) = incomplete_reason(&error);
                Ok((reason, retry_after_seconds, error.to_string()))
            };
            let offset = page * PAGE_SIZE;
            let body = match fetch(&query, offset).await {
                Ok(body) => body,
                Err(error) => {
                    stopped = Some(failed(error)?);
                    break;
                }
            };
            let body = Document::from_text(&body);
            // No row of a page that fails is in a partial answer, so a later
            // page is proved sound before its first row goes out.
            let answer = match read_answer(&body, page > 0) {
                Ok(answer) => answer,
                Err(error) => {
                    stopped = Some(failed(error)?);
                    break;
                }
            };
            let mut reach = MarkerReach::new(marker);
            let before = read;
            for result in response_rows(base_url, &body, &answer) {
                let result = result?;
                read += 1;
                reach.see(&result);
                if seen.is_new(&result) {
                    rows.push(result).await?;
                }
            }
            let more = read > before && offset + PAGE_SIZE < answer.results as usize;
            if reach.reached || !more {
                break;
            }
            if page + 1 == MAX_PAGES {
                stopped = Some((
                    IndexerSearchIncompleteReason::PageCeilingReached,
                    None,
                    format!(
                        "BTN RSS catch-up read {MAX_PAGES} pages without reaching the previous poll"
                    ),
                ));
            }
        }
        if read == 0 && stopped.is_none() {
            continue;
        }
        let response = SearchResponse::default();
        return match stopped {
            None => Ok(response),
            Some((reason, retry_after_seconds, detail)) => Err(incomplete_search_error(
                response,
                reason,
                retry_after_seconds,
                detail,
            )),
        };
    }
    Ok(SearchResponse::default())
}

/// Whether a page reaches the release the previous poll ended on: it holds
/// that release, or something published before it. A marker whose time cannot
/// be read and that names no release gives nothing to page toward, so the
/// first page is the whole poll, as it was before catch-up existed.
struct MarkerReach<'m> {
    marker: &'m PluginRssCatchUp,
    last_seen: Option<DateTime<FixedOffset>>,
    reached: bool,
}

impl<'m> MarkerReach<'m> {
    fn new(marker: &'m PluginRssCatchUp) -> Self {
        let last_seen = read_time(&marker.last_seen_published_at);
        Self {
            marker,
            last_seen,
            reached: last_seen.is_none() && marker.last_seen_identity.is_none(),
        }
    }

    /// Takes one release of the page into account.
    fn see(&mut self, result: &SearchResult) {
        let published = result.published_at.as_deref().and_then(read_time);
        self.reached |= self.marker.names(result)
            || published
                .zip(self.last_seen)
                .is_some_and(|(published, last_seen)| published < last_seen);
    }
}

fn read_time(value: &str) -> Option<DateTime<FixedOffset>> {
    DateTime::parse_from_rfc3339(value.trim()).ok()
}

/// The incomplete reason a failed later page carries, from its typed error
/// when it has one.
fn incomplete_reason(error: &Error) -> (IndexerSearchIncompleteReason, Option<i64>) {
    let Some(structured) = error.downcast_ref::<StructuredPluginError>() else {
        return (IndexerSearchIncompleteReason::UpstreamFailure, None);
    };
    let plugin_error = structured.plugin_error();
    let reason = match &plugin_error.details {
        Some(PluginErrorDetails::IndexerSearch(
            IndexerSearchPluginError::Deferred { reason, .. }
            | IndexerSearchPluginError::PartialResults { reason, .. },
        )) => *reason,
        _ if plugin_error.code == PluginErrorCode::RateLimited => {
            IndexerSearchIncompleteReason::RateLimited
        }
        _ => IndexerSearchIncompleteReason::UpstreamFailure,
    };
    (reason, plugin_error.retry_after_seconds)
}

fn incomplete_search_error(
    response: SearchResponse,
    reason: IndexerSearchIncompleteReason,
    retry_after_seconds: Option<i64>,
    detail: String,
) -> Error {
    let code = if reason == IndexerSearchIncompleteReason::RateLimited {
        PluginErrorCode::RateLimited
    } else {
        PluginErrorCode::UpstreamUnavailable
    };
    let error = plugin_error(code, "indexer search did not complete")
        .debug(detail)
        .details(PluginErrorDetails::IndexerSearch(
            IndexerSearchPluginError::PartialResults {
                response: Box::new(response),
                reason,
                retry_after_seconds,
            },
        ));
    match retry_after_seconds {
        Some(seconds) => error.retry_after_seconds(seconds),
        None => error,
    }
    .into_error()
}

fn config_fields() -> Vec<ConfigFieldDef> {
    vec![
        connection_field(
            "base_url",
            "API URL",
            true,
            Some(DEFAULT_BASE_URL),
            Some("BroadcasTheNet JSON-RPC API URL"),
        ),
        field(
            "api_key",
            "API Key",
            ConfigFieldType::Password,
            true,
            None,
            Some("BroadcasTheNet API key"),
        ),
        field(
            "minimum_seeders",
            "Minimum Seeders",
            ConfigFieldType::Number,
            false,
            Some("1"),
            Some("Minimum seeders preference for host-side release decisions"),
        ),
    ]
}

/// Prowlarr's `Search` member for free text: every space becomes a `%`
/// wildcard (`BroadcastheNetRequestGenerator`).
fn text_search(req: &SearchRequest) -> Option<String> {
    let term = req.query.trim();
    (!term.is_empty()).then(|| term.replace(' ', "%"))
}

/// The queries for a text search with no series id, shaped as Prowlarr's
/// generator shapes them: the free text alone, or scoped by the same
/// `Category`/`Name` pattern an id search uses when numbering is present.
fn text_queries(req: &SearchRequest, search: String) -> Vec<BtnQuery> {
    let base = BtnQuery {
        search: Some(search),
        ..BtnQuery::default()
    };
    match (req.season, req.episode) {
        (Some(season), Some(episode)) => vec![BtnQuery {
            category: Some("Episode".to_string()),
            name: Some(episode_name_pattern(season, episode)),
            ..base
        }],
        (Some(season), None) => vec![
            BtnQuery {
                category: Some("Season".to_string()),
                name: Some(format!("Season {season}%")),
                ..base.clone()
            },
            BtnQuery {
                category: Some("Episode".to_string()),
                name: Some(format!("S{season:02}E%")),
                ..base
            },
        ],
        _ => vec![base],
    }
}

/// Episodes >= 100 already render as three digits, where the wildcard after
/// the `E` would only broaden the match for nothing.
fn episode_name_pattern(season: u32, episode: u32) -> String {
    if episode < 100 {
        format!("S{season:02}%E%{episode:02}%")
    } else {
        format!("S{season:02}%E{episode:02}%")
    }
}

fn build_queries(req: &SearchRequest) -> Vec<BtnQuery> {
    let mut queries = Vec::new();
    let tvdb = req.ids.get("tvdb_id").filter(|value| !value.is_empty());
    let tvrage = req.ids.get("tvrage_id").filter(|value| !value.is_empty());

    if tvdb.is_none() && tvrage.is_none() {
        if is_recent_request(req) {
            queries.push(recent_query());
        } else if let Some(search) = text_search(req) {
            queries.extend(text_queries(req, search));
        }
        return queries;
    }

    let mut base = BtnQuery::default();
    if let Some(tvdb) = tvdb {
        base.tvdb = Some(tvdb.to_string());
    } else if let Some(tvrage) = tvrage {
        base.tvrage = Some(tvrage.to_string());
    }

    // Queries are tiers, tried in order; the caller stops at the first tier
    // that returns anything. Measured against BTN 2026-08-22:
    //
    //   Devil May Cry (tvdb 440193)      Name "S01%E01%" -> 1   "S01%E%01%" -> 1
    //   Renegade Immortal (tvdb 433335)  Name "S01%E99%" -> 0   "S01%E%99%" -> 1
    //
    // Long-running series using absolute numbering are uploaded as S01E099;
    // "E99" does not occur anywhere in "E099", so a two-digit pattern cannot
    // match them. Name is an anchored LIKE against the group name, so a
    // wildcard after the "E" covers both widths in a single request instead of
    // spending a second one on the zero-padded form. The trailing "%" has to
    // stay: it is what matches multi-episode groups ("S01E01E02") and variant
    // groups ("S01E01 - Extended").
    //
    // BTN ignores its own Season/Episode filters entirely: a query carrying
    // them returns exactly what the same query without them returns (verified
    // on tvdb 433335, 121361 and 440193). That tier is therefore a
    // whole-series sweep, and stays last because paging 161 torrents overran
    // Scryer's search timeout.
    match (req.season, req.episode) {
        (Some(season), Some(episode)) => {
            let name = episode_name_pattern(season, episode);

            queries.push(BtnQuery {
                category: Some("Episode".to_string()),
                name: Some(name),
                ..base.clone()
            });
            queries.push(BtnQuery {
                category: Some("Episode".to_string()),
                season: Some(season.to_string()),
                episode: Some(episode.to_string()),
                ..base
            });
        }
        (Some(season), None) => {
            queries.push(BtnQuery {
                category: Some("Season".to_string()),
                name: Some(format!("Season {season}%")),
                ..base.clone()
            });
            queries.push(BtnQuery {
                category: Some("Episode".to_string()),
                name: Some(format!("S{season:02}E%")),
                ..base
            });
        }
        _ => queries.push(base),
    }

    queries
}

fn query_body(api_key: &str, query: &BtnQuery, offset: usize) -> serde_json::Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "method": "getTorrents",
        "params": [api_key, query, PAGE_SIZE, offset],
        "id": "scryer"
    })
}

/// The body of one page of `query`, as text.
async fn post_query(
    base_url: &str,
    api_key: &str,
    query: &BtnQuery,
    offset: usize,
) -> Result<String, Error> {
    let body = query_body(api_key, query, offset);
    component::StartRateGate::new("broadcasthe-net.request-start", 1, 5_000)
        .acquire()
        .await
        .map_err(component::deadline_deferred_error)?;
    let response = component::http(PluginHttpRequest {
        url: base_url.to_string(),
        method: Some("POST".to_string()),
        headers: BTreeMap::from([
            (
                "Accept".to_string(),
                "application/json-rpc, application/json".to_string(),
            ),
            ("Content-Type".to_string(), "application/json".to_string()),
            (
                "User-Agent".to_string(),
                "Scryer BroadcasTheNet Indexer/0.1".to_string(),
            ),
        ]),
        body: scryer_plugin_pdk::json::to_vec(&body)?,
    })
    .await
    .map_err(|error| Error::new(error).context("BTN request failed"))?;
    let status = response.status;
    match status {
        200 => {}
        401 => {
            return plugin_error(codes::INVALID_API_KEY, "BTN rejected the API key")
                .debug("BTN API returned HTTP 401")
                .err();
        }
        404 => {
            return plugin_error(
                codes::ENDPOINT_NOT_FOUND,
                "the BTN API endpoint was not found",
            )
            .debug("BTN API returned NotFound; the API may have changed")
            .err();
        }
        503 => return Err(quota_exceeded("BTN API returned HTTP 503")),
        _ => {
            check_http_status(status, retry_after_header(&response.headers))?;
            return plugin_error(
                PluginErrorCode::Temporary,
                "BTN answered with an unexpected status",
            )
            .debug(format!(
                "BTN API returned {}",
                describe_answer(status, content_type(&response.headers), response.body.len())
            ))
            .err();
        }
    }
    // Only a body with stray bytes is copied.
    let body_text = String::from_utf8(response.body)
        .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned());
    if body_text.contains("Call Limit Exceeded") {
        return Err(quota_exceeded("BTN API answered Call Limit Exceeded"));
    }
    if body_text == "Query execution was interrupted" {
        return plugin_error(
            PluginErrorCode::UpstreamUnavailable,
            "BTN is temporarily unavailable",
        )
        .debug("BTN API returned an internal server error")
        .err();
    }
    Ok(body_text)
}

fn unreadable_answer(detail: impl std::fmt::Display) -> Error {
    plugin_error(
        codes::INVALID_RESPONSE,
        "BTN returned a response that could not be read",
    )
    .debug(detail)
    .into_error()
}

/// The first torrent or member of an answer that does not decode.
fn fault(body: &Document<'_>) -> Option<JsonError> {
    body.fault::<JsonRpcResponse<BtnTorrents<'_>>>()
}

/// Reads an answer without decoding its torrents, or, when `prove` is set,
/// after checking that every one of them decodes.
fn read_answer<'d>(body: &'d Document<'_>, prove: bool) -> Result<BtnTorrents<'d>, Error> {
    let rpc: JsonRpcResponse<BtnTorrents<'d>> = if prove {
        body.read_proved()
    } else {
        body.read()
    }
    .map_err(unreadable_answer)?;
    // An answer with a torrent that does not decode is unreadable before it is
    // anything else, one that says it holds none included.
    let refused = |error: Error| fault(body).map_or(error, unreadable_answer);
    if let Some(error) = rpc.error {
        return Err(refused(rpc_error(&error)));
    }
    let answer = rpc
        .result
        .ok_or_else(|| unreadable_answer("BTN API response missing result"))?;
    if answer.results == 0
        && let Some(error) = fault(body)
    {
        return Err(unreadable_answer(error));
    }
    Ok(answer)
}

/// BTN's hourly call limit: 150 API requests per hour.
fn quota_exceeded(detail: &str) -> Error {
    plugin_error(
        codes::QUOTA_EXCEEDED,
        "BTN allows no more than 150 API requests per hour",
    )
    .debug(detail)
    .into_error()
}

/// A JSON-RPC `error` member. BTN answers a bad key with code -32001
/// ("Invalid API Key") and its hourly limit with -32002 ("Call Limit
/// Exceeded").
fn rpc_error(error: &serde_json::Value) -> Error {
    let code = error.get("code").and_then(serde_json::Value::as_i64);
    let message = error
        .get("message")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("no message");
    // An error that is not the documented object is still read for its cause.
    let lowered = error
        .get("message")
        .and_then(serde_json::Value::as_str)
        .map_or_else(|| error.to_string(), str::to_string)
        .to_ascii_lowercase();
    let detail = match code {
        Some(code) => format!("BTN API returned error {code}: {message}"),
        None => format!("BTN API returned an error without a code: {message}"),
    };
    if code == Some(-32001) || lowered.contains("api key") {
        return plugin_error(codes::INVALID_API_KEY, "BTN rejected the API key")
            .debug(detail)
            .into_error();
    }
    if code == Some(-32002) || lowered.contains("call limit") {
        return quota_exceeded(&detail);
    }
    plugin_error(PluginErrorCode::Temporary, "BTN answered with an error")
        .debug(detail)
        .into_error()
}

fn retry_after_header(headers: &BTreeMap<String, String>) -> Option<&str> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case("retry-after"))
        .map(|(_, value)| value.as_str())
}

/// The releases in one answer, in the order they were sent. Each torrent is
/// decoded when it is asked for, so an answer costs its body and one torrent.
fn response_rows<'d>(
    base_url: &str,
    body: &'d Document<'_>,
    answer: &BtnTorrents<'d>,
) -> impl Iterator<Item = Result<SearchResult, Error>> + use<'d> {
    let protocol = if base_url.starts_with("http://") {
        "http:"
    } else {
        "https:"
    };

    answer
        .torrents
        .as_ref()
        .filter(|_| answer.results != 0)
        .map(Members::values)
        .into_iter()
        .flatten()
        .map(move |torrent| {
            let torrent = torrent.map_err(|_| match fault(body) {
                Some(error) => unreadable_answer(error),
                None => unreadable_answer("a torrent could not be read"),
            })?;
            let seeders = torrent.seeders.unwrap_or_default();
            let leechers = torrent.leechers.unwrap_or_default();
            let mut external_ids = HashMap::new();
            if let Some(tvdb_id) = torrent.tvdb_id.filter(|value| *value > 0) {
                external_ids.insert("tvdb_id".to_string(), tvdb_id.to_string());
            }
            if let Some(tvrage_id) = torrent.tvrage_id.filter(|value| *value > 0) {
                external_ids.insert("tvrage_id".to_string(), tvrage_id.to_string());
            }
            if let Some(imdb_id) = normalize_imdb(torrent.imdb_id.as_deref()) {
                external_ids.insert("imdb_id".to_string(), imdb_id);
            }

            let mut indexer_flags = vec!["freeleech".to_string()];
            match torrent
                .origin
                .as_deref()
                .unwrap_or_default()
                .to_ascii_uppercase()
                .as_str()
            {
                "INTERNAL" => indexer_flags.push("internal".to_string()),
                "SCENE" => indexer_flags.push("scene".to_string()),
                _ => {}
            }
            if torrent
                .tags
                .as_ref()
                .is_some_and(|tags| tags.iter().any(|tag| tag == "Subtitles"))
            {
                indexer_flags.push("subtitles".to_string());
            }

            let mut provider_extra = HashMap::new();
            provider_extra.insert(
                "group_id".to_string(),
                serde_json::Value::from(torrent.group_id),
            );
            provider_extra.insert(
                "torrent_id".to_string(),
                serde_json::Value::from(torrent.torrent_id),
            );
            provider_extra.insert(
                "snatched".to_string(),
                serde_json::Value::from(torrent.snatched.unwrap_or_default()),
            );
            if let Some(tags) = torrent.tags.clone() {
                provider_extra.insert(
                    "tags".to_string(),
                    serde_json::to_value(tags).unwrap_or_default(),
                );
            }

            Ok(SearchResult {
                title: torrent.release_name.replace('\\', ""),
                link: None,
                download_url: Some(replace_protocol(&torrent.download_url, protocol)),
                size_bytes: Some(torrent.size),
                published_at: DateTime::from_timestamp(torrent.time, 0).map(|dt| dt.to_rfc3339()),
                provider_extra,
                guid: Some(format!("BTN-{}", torrent.torrent_id)),
                info_url: Some(format!(
                    "{protocol}//broadcasthe.net/torrents.php?id={}&torrentid={}",
                    torrent.group_id, torrent.torrent_id
                )),
                source_kind: Some(IndexerSourceKind::Torrent),
                protocol: Some(IndexerProtocol::Torrent),
                external_ids,
                provider_categories: vec![torrent.category],
                info_hash_v1: Some(torrent.info_hash),
                seeders: Some(seeders),
                peers: Some(seeders + leechers),
                leechers: Some(leechers),
                download_volume_factor: Some(0.0),
                origin: torrent.origin,
                source: torrent.source,
                container: torrent.container,
                codec: torrent.codec,
                resolution: torrent.resolution,
                indexer_flags,
                ..SearchResult::default()
            })
        })
}

fn replace_protocol(value: &str, protocol: &str) -> String {
    if let Some(tail) = value.strip_prefix("http:") {
        format!("{protocol}{tail}")
    } else if let Some(tail) = value.strip_prefix("https:") {
        format!("{protocol}{tail}")
    } else {
        value.to_string()
    }
}

fn request_limit(req: &SearchRequest) -> usize {
    if req.limit == 0 {
        PAGE_SIZE * MAX_PAGES
    } else {
        req.limit.min(PAGE_SIZE * MAX_PAGES)
    }
}

fn config_value(key: &str) -> Option<String> {
    config::get(key)
        .ok()
        .flatten()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn required_config(key: &str) -> Result<String, Error> {
    config_value(key).ok_or_else(|| {
        plugin_error(
            PluginErrorCode::InvalidConfig,
            format!("the {key} setting is required"),
        )
        .into_error()
    })
}

fn field(
    key: &str,
    label: &str,
    field_type: ConfigFieldType,
    required: bool,
    default_value: Option<&str>,
    help_text: Option<&str>,
) -> ConfigFieldDef {
    ConfigFieldDef {
        key: key.to_string(),
        label: label.to_string(),
        field_type,
        required,
        default_value: default_value.map(str::to_string),
        value_source: Default::default(),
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
            default_value,
            help_text,
        )
    }
}

fn normalize_imdb(value: Option<&str>) -> Option<String> {
    let digits = value?
        .trim()
        .trim_start_matches("tt")
        .chars()
        .filter(|ch| ch.is_ascii_digit())
        .collect::<String>();
    if digits.is_empty() {
        None
    } else {
        Some(format!("tt{:0>7}", digits))
    }
}

/// The releases already pushed, by guid, or by title without one.
#[derive(Default)]
struct SeenReleases {
    keys: HashSet<String>,
}

impl SeenReleases {
    /// Records `result` and says whether it is the first of its kind.
    fn is_new(&mut self, result: &SearchResult) -> bool {
        self.keys
            .insert(result.guid.clone().unwrap_or_else(|| result.title.clone()))
    }
}

#[derive(Clone, Default, Serialize)]
struct BtnQuery {
    #[serde(rename = "Id", skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    #[serde(rename = "Category", skip_serializing_if = "Option::is_none")]
    category: Option<String>,
    #[serde(rename = "Name", skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(rename = "Search", skip_serializing_if = "Option::is_none")]
    search: Option<String>,
    #[serde(rename = "Tvdb", skip_serializing_if = "Option::is_none")]
    tvdb: Option<String>,
    #[serde(rename = "Tvrage", skip_serializing_if = "Option::is_none")]
    tvrage: Option<String>,
    #[serde(rename = "Age", skip_serializing_if = "Option::is_none")]
    age: Option<String>,
    #[serde(rename = "Season", skip_serializing_if = "Option::is_none")]
    season: Option<String>,
    #[serde(rename = "Episode", skip_serializing_if = "Option::is_none")]
    episode: Option<String>,
}

#[derive(Deserialize)]
struct JsonRpcResponse<T> {
    result: Option<T>,
    error: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct BtnTorrents<'a> {
    // BTN returns the wrapper keys in lowercase ("torrents"/"results"); only
    // the per-torrent fields are CamelCase. Accept both spellings.
    #[serde(borrow, default, rename = "Torrents", alias = "torrents")]
    torrents: Option<Members<'a, BtnTorrent>>,
    #[serde(rename = "Results", alias = "results", deserialize_with = "de_u32")]
    results: u32,
}

#[derive(Deserialize)]
struct BtnTorrent {
    #[serde(rename = "GroupID", deserialize_with = "de_i64")]
    group_id: i64,
    #[serde(rename = "TorrentID", deserialize_with = "de_i64")]
    torrent_id: i64,
    #[serde(rename = "Category")]
    category: String,
    #[serde(rename = "Snatched", deserialize_with = "de_opt_i64")]
    snatched: Option<i64>,
    #[serde(rename = "Seeders", deserialize_with = "de_opt_i64")]
    seeders: Option<i64>,
    #[serde(rename = "Leechers", deserialize_with = "de_opt_i64")]
    leechers: Option<i64>,
    #[serde(rename = "Source")]
    source: Option<String>,
    #[serde(rename = "Container")]
    container: Option<String>,
    #[serde(rename = "Codec")]
    codec: Option<String>,
    #[serde(rename = "Resolution")]
    resolution: Option<String>,
    #[serde(rename = "Origin")]
    origin: Option<String>,
    #[serde(rename = "ReleaseName")]
    release_name: String,
    #[serde(rename = "Size", deserialize_with = "de_i64")]
    size: i64,
    #[serde(rename = "Time", deserialize_with = "de_i64")]
    time: i64,
    #[serde(rename = "TvdbID", deserialize_with = "de_opt_i64")]
    tvdb_id: Option<i64>,
    #[serde(rename = "TvrageID", deserialize_with = "de_opt_i64")]
    tvrage_id: Option<i64>,
    #[serde(rename = "ImdbID")]
    imdb_id: Option<String>,
    #[serde(rename = "InfoHash")]
    info_hash: String,
    #[serde(rename = "Tags")]
    tags: Option<Vec<String>>,
    #[serde(rename = "DownloadURL")]
    download_url: String,
}

// BroadcasTheNet returns every scalar as a JSON string ("14", "515952755").
// The upstream structs typed them as integers, so serde rejected the real
// payload. Accept either spelling.
fn de_u32<'de, D>(deserializer: D) -> Result<u32, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(de_i64(deserializer)?.max(0) as u32)
}

fn de_i64<'de, D>(deserializer: D) -> Result<i64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum StringOrInt {
        String(String),
        Int(i64),
        Float(f64),
    }
    match StringOrInt::deserialize(deserializer)? {
        StringOrInt::Int(value) => Ok(value),
        StringOrInt::Float(value) => Ok(value as i64),
        StringOrInt::String(value) => value
            .trim()
            .parse::<i64>()
            .map_err(serde::de::Error::custom),
    }
}

fn de_opt_i64<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum MaybeStringOrInt {
        String(String),
        Int(i64),
        Float(f64),
        Null,
    }
    match Option::<MaybeStringOrInt>::deserialize(deserializer)? {
        None | Some(MaybeStringOrInt::Null) => Ok(None),
        Some(MaybeStringOrInt::Int(value)) => Ok(Some(value)),
        Some(MaybeStringOrInt::Float(value)) => Ok(Some(value as i64)),
        Some(MaybeStringOrInt::String(value)) => {
            let value = value.trim();
            if value.is_empty() {
                return Ok(None);
            }
            value
                .parse::<i64>()
                .map(Some)
                .map_err(serde::de::Error::custom)
        }
    }
}

scryer_plugin_pdk::scryer_indexer_v1_3_component_main!(
    descriptor = build_descriptor,
    search_rows = search,
);

#[cfg(test)]
mod tests {
    use super::*;
    use scryer_plugin_pdk::component::collect_rows;

    fn episode_request(season: u32, episode: u32) -> SearchRequest {
        SearchRequest {
            ids: HashMap::from([("tvdb_id".to_string(), "433335".to_string())]),
            season: Some(season),
            episode: Some(episode),
            ..SearchRequest::default()
        }
    }

    #[test]
    fn episode_search_matches_both_paddings_in_one_name_query() {
        let queries = build_queries(&episode_request(1, 99));

        // One Name query, then the whole-series sweep. The zero-padded form no
        // longer costs a request of its own.
        assert_eq!(queries.len(), 2);
        assert_eq!(queries[0].name.as_deref(), Some("S01%E%99%"));
        assert_eq!(queries[1].name, None);
        assert_eq!(queries[1].episode.as_deref(), Some("99"));
    }

    #[test]
    fn episode_search_wildcards_every_number_below_one_hundred() {
        for (episode, expected) in [(1, "S01%E%01%"), (9, "S01%E%09%"), (97, "S01%E%97%")] {
            let queries = build_queries(&episode_request(1, episode));
            assert_eq!(queries[0].name.as_deref(), Some(expected));
        }
    }

    #[test]
    fn episode_search_leaves_three_digit_numbers_unwildcarded() {
        for (episode, expected) in [(100, "S01%E100%"), (101, "S01%E101%"), (999, "S01%E999%")] {
            let queries = build_queries(&episode_request(1, episode));
            assert_eq!(queries.len(), 2);
            assert_eq!(queries[0].name.as_deref(), Some(expected));
        }
    }

    #[test]
    fn season_search_is_unchanged() {
        let req = SearchRequest {
            ids: HashMap::from([("tvdb_id".to_string(), "433335".to_string())]),
            season: Some(1),
            ..SearchRequest::default()
        };

        let queries = build_queries(&req);

        assert_eq!(queries.len(), 2);
        assert_eq!(queries[0].name.as_deref(), Some("Season 1%"));
        assert_eq!(queries[1].name.as_deref(), Some("S01E%"));
    }

    #[test]
    fn search_without_a_series_id_issues_no_query() {
        let req = SearchRequest {
            season: Some(1),
            episode: Some(99),
            ..SearchRequest::default()
        };

        assert!(build_queries(&req).is_empty());
    }

    fn body(query: &BtnQuery) -> serde_json::Value {
        serde_json::to_value(query).expect("query serialises")
    }

    #[test]
    fn a_text_only_search_sends_the_wildcarded_term() {
        let req = SearchRequest {
            query: "Synthetic Show 1080p".to_string(),
            ..SearchRequest::default()
        };

        let queries = build_queries(&req);

        assert_eq!(queries.len(), 1);
        assert_eq!(
            body(&queries[0]),
            serde_json::json!({"Search": "Synthetic%Show%1080p"})
        );
    }

    #[test]
    fn a_text_search_with_an_episode_scopes_the_group_name() {
        let req = SearchRequest {
            query: "Synthetic Show".to_string(),
            season: Some(2),
            episode: Some(5),
            ..SearchRequest::default()
        };

        let queries = build_queries(&req);

        assert_eq!(queries.len(), 1);
        assert_eq!(
            body(&queries[0]),
            serde_json::json!({
                "Search": "Synthetic%Show",
                "Category": "Episode",
                "Name": "S02%E%05%"
            })
        );
    }

    #[test]
    fn a_text_search_with_a_season_tries_the_pack_then_its_episodes() {
        let req = SearchRequest {
            query: "Synthetic Show".to_string(),
            season: Some(3),
            ..SearchRequest::default()
        };

        let queries = build_queries(&req);

        assert_eq!(queries.len(), 2);
        assert_eq!(queries[0].name.as_deref(), Some("Season 3%"));
        assert_eq!(queries[0].search.as_deref(), Some("Synthetic%Show"));
        assert_eq!(queries[1].name.as_deref(), Some("S03E%"));
    }

    #[test]
    fn an_id_search_never_sends_the_text() {
        let mut req = episode_request(1, 2);
        req.query = "Synthetic Show".to_string();

        let queries = build_queries(&req);

        assert!(queries.iter().all(|query| query.search.is_none()));
        assert!(
            queries
                .iter()
                .all(|query| query.tvdb.as_deref() == Some("433335"))
        );
    }

    #[test]
    fn the_descriptor_declares_text_search() {
        let descriptor = build_descriptor();
        let ProviderDescriptor::Indexer(indexer) = descriptor.provider else {
            panic!("indexer descriptor");
        };
        assert!(
            indexer
                .capabilities
                .search_inputs
                .contains(&IndexerSearchInput::TextQuery)
        );
        assert!(
            indexer
                .capabilities
                .feed_modes
                .contains(&IndexerFeedMode::InteractiveSearch)
        );
    }

    // -- RSS catch-up ------------------------------------------------------

    use std::cell::RefCell;

    /// Unix time of the newest synthetic release; each older id is a minute
    /// older.
    const NEWEST_TIME: i64 = 1_800_000_000;
    const NEWEST_ID: i64 = 90_000;

    fn upload_time(torrent_id: i64) -> i64 {
        NEWEST_TIME - (NEWEST_ID - torrent_id) * 60
    }

    fn published_at(torrent_id: i64) -> String {
        DateTime::from_timestamp(upload_time(torrent_id), 0)
            .unwrap()
            .to_rfc3339()
    }

    /// The member of an answer's `torrents` for one torrent.
    fn member(key: &str, torrent_id: i64) -> String {
        format!(
            r#""{key}":{{"GroupName":"Synthetic","GroupID":1,"TorrentID":{torrent_id},"SeriesID":1,"Series":"Synthetic","SeriesBanner":"","SeriesPoster":"","YoutubeTrailer":"","Category":"Episode","Snatched":0,"Seeders":1,"Leechers":0,"Source":"HDTV","Container":"MKV","Codec":"H.264","Resolution":"720p","Origin":"Scene","ReleaseName":"Synthetic.{torrent_id}","Size":1,"Time":{},"TvdbID":1,"TvrageID":1,"ImdbID":"1","InfoHash":"ab","DownloadURL":"https://btn.example.invalid/{torrent_id}"}}"#,
            upload_time(torrent_id)
        )
    }

    fn answer(members: &[String], results: usize) -> String {
        format!(
            r#"{{"result":{{"torrents":{{{}}},"results":"{results}"}}}}"#,
            members.join(",")
        )
    }

    /// The answer for page `index` of a feed that lists ids newest first,
    /// `PAGE_SIZE` a page, with more pages after it while `more` says so.
    fn feed_page(index: usize, more: bool) -> String {
        let newest = NEWEST_ID - (index * PAGE_SIZE) as i64;
        let members: Vec<String> = (0..PAGE_SIZE as i64)
            .map(|n| member(&(newest - n).to_string(), newest - n))
            .collect();
        answer(&members, (index + 1) * PAGE_SIZE + usize::from(more))
    }

    fn marker(identity: Option<&str>, published: String) -> PluginRssCatchUp {
        PluginRssCatchUp {
            last_seen_published_at: published,
            last_seen_identity: identity.map(str::to_string),
        }
    }

    const BASE_URL: &str = "https://btn.example.invalid/";

    type Call = (Option<String>, Option<String>, usize);

    /// Run a catch-up poll against a scripted feed, recording each request as
    /// (`Id`, `Age`, offset).
    fn run_catch_up(
        marker: &PluginRssCatchUp,
        respond: impl Fn(&BtnQuery, usize) -> Result<String, Error>,
    ) -> (Result<SearchResponse, Error>, Vec<Call>) {
        let calls = RefCell::new(Vec::new());
        let outcome = canned_host::run(collect_rows(async |rows: &mut RowSink| {
            catch_up_search(
                marker,
                BASE_URL,
                async |query, offset| {
                    calls
                        .borrow_mut()
                        .push((query.id.clone(), query.age.clone(), offset));
                    respond(query, offset)
                },
                || true,
                rows,
            )
            .await
        }));
        (outcome, calls.into_inner())
    }

    fn partial_results(error: &Error) -> (&SearchResponse, IndexerSearchIncompleteReason) {
        let structured = error
            .downcast_ref::<StructuredPluginError>()
            .expect("typed plugin error");
        match &structured.plugin_error().details {
            Some(PluginErrorDetails::IndexerSearch(IndexerSearchPluginError::PartialResults {
                response,
                reason,
                ..
            })) => (response, *reason),
            other => panic!("expected partial results, got {other:?}"),
        }
    }

    fn rss_request(marker: Option<PluginRssCatchUp>) -> SearchRequest {
        SearchRequest {
            rss_catch_up: marker,
            ..SearchRequest::default()
        }
    }

    #[test]
    fn recent_poll_without_a_marker_keeps_its_single_query() {
        let req = rss_request(None);

        assert!(catch_up_marker(&req).is_none());
        let queries = build_queries(&req);
        assert_eq!(queries.len(), 1);
        assert_eq!(queries[0].age.as_deref(), Some("<=86400"));
        assert_eq!(queries[0].id, None);
    }

    #[test]
    fn marker_on_a_criteria_search_is_ignored() {
        let req = SearchRequest {
            ids: HashMap::from([("tvdb_id".to_string(), "12345".to_string())]),
            ..rss_request(Some(marker(Some("BTN-1"), published_at(1))))
        };

        assert!(catch_up_marker(&req).is_none());
    }

    #[test]
    fn marker_naming_a_btn_torrent_starts_below_its_id_then_falls_back_to_a_day() {
        let queries = catch_up_queries(&marker(Some("BTN-5000"), published_at(5000)));

        assert_eq!(queries.len(), 2);
        assert_eq!(queries[0].id.as_deref(), Some(">=4900"));
        assert_eq!(queries[0].age, None);
        assert_eq!(queries[1].id, None);
        assert_eq!(queries[1].age.as_deref(), Some("<=86400"));

        let wire = serde_json::to_value(&queries[0]).unwrap();
        assert_eq!(wire, serde_json::json!({ "Id": ">=4900" }));
    }

    #[test]
    fn marker_without_a_btn_identity_pages_the_last_day() {
        for identity in [None, Some("https://tracker.invalid/other/5000")] {
            let queries = catch_up_queries(&marker(identity, published_at(5000)));
            assert_eq!(queries.len(), 1);
            assert_eq!(queries[0].age.as_deref(), Some("<=86400"));
        }
    }

    #[test]
    fn catch_up_stops_at_the_page_holding_the_marked_release() {
        // The marked release sits on the third page.
        let last_seen = NEWEST_ID - 2 * PAGE_SIZE as i64 - 5;
        let marker = marker(Some(&format!("BTN-{last_seen}")), published_at(last_seen));

        let (outcome, calls) =
            run_catch_up(&marker, |_, offset| Ok(feed_page(offset / PAGE_SIZE, true)));

        let response = outcome.expect("complete catch-up");
        assert_eq!(response.results.len(), 3 * PAGE_SIZE);
        let offsets: Vec<usize> = calls.iter().map(|call| call.2).collect();
        assert_eq!(offsets, vec![0, PAGE_SIZE, 2 * PAGE_SIZE]);
        assert!(calls.iter().all(|call| call.0.is_some()));
    }

    #[test]
    fn catch_up_stops_once_a_page_reaches_back_past_the_marker_time() {
        // No identity: only the time. The second page's oldest release is
        // older than the marker.
        let last_seen = NEWEST_ID - PAGE_SIZE as i64 - 10;
        let marker = marker(None, published_at(last_seen));

        let (outcome, calls) =
            run_catch_up(&marker, |_, offset| Ok(feed_page(offset / PAGE_SIZE, true)));

        assert_eq!(outcome.expect("complete").results.len(), 2 * PAGE_SIZE);
        assert_eq!(calls.len(), 2);
        assert!(
            calls
                .iter()
                .all(|call| call.1.as_deref() == Some("<=86400"))
        );
    }

    #[test]
    fn catch_up_stops_at_the_last_page_btn_reports() {
        let marker = marker(None, published_at(1));

        let (outcome, calls) = run_catch_up(&marker, |_, offset| {
            let index = offset / PAGE_SIZE;
            Ok(feed_page(index, index < 1))
        });

        assert_eq!(outcome.expect("complete").results.len(), 2 * PAGE_SIZE);
        assert_eq!(calls.len(), 2);
    }

    #[test]
    fn catch_up_reports_the_page_ceiling_with_everything_it_read() {
        let marker = marker(Some("BTN-1"), published_at(1));

        let (outcome, calls) =
            run_catch_up(&marker, |_, offset| Ok(feed_page(offset / PAGE_SIZE, true)));

        assert_eq!(calls.len(), MAX_PAGES);
        let error = outcome.expect_err("ceiling reached before the marker");
        let (response, reason) = partial_results(&error);
        assert_eq!(reason, IndexerSearchIncompleteReason::PageCeilingReached);
        assert_eq!(response.results.len(), MAX_PAGES * PAGE_SIZE);
    }

    #[test]
    fn a_later_page_failure_keeps_the_pages_already_read() {
        let marker = marker(None, published_at(1));

        let (outcome, calls) = run_catch_up(&marker, |_, offset| {
            if offset == 0 {
                Ok(feed_page(0, true))
            } else {
                Err(Error::msg("BTN API returned HTTP 502"))
            }
        });

        assert_eq!(calls.len(), 2);
        let error = outcome.expect_err("incomplete");
        let (response, reason) = partial_results(&error);
        assert_eq!(reason, IndexerSearchIncompleteReason::UpstreamFailure);
        assert_eq!(response.results.len(), PAGE_SIZE);
    }

    #[test]
    fn a_deadline_close_to_expiry_returns_the_pages_already_read() {
        let marker = marker(Some("BTN-1"), published_at(1));
        let calls = RefCell::new(0usize);

        let outcome = canned_host::run(collect_rows(async |rows: &mut RowSink| {
            catch_up_search(
                &marker,
                BASE_URL,
                async |_, offset| {
                    *calls.borrow_mut() += 1;
                    Ok(feed_page(offset / PAGE_SIZE, true))
                },
                || *calls.borrow() < 2,
                rows,
            )
            .await
        }));

        assert_eq!(*calls.borrow(), 2);
        let error = outcome.expect_err("deadline nears before the marker");
        let (response, reason) = partial_results(&error);
        assert_eq!(reason, IndexerSearchIncompleteReason::PageCeilingReached);
        assert_eq!(response.results.len(), 2 * PAGE_SIZE);
    }

    #[test]
    fn a_first_page_failure_is_the_plain_error() {
        let marker = marker(None, published_at(1));

        let (outcome, _) =
            run_catch_up(&marker, |_, _| Err(Error::msg("BTN API returned HTTP 502")));

        let error = outcome.expect_err("failed");
        assert!(error.downcast_ref::<StructuredPluginError>().is_none());
        assert!(error.to_string().contains("502"));
    }

    #[test]
    fn an_empty_id_tier_falls_through_to_the_last_day() {
        let last_seen = NEWEST_ID - 3;
        let marker = marker(Some(&format!("BTN-{last_seen}")), published_at(last_seen));

        let (outcome, calls) = run_catch_up(&marker, |query, _| {
            if query.id.is_some() {
                Ok(answer(&[], 0))
            } else {
                Ok(feed_page(0, true))
            }
        });

        assert_eq!(outcome.expect("complete").results.len(), PAGE_SIZE);
        assert_eq!(calls.len(), 2);
        assert!(calls[0].0.is_some());
        assert_eq!(calls[1].1.as_deref(), Some("<=86400"));
    }

    #[test]
    fn a_marker_with_no_usable_time_or_identity_reads_one_page() {
        let marker = marker(None, "not a time".to_string());

        let (outcome, calls) =
            run_catch_up(&marker, |_, offset| Ok(feed_page(offset / PAGE_SIZE, true)));

        assert_eq!(outcome.expect("complete").results.len(), PAGE_SIZE);
        assert_eq!(calls.len(), 1);
    }

    /// A host that answers every HTTP request on this thread with one canned
    /// response, so a handler runs end to end without a network.
    mod canned_host {
        use std::cell::RefCell;
        use std::collections::HashMap;
        use std::future::Future;
        use std::pin::Pin;
        use std::task::{Context, Poll, Waker};

        use scryer_plugin_pdk::runtime::{
            HostError, HostRuntime, PluginHttpFieldsResponse, PluginHttpRequest,
            install_host_runtime,
        };

        #[derive(Default)]
        struct Canned {
            active: bool,
            config: HashMap<String, String>,
            status: u16,
            body: String,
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
                            body: canned.body.clone().into_bytes(),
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

        /// Answer every request on this thread with `status` and `body`, and
        /// serve `config` as the instance settings.
        pub fn answer(config: &[(&str, &str)], status: u16, body: &str) {
            install_host_runtime(&HOST);
            CANNED.with(|canned| {
                *canned.borrow_mut() = Canned {
                    active: true,
                    config: config
                        .iter()
                        .map(|(key, value)| (key.to_string(), value.to_string()))
                        .collect(),
                    status,
                    body: body.to_string(),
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

    fn query_error(status: u16, body: &str) -> PluginError {
        canned_host::answer(&[], status, body);
        let error = canned_host::run(async {
            let body = post_query(BASE_URL, "synthetic-key", &recent_query(), 0).await?;
            read_answer(&Document::from_text(&body), false).map(drop)
        })
        .err()
        .expect("the query fails");
        scryer_plugin_pdk::error::plugin_error_from(&error)
    }

    #[test]
    fn a_rejected_api_key_reaches_the_host_as_invalid_api_key() {
        let error = query_error(
            200,
            r#"{"jsonrpc":"2.0","id":"scryer","error":{"code":-32001,"message":"Invalid API Key"}}"#,
        );
        assert_eq!(error.code, PluginErrorCode::from(codes::INVALID_API_KEY));
        assert!(!error.public_message.contains("Invalid API Key"));

        let error = query_error(401, "");
        assert_eq!(error.code, PluginErrorCode::from(codes::INVALID_API_KEY));
    }

    #[test]
    fn an_error_states_its_code_and_message_and_nothing_else() {
        let error = query_error(
            200,
            r#"{"error":{"code":-32603,"message":"Internal error","data":"synthetic-secret"}}"#,
        );
        assert_eq!(error.code, PluginErrorCode::Temporary);
        let debug = error.debug_message.as_deref().unwrap_or_default();
        assert!(
            debug.contains("BTN API returned error -32603: Internal error"),
            "{debug}"
        );
        assert!(!debug.contains("synthetic-secret"), "{debug}");

        let error = query_error(200, r#"{"error":"Invalid API Key"}"#);
        assert_eq!(error.code, PluginErrorCode::from(codes::INVALID_API_KEY));
        let debug = error.debug_message.as_deref().unwrap_or_default();
        assert!(!debug.contains("Invalid API Key"), "{debug}");
    }

    #[test]
    fn the_hourly_call_limit_is_quota_exceeded() {
        let error = query_error(503, "");
        assert_eq!(error.code, PluginErrorCode::from(codes::QUOTA_EXCEEDED));
        let error = query_error(
            200,
            r#"{"jsonrpc":"2.0","id":"scryer","error":{"code":-32002,"message":"Call Limit Exceeded"}}"#,
        );
        assert_eq!(error.code, PluginErrorCode::from(codes::QUOTA_EXCEEDED));
    }

    #[test]
    fn other_failures_carry_their_codes() {
        assert_eq!(
            query_error(404, "").code,
            PluginErrorCode::from(codes::ENDPOINT_NOT_FOUND)
        );
        assert_eq!(query_error(429, "").code, PluginErrorCode::RateLimited);
        assert_eq!(
            query_error(200, "<html>synthetic</html>").code,
            PluginErrorCode::from(codes::INVALID_RESPONSE)
        );
    }

    #[test]
    fn a_missing_api_key_is_invalid_config() {
        let error = required_config("api_key").expect_err("nothing is configured");
        let error = scryer_plugin_pdk::error::plugin_error_from(&error);
        assert_eq!(error.code, PluginErrorCode::InvalidConfig);
        assert!(error.public_message.contains("api_key"));
    }

    /// The bytes sent keep their member order, escapes and number forms.
    #[test]
    fn request_bodies_are_written_byte_for_byte() {
        const TEXT: &str = "Caf\u{e9} \"Quote\" \\ a/b <i>&\t\u{1}\n\u{1f600}";
        let query = BtnQuery {
            category: Some("Episode".to_string()),
            name: Some(TEXT.to_string()),
            tvdb: Some("78901".to_string()),
            ..BtnQuery::default()
        };
        assert_eq!(
            scryer_plugin_pdk::json::to_string(&query_body("key", &query, 100)).unwrap(),
            r#"{"jsonrpc":"2.0","method":"getTorrents","params":["key",{"Category":"Episode","Name":"Café \"Quote\" \\ a/b <i>&\t\u0001\n😀","Tvdb":"78901"},100,100],"id":"scryer"}"#
        );
    }

    /// Searches against one answer, and gives the titles pushed with the
    /// outcome.
    fn search_page(body: &str, limit: usize) -> (Vec<String>, Result<SearchResponse, Error>) {
        canned_host::answer(&[], 200, body);
        let mut rows = RowSink::collecting();
        let request = SearchRequest {
            limit,
            ..rss_request(None)
        };
        let outcome =
            canned_host::run(search_tiers(BASE_URL, "synthetic-key", &request, &mut rows));
        let titles = rows
            .into_collected()
            .into_iter()
            .map(|row| row.title)
            .collect();
        (titles, outcome)
    }

    fn unreadable(outcome: Result<SearchResponse, Error>) -> Option<String> {
        let error = scryer_plugin_pdk::error::plugin_error_from(
            &outcome.expect_err("the answer is refused"),
        );
        assert_eq!(error.code, PluginErrorCode::from(codes::INVALID_RESPONSE));
        error.debug_message
    }

    #[test]
    fn a_page_is_pushed_once_each_in_the_order_sent_up_to_the_limit() {
        let body = answer(
            &[
                member("9", 3),
                member("2", 1),
                member("3", 1),
                member("4", 2),
            ],
            4,
        );
        let (titles, outcome) = search_page(&body, 0);
        outcome.expect("the answer is read");
        assert_eq!(titles, ["Synthetic.3", "Synthetic.1", "Synthetic.2"]);
        let (titles, outcome) = search_page(&body, 2);
        outcome.expect("the answer is read");
        assert_eq!(titles, ["Synthetic.3", "Synthetic.1"]);
    }

    #[test]
    fn a_page_cut_inside_a_torrent_fails_with_its_place() {
        let whole = answer(&[member("1", 1), member("2", 2)], 2);
        let cut = &whole[..whole.rfind("InfoHash").unwrap()];
        let (titles, outcome) = search_page(cut, 0);
        assert!(titles.is_empty());
        assert_eq!(
            unreadable(outcome).as_deref(),
            Some("JSON input ended early at line 1 column 853: EOF while parsing")
        );
    }

    #[test]
    fn a_torrent_that_does_not_decode_fails_the_answer_wherever_it_stands() {
        let bad = r#""2":{"GroupID":"x"}"#.to_string();
        // Past the limit, and under a total of none.
        for (limit, results) in [(1, 2), (0, 0)] {
            let body = answer(&[member("1", 1), bad.clone()], results);
            assert_eq!(
                unreadable(search_page(&body, limit).1).as_deref(),
                Some("JSON does not match the expected shape at line 1 column 488")
            );
        }
        // Beside an error of BTN's own.
        let body = format!(
            r#"{{"error":{{"code":-32001,"message":"Invalid API Key"}},"result":{{"torrents":{{{bad}}},"results":1}}}}"#
        );
        assert_eq!(
            unreadable(search_page(&body, 0).1).as_deref(),
            Some("JSON does not match the expected shape at line 1 column 94")
        );
    }

    #[test]
    fn a_later_page_that_fails_gives_the_partial_answer_none_of_its_rows() {
        let marker = marker(None, published_at(1));
        let (outcome, calls) = run_catch_up(&marker, |_, offset| {
            Ok(if offset == 0 {
                feed_page(0, true)
            } else {
                answer(&[member("1", 1), r#""2":{"GroupID":"x"}"#.to_string()], 500)
            })
        });
        assert_eq!(calls.len(), 2);
        let error = outcome.expect_err("incomplete");
        let (response, reason) = partial_results(&error);
        assert_eq!(reason, IndexerSearchIncompleteReason::UpstreamFailure);
        assert_eq!(response.results.len(), PAGE_SIZE);
    }
}
