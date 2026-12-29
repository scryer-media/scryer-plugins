//! PassThePopcorn (`passthepopcorn.me`) indexer.
//!
//! Developed against Prowlarr's `NzbDrone.Core/Indexers/Definitions/PassThePopcorn`
//! (`PassThePopcorn`, `PassThePopcornRequestGenerator`, `PassThePopcornParser`,
//! `PassThePopcornSettings`, `PassThePopcornApi`, and `PTPFixture`) and modelled
//! on Scryer's `hdbits` indexer plugin.
//!
//! Shape of the integration:
//!
//! * one JSON search endpoint, `GET {base_url}/torrents.php`, authenticated with
//!   `ApiUser` and `ApiKey` headers (generated at *Profile -> Security*);
//! * query parameters follow `PassThePopcornRequestGenerator`:
//!   `searchstr=<ttID or search term>` (omitted on recent/RSS feeds),
//!   `freetorrent=1` when `freeleech_only` is enabled,
//!   `scene=2` when `golden_popcorn_only` is enabled,
//!   `order_by=time`, `order_way=desc`, `action=advanced`, `json=noredirect`,
//!   `grouping=0`, `filter_cat[<id>]=1` for mapped PTP categories (`1..=6`),
//!   and `page=<1-based page>` when paging beyond the first page;
//! * requests are organised as **tiers** (`IndexerPageableRequestChain`): the
//!   IMDb `tt` id tier runs first and the free-text tier only runs when the tier
//!   before it produced nothing;
//! * responses are grouped by movie (`{ TotalResults, Movies: [{ Title, Year,
//!   ImdbId, GroupId, Torrents: [...] }], AuthKey, PassKey }`), with up to 50
//!   torrents per page (`PassThePopcorn.PageSize => 50`);
//! * downloads use `torrents.php?action=download&id=<Id>` (plus `authkey` and
//!   `torrent_pass` when `AuthKey`/`PassKey` are returned in the response), and
//!   the plugin also implements the `grab` action so Scryer can fetch `.torrent`
//!   files directly with `ApiUser`/`ApiKey` headers as Prowlarr's
//!   `PassThePopcorn.GetDownloadRequest` does.

use scryer_plugin_pdk::held::{self, HeldBody, HeldError, HeldHttpError, HeldPayload};
use scryer_plugin_pdk::json::{JsonError, content_type, describe_answer};
use std::collections::{BTreeMap, HashMap, HashSet};

use scryer_plugin_pdk::component::{self, RowSink, StartRateGate};
use scryer_plugin_pdk::json::lazy::{Document, Elements, ElementsOr, Refused};
use scryer_plugin_pdk::json::loose::Loose;
use scryer_plugin_pdk::json::loose_object;
use scryer_plugin_pdk::json::shape::ObjectOr;
use scryer_plugin_pdk::*;
use scryer_plugin_sdk::command::PluginActionRequest;
use scryer_plugin_sdk::current_sdk_constraint;
use scryer_plugin_sdk::{
    ConfigFieldDef, ConfigFieldRole, ConfigFieldType, IndexerCapabilities as Capabilities,
    IndexerCategoryDescriptor, IndexerCategoryModel, IndexerCategoryValueKind, IndexerDescriptor,
    IndexerFeedMode, IndexerLimitCapabilities, IndexerProtocol, IndexerResponseFeatures,
    IndexerSearchIncompleteReason, IndexerSearchInput, IndexerSearchInvalidResponseKind,
    IndexerSearchPluginError, IndexerSourceKind, IndexerTorrentCapabilities, PluginDescriptor,
    PluginErrorCode, PluginErrorDetails, PluginRssCatchUp, PluginScoringPolicy,
    PluginSearchRequest as SearchRequest, PluginSearchRequestKind,
    PluginSearchResponse as SearchResponse, PluginSearchResult as SearchResult, ProviderDescriptor,
    SDK_VERSION, derive_indexer_flags, torrent_result,
};
use serde::Deserialize;
use serde_json::Value;

const DEFAULT_BASE_URL: &str = "https://passthepopcorn.me";
/// Prowlarr `PassThePopcorn.PageSize => 50`.
const MAX_PAGE_SIZE: usize = 50;
/// Prowlarr `PassThePopcornRequestGenerator.MaxPages = 30`.
const MAX_CATCH_UP_PAGES: usize = 30;
/// Prowlarr `PassThePopcorn.RateLimit => TimeSpan.FromSeconds(4)`.
const RATE_LIMIT_SECONDS: i64 = 4;
const REQUEST_INTERVAL_MS: u64 = 4_000;
/// Time an RSS catch-up keeps in hand before the operation deadline.
const CATCH_UP_DEADLINE_RESERVE_MS: u64 = 20_000;
/// Fallback window when a 429 carries no `Retry-After` header.
const RATE_LIMITED_FALLBACK_SECONDS: i64 = 3_600;
const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
const MAX_TORRENT_BYTES: u64 = 16 * 1024 * 1024;
/// How much of an answer that is not a torrent is read to say what it is.
const OPENING_BYTES: usize = 64 * 1024;
const USER_AGENT: &str = concat!("scryer-passthepopcorn-indexer/", env!("CARGO_PKG_VERSION"));
const TORRENT_MIME_TYPE: &str = "application/x-bittorrent";

/// Provider-specific error codes surfaced on `PluginErrorCode::Custom`.
mod codes {
    pub const INVALID_PASSKEY: &str = "passthepopcorn.invalid_credentials";
    pub const ENDPOINT_NOT_FOUND: &str = "passthepopcorn.endpoint_not_found";
    pub const INVALID_RESPONSE: &str = "passthepopcorn.invalid_response";
}

// ---------------------------------------------------------------------------
// Published category table
// ---------------------------------------------------------------------------

/// Prowlarr `PassThePopcornParser.GetCapabilities` (`PassThePopcornParser.cs:195-199`)
/// plus PTP's official API documentation (`filter_cat[1]`..`filter_cat[6]`):
/// 1 -> Feature Film (Movies)
/// 2 -> Short Film (Movies)
/// 3 -> Miniseries (Movies)
/// 4 -> Stand-up Comedy (Movies)
/// 5 -> Live Performance (Movies)
/// 6 -> Movie Collection (Movies)
const CATEGORY_LABELS: &[(i64, &str)] = &[
    (1, "Feature Film"),
    (2, "Short Film"),
    (3, "Miniseries"),
    (4, "Stand-up Comedy"),
    (5, "Live Performance"),
    (6, "Movie Collection"),
];

/// Prowlarr's Newznab category mappings for PassThePopcorn: all 6 categories map
/// to `NewznabStandardCategory.Movies` (`2000`).
const NEWZNAB_CATEGORY_MAP: &[(i64, i64)] = &[
    (1, 2000),
    (2, 2000),
    (3, 2000),
    (4, 2000),
    (5, 2000),
    (6, 2000),
];

fn category_descriptors() -> Vec<IndexerCategoryDescriptor> {
    CATEGORY_LABELS
        .iter()
        .map(|(id, label)| IndexerCategoryDescriptor {
            value: id.to_string(),
            label: Some((*label).to_string()),
            value_kind: IndexerCategoryValueKind::Numeric,
            facets: vec!["movie".to_string()],
        })
        .collect()
}

fn category_label(id: i64) -> Option<&'static str> {
    CATEGORY_LABELS
        .iter()
        .find(|(code, _)| *code == id)
        .map(|(_, label)| *label)
}

// ---------------------------------------------------------------------------
// Plugin descriptor
// ---------------------------------------------------------------------------

fn build_descriptor() -> PluginDescriptor {
    PluginDescriptor {
        id: "passthepopcorn".to_string(),
        name: "PassThePopcorn Indexer".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        sdk_version: SDK_VERSION.to_string(),
        sdk_constraint: current_sdk_constraint(),
        socket_permissions: vec![],
        settings: vec![],
        provider: ProviderDescriptor::Indexer(IndexerDescriptor {
            provider_type: "passthepopcorn".to_string(),
            provider_aliases: vec![
                "ptp".to_string(),
                "pass-the-popcorn".to_string(),
                "pass_the_popcorn".to_string(),
                "passthepopcorn.me".to_string(),
            ],
            provider_profiles: vec![],
            search_semantics_version: Some(2),
            strategy_plan: Some(scryer_plugin_sdk::IndexerStrategyPlanCapability {
                version: 1,
                max_parallel_strategies: 2,
            }),
            source_kind: IndexerSourceKind::Torrent,
            capabilities: Capabilities {
                resolve_network_endpoints: false,
                http: None,
                dynamic_config_fields: None,
                supported_ids: HashMap::from([("movie".to_string(), vec!["imdb_id".to_string()])]),
                deduplicates_aliases: false,
                season_param: None,
                episode_param: None,
                query_param: Some("searchstr".to_string()),
                supported_query_facets: vec!["movie".to_string()],
                search: true,
                imdb_search: true,
                tvdb_search: false,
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
                    IndexerSearchInput::TitleQuery,
                    IndexerSearchInput::IdQuery,
                    IndexerSearchInput::Limit,
                ],
                supported_external_ids: vec!["imdb_id".to_string()],
                category_model: Some(IndexerCategoryModel {
                    value_kinds: vec![IndexerCategoryValueKind::Numeric],
                    separate_anime_categories: false,
                    provider_category_metadata: true,
                    categories: category_descriptors(),
                }),
                limits: Some(IndexerLimitCapabilities {
                    page_size: Some(MAX_PAGE_SIZE as u32),
                    max_page_size: Some(MAX_PAGE_SIZE as u32),
                    max_pages: Some(1),
                    rate_limit_hint_seconds: Some(RATE_LIMIT_SECONDS as u32),
                    api_quota_supported: false,
                    grab_quota_supported: false,
                    paged_search: false,
                }),
                torrent: Some(IndexerTorrentCapabilities {
                    reports_seeders: true,
                    reports_peers: true,
                    reports_leechers: true,
                    reports_info_hash: true,
                    reports_magnet_uri: false,
                    reports_volume_factors: true,
                    supports_private_tracker_flags: true,
                    supports_seed_requirements: true,
                }),
                response_features: Some(IndexerResponseFeatures {
                    languages: false,
                    subtitles: false,
                    grabs: true,
                    votes: false,
                    comments: false,
                    info_url: true,
                    guid: true,
                    raw_provider_metadata: true,
                    password_hint: false,
                    protection_hint: false,
                }),
                ..Capabilities::default()
            },
            scoring_policies: vec![
                PluginScoringPolicy {
                    name: "ptp_golden_popcorn_bonus".to_string(),
                    rego_source: r#"package scryer.rules.user.plugin_ptp_golden_popcorn_bonus
import rego.v1

score_entry["ptp_golden_popcorn_bonus"] := 350 if {
    input.release.extra.golden_popcorn == true
    input.release.extra.boost_golden_popcorn != false
}
"#
                    .to_string(),
                    applied_facets: vec!["movie".to_string()],
                },
                PluginScoringPolicy {
                    name: "ptp_checked_release_bonus".to_string(),
                    rego_source: r#"package scryer.rules.user.plugin_ptp_checked_release_bonus
import rego.v1

score_entry["ptp_checked_release_bonus"] := 100 if {
    input.release.extra.checked == true
    input.release.extra.boost_checked_releases != false
}
"#
                    .to_string(),
                    applied_facets: vec!["movie".to_string()],
                },
            ],
            config_fields: config_fields(),
            allowed_hosts: vec![],
            rate_limit_seconds: Some(RATE_LIMIT_SECONDS),
        }),
    }
}

/// Prowlarr `PassThePopcornSettings` (`PassThePopcornSettings.cs`):
/// - `BaseUrl` (default `https://passthepopcorn.me`)
/// - `ApiUser` (`APIUser`, privacy `UserName`, generated in Profile -> Security)
/// - `ApiKey` (`APIKey`, privacy `ApiKey`, generated in Profile -> Security)
/// - `FreeleechOnly` (`Search Freeleech Only`, default `false`)
/// - `GoldenPopcornOnly` (`Search Golden Popcorn Only`, default `false`)
/// - `MinimumSeeders` (default `1`)
/// - `SeedCriteria` (`seed_ratio`, `seed_time_minutes`)
fn config_fields() -> Vec<ConfigFieldDef> {
    vec![
        connection_field(
            "base_url",
            "Base URL",
            true,
            Some(DEFAULT_BASE_URL),
            Some("PassThePopcorn base URL (default https://passthepopcorn.me)"),
        ),
        field(
            "api_user",
            "API User",
            ConfigFieldType::Password,
            true,
            None,
            Some("PassThePopcorn API User (ApiUser header); generated in Profile -> Security"),
        ),
        field(
            "api_key",
            "API Key",
            ConfigFieldType::Password,
            true,
            None,
            Some("PassThePopcorn API Key (ApiKey header); generated in Profile -> Security"),
        ),
        field(
            "freeleech_only",
            "Search Freeleech Only",
            ConfigFieldType::Bool,
            false,
            Some("false"),
            Some(
                "Search freeleech torrents only (freetorrent=1; restricted on PTP to Power User+ and Donors)",
            ),
        ),
        field(
            "golden_popcorn_only",
            "Search Golden Popcorn Only",
            ConfigFieldType::Bool,
            false,
            Some("false"),
            Some("Search Golden Popcorn torrents only (scene=2)"),
        ),
        field(
            "boost_golden_popcorn",
            "Boost Golden Popcorn Release Scores",
            ConfigFieldType::Bool,
            false,
            Some("true"),
            Some("Rank Golden Popcorn releases higher (+350 score bonus)"),
        ),
        field(
            "boost_checked_releases",
            "Boost Checked Release Scores",
            ConfigFieldType::Bool,
            false,
            Some("true"),
            Some("Rank staff-checked releases higher (+100 score bonus)"),
        ),
        field(
            "minimum_seeders",
            "Minimum Seeders",
            ConfigFieldType::Number,
            false,
            Some("1"),
            Some("Minimum seeders preference for host-side release decisions"),
        ),
        field(
            "seed_ratio",
            "Seed Ratio",
            ConfigFieldType::Number,
            false,
            None,
            Some("Minimum seed ratio required before the download client removes the torrent"),
        ),
        field(
            "seed_time_minutes",
            "Seed Time (minutes)",
            ConfigFieldType::Number,
            false,
            None,
            Some(
                "Minimum seed time in minutes required before the download client removes the torrent",
            ),
        ),
    ]
}

// ---------------------------------------------------------------------------
// Search & Action
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
struct GrabPayload {
    #[serde(default, alias = "url", alias = "link")]
    download_url: String,
}

impl GrabPayload {
    /// From the payload the SDK already decoded.
    fn read(value: Value) -> Result<Self, JsonError> {
        if let Value::String(download_url) = value {
            return Ok(Self { download_url });
        }
        Self::deserialize(value).map_err(JsonError::from)
    }
}

async fn search(request: SearchRequest, rows: &mut RowSink) -> FnResult<SearchResponse> {
    let config = PassThePopcornConfig::from_host()?;
    if let Some(marker) = catch_up_marker(&request) {
        let Some(query) = build_query_tiers(&config, &request).into_iter().next() else {
            return Ok(SearchResponse::default());
        };
        return catch_up_search(
            marker,
            &config,
            async |page| get_query(&config, &page_query(&query, page)).await,
            has_time_for_a_page,
            rows,
        )
        .await;
    }
    let limit = result_limit(&request);

    // Prowlarr's tier chain (`IndexerPageableRequestChain`): run the IMDb ID
    // tier first, and only fall through to the free-text tier when the prior
    // tier produced nothing.
    for query in build_query_tiers(&config, &request) {
        let body = get_query(&config, &query).await?;
        let mut seen = SeenReleases::default();
        let mut produced = false;
        for row in response_rows(&config, &Document::new(&body), false)? {
            let Some(result) = row? else { continue };
            produced = true;
            if rows.pushed() < limit && seen.is_new(&result) {
                rows.push(result).await?;
            }
        }
        if produced {
            break;
        }
    }

    Ok(SearchResponse::default())
}

async fn handle_action(req: PluginActionRequest) -> FnResult<component::HeldGrabReply> {
    let action = req.action.trim();
    if action != "grab" {
        return Err(component::structured_plugin_error(
            component::action_unsupported(action),
        ));
    }

    let payload = GrabPayload::read(req.payload).map_err(|error| {
        typed_error(
            PluginErrorCode::Permanent,
            "PassThePopcorn grab action received an invalid payload".to_string(),
            format!("invalid grab payload: {error}"),
            None,
            None,
        )
    })?;

    let config = PassThePopcornConfig::from_host()?;
    let grab = download_torrent(&config, &payload.download_url).await?;
    Ok(component::HeldGrabReply {
        url: grab.resolved_url,
        method: None,
        headers: None,
        body: grab.torrent,
        file: Some(component::GrabFile {
            file_name: grab.filename,
            content_type: TORRENT_MIME_TYPE.to_string(),
        }),
    })
}

// ---------------------------------------------------------------------------
// RSS catch-up
// ---------------------------------------------------------------------------

fn catch_up_marker(request: &SearchRequest) -> Option<&PluginRssCatchUp> {
    request
        .rss_catch_up
        .as_ref()
        .filter(|_| is_recent_request(request))
}

fn page_query(query: &TorrentQuery, page_index: usize) -> TorrentQuery {
    TorrentQuery {
        // Prowlarr `PassThePopcornRequestGenerator`: page is 1-based (`offset / 50 + 1`).
        // The first page (`page_index == 0`) omits `page` so it matches the standard
        // single-page query.
        page: (page_index > 0).then_some(page_index + 1),
        ..query.clone()
    }
}

fn has_time_for_a_page() -> bool {
    scryer_plugin_pdk::component::operation_deadline_monotonic_ms()
        .saturating_sub(scryer_plugin_pdk::component::monotonic_now_ms())
        >= CATCH_UP_DEADLINE_RESERVE_MS
}

/// The body of one page and one of its movies are in memory at a time.
async fn catch_up_search(
    marker: &PluginRssCatchUp,
    config: &PassThePopcornConfig,
    fetch: impl AsyncFn(usize) -> Result<Vec<u8>, Error>,
    has_time: impl Fn() -> bool,
    rows: &mut RowSink,
) -> Result<SearchResponse, Error> {
    let mut seen = SeenReleases::default();
    let mut stopped: Option<(IndexerSearchIncompleteReason, Option<i64>, String)> = None;
    for page in 0..MAX_CATCH_UP_PAGES {
        if page > 0 && !has_time() {
            stopped = Some((
                IndexerSearchIncompleteReason::PageCeilingReached,
                None,
                format!(
                    "PassThePopcorn RSS catch-up stopped after {page} page(s) before the operation deadline"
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
        let body = match fetch(page).await {
            Ok(body) => body,
            Err(error) => {
                stopped = Some(failed(error)?);
                break;
            }
        };
        let body = Document::new(&body);
        // No row of a page that fails is in a partial answer, so a later page
        // is proved sound before its first row goes out.
        let page_rows = match response_rows(config, &body, page > 0) {
            Ok(page_rows) => page_rows,
            Err(error) => {
                stopped = Some(failed(error)?);
                break;
            }
        };
        let mut reach = MarkerReach::new(marker);
        let mut sent = 0;
        let mut releases = 0;
        for row in page_rows {
            let row = row?;
            // A row that is no release still counts toward a full page.
            sent += 1;
            let Some(result) = row else { continue };
            releases += 1;
            reach.see(&result);
            if seen.is_new(&result) {
                rows.push(result).await?;
            }
        }
        let more = sent >= MAX_PAGE_SIZE && releases > 0;
        if reach.reached || !more {
            break;
        }
        if page + 1 == MAX_CATCH_UP_PAGES {
            stopped = Some((
                IndexerSearchIncompleteReason::PageCeilingReached,
                None,
                format!(
                    "PassThePopcorn RSS catch-up read {MAX_CATCH_UP_PAGES} pages without reaching the \
                     previous poll"
                ),
            ));
        }
    }
    let response = SearchResponse::default();
    match stopped {
        None => Ok(response),
        Some((reason, retry_after_seconds, detail)) => Err(incomplete_search_error(
            response,
            reason,
            retry_after_seconds,
            detail,
        )),
    }
}

/// Whether a page reaches the release the previous poll ended on: it holds
/// that release, or something published before it. A marker whose time cannot
/// be read and that names no release gives nothing to page toward, so the
/// first page is the whole poll, as it was before catch-up existed.
struct MarkerReach<'m> {
    marker: &'m PluginRssCatchUp,
    last_seen: Option<i64>,
    reached: bool,
}

impl<'m> MarkerReach<'m> {
    fn new(marker: &'m PluginRssCatchUp) -> Self {
        let last_seen = rfc3339_to_unix(&marker.last_seen_published_at);
        Self {
            marker,
            last_seen,
            reached: last_seen.is_none() && marker.last_seen_identity.is_none(),
        }
    }

    /// Takes one release of the page into account.
    fn see(&mut self, result: &SearchResult) {
        let published = result.published_at.as_deref().and_then(rfc3339_to_unix);
        self.reached |= self.marker.names(result)
            || published
                .zip(self.last_seen)
                .is_some_and(|(published, last_seen)| published < last_seen);
    }
}

fn incomplete_reason(error: &Error) -> (IndexerSearchIncompleteReason, Option<i64>) {
    let Some(structured) = error.downcast_ref::<component::StructuredPluginError>() else {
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
    typed_error(
        code,
        "indexer search did not complete".to_string(),
        detail,
        retry_after_seconds,
        Some(IndexerSearchPluginError::PartialResults {
            response: Box::new(response),
            reason,
            retry_after_seconds,
        }),
    )
}

fn result_limit(request: &SearchRequest) -> usize {
    if request.limit == 0 {
        MAX_PAGE_SIZE
    } else {
        request.limit.min(MAX_PAGE_SIZE)
    }
}

// ---------------------------------------------------------------------------
// Request generation (`PassThePopcornRequestGenerator`)
// ---------------------------------------------------------------------------

/// One request to `GET {base_url}/torrents.php`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct TorrentQuery {
    searchstr: Option<String>,
    freetorrent: bool,
    golden_popcorn: bool,
    categories: Vec<i64>,
    page: Option<usize>,
}

/// Build the tier chain for `request`, mirroring Prowlarr's
/// `PassThePopcornRequestGenerator.GetSearchRequests(MovieSearchCriteria)` and
/// `GetSearchRequests(BasicSearchCriteria)`:
///
/// * **Recent / RSS poll** — one tier with no `searchstr`.
/// * **Movie / basic search** —
///   1. if `imdb_id` is present on a movie search, a tier with
///      `searchstr = FullImdbId` (`tt0076759`);
///   2. if `query` is non-empty, a tier with `searchstr = query` (falling back
///      after the IMDb tier if both were provided).
///
/// If an ID-only search carried no usable IMDb ID and no text query, returns
/// an empty chain rather than dumping the unfiltered recent feed.
fn build_query_tiers(config: &PassThePopcornConfig, request: &SearchRequest) -> Vec<TorrentQuery> {
    if !request_supports_movies(request) {
        return Vec::new();
    }

    let Some(categories) = select_categories(request) else {
        return Vec::new();
    };

    if is_recent_request(request) {
        return vec![TorrentQuery {
            searchstr: None,
            freetorrent: config.freeleech_only,
            golden_popcorn: config.golden_popcorn_only,
            categories,
            page: None,
        }];
    }

    let mut tiers = Vec::new();

    if let Some(imdb_tt) = extract_full_imdb_id(&request.ids) {
        tiers.push(TorrentQuery {
            searchstr: Some(imdb_tt),
            freetorrent: config.freeleech_only,
            golden_popcorn: config.golden_popcorn_only,
            categories: categories.clone(),
            page: None,
        });
    }

    let text = clean_query_text(&request.query);
    if !text.is_empty() {
        // Avoid adding a duplicate tier if the query text is already the exact same IMDb ID.
        if tiers.first().and_then(|first| first.searchstr.as_deref()) != Some(text.as_str()) {
            tiers.push(TorrentQuery {
                searchstr: Some(text),
                freetorrent: config.freeleech_only,
                golden_popcorn: config.golden_popcorn_only,
                categories,
                page: None,
            });
        }
    }

    tiers
}

/// PassThePopcorn is a movie-only tracker. Its official API documentation warns
/// that searching for TV series triggers account blocks and a `429 Too Many
/// Requests` response (`"We are not a TV indexer. "`). Reject non-movie facets,
/// non-movie `context.subject_kind`, `air_date`, seasons/episodes, and common
/// `S01E02` / `S01` TV episode tokens in free-text queries so we never send TV
/// queries upstream. A request that carries TV-style external IDs (`tvdb_id`,
/// `tvmaze_id`, `anidb_id`, `tvrage_id`) without `imdb_id` is also rejected
/// unless its facet or subject kind marks it as a movie, in which case it falls
/// through to the text tier.
fn request_supports_movies(request: &SearchRequest) -> bool {
    let facet = request
        .facet
        .as_deref()
        .map(str::trim)
        .filter(|f| !f.is_empty());
    if let Some(facet) = facet
        && !matches!(
            facet.to_ascii_lowercase().as_str(),
            "movie" | "movies" | "film" | "films"
        )
    {
        return false;
    }
    let explicit_movie = facet.is_some()
        || request.context.as_ref().is_some_and(|context| {
            matches!(
                context.subject_kind,
                scryer_plugin_sdk::PluginSearchSubjectKind::Movie
            )
        });
    if request.season.is_some() || request.episode.is_some() || request.absolute_episode.is_some() {
        return false;
    }
    if let Some(context) = request.context.as_ref() {
        if context.air_date.is_some() {
            return false;
        }
        if !matches!(
            context.subject_kind,
            scryer_plugin_sdk::PluginSearchSubjectKind::Unknown
                | scryer_plugin_sdk::PluginSearchSubjectKind::Movie
        ) {
            return false;
        }
    }
    if !explicit_movie
        && request.ids.keys().any(|key| {
            matches!(
                key.trim().to_ascii_lowercase().as_str(),
                "tvdb_id"
                    | "tvdb"
                    | "tvmaze_id"
                    | "tvmaze"
                    | "anidb_id"
                    | "anidb"
                    | "tvrage_id"
                    | "rid"
            )
        })
        && !request.ids.contains_key("imdb_id")
    {
        return false;
    }
    !query_looks_like_tv_episode(&request.query)
}

/// Detect standard TV episode/season patterns (`S01E02`, `S01`) in raw search
/// text so unscoped TV searches (like Jackett-style `Show Name S01E02`) are
/// refused before hitting PTP.
fn query_looks_like_tv_episode(query: &str) -> bool {
    for raw_token in query.split(|ch: char| ch.is_whitespace() || matches!(ch, '.' | '_' | '-')) {
        let token = raw_token.trim_matches(|ch: char| !ch.is_ascii_alphanumeric());
        let bytes = token.as_bytes();
        // Match `S01E02` / `s1e2` or standalone season token `S01` (2 digits).
        if bytes.first().is_some_and(|b| matches!(b, b's' | b'S')) {
            let rest = &bytes[1..];
            let s_digits = rest.iter().take_while(|b| b.is_ascii_digit()).count();
            if (1..=2).contains(&s_digits) {
                let after_s = &rest[s_digits..];
                if after_s.is_empty() && s_digits == 2 {
                    return true;
                }
                if after_s.first().is_some_and(|b| matches!(b, b'e' | b'E')) {
                    let e_digits = after_s[1..]
                        .iter()
                        .take_while(|b| b.is_ascii_digit())
                        .count();
                    if (1..=3).contains(&e_digits) && after_s.len() == 1 + e_digits {
                        return true;
                    }
                }
            }
        }
    }
    false
}

fn is_recent_request(request: &SearchRequest) -> bool {
    if request
        .context
        .as_ref()
        .is_some_and(|context| matches!(context.request_kind, PluginSearchRequestKind::Recent))
    {
        return true;
    }
    request.query.trim().is_empty()
        && request.ids.is_empty()
        && request.season.is_none()
        && request.episode.is_none()
        && request.absolute_episode.is_none()
}

/// Pick the PTP category filter list (`filter_cat[<id>]=1`) for `request`, or
/// `None` if the caller asked exclusively for categories that do not exist on PTP.
///
/// Mirrors Prowlarr's `Capabilities.Categories.MapTorznabCapsToTrackers(searchCriteria.Categories)`:
/// * when the caller passes no categories, no `filter_cat` parameters are emitted
///   (`Some(vec![])`);
/// * when the caller passes Newznab movie categories (`2000..2999` or `"movie"`),
///   Prowlarr maps `NewznabStandardCategory.Movies` (`2000`) to all 6 PTP
///   categories `[1, 2, 3, 4, 5, 6]`;
/// * when the caller passes native PTP category IDs (`1..=6`) or names/slugs,
///   those specific IDs are selected;
/// * when the caller passes only non-movie categories (e.g. `5000` TV or `7000` Books),
///   the mapped set is empty and `None` is returned so the request is skipped.
fn select_categories(request: &SearchRequest) -> Option<Vec<i64>> {
    let picked = requested_category_tokens(request);
    if picked.is_empty() {
        return Some(Vec::new());
    }
    let mapped = map_requested_categories(&picked);
    if mapped.is_empty() {
        None
    } else {
        Some(mapped)
    }
}

fn requested_category_tokens(request: &SearchRequest) -> Vec<String> {
    let mut out = Vec::new();
    for raw in request
        .category
        .iter()
        .chain(request.categories.iter())
        .map(|s| s.as_str())
    {
        for piece in raw.split([',', ';', ' ']) {
            let trimmed = piece.trim();
            if !trimmed.is_empty() {
                out.push(trimmed.to_string());
            }
        }
    }
    out
}

fn map_requested_categories(tokens: &[String]) -> Vec<i64> {
    let mut out = Vec::new();
    let mut push_unique = |id: i64| {
        if !out.contains(&id) {
            out.push(id);
        }
    };

    for token in tokens {
        let lower = token.trim().to_ascii_lowercase();
        match lower.as_str() {
            "1" | "100001" | "feature_film" | "feature film" | "feature-film" => push_unique(1),
            "2" | "100002" | "short_film" | "short film" | "short-film" => push_unique(2),
            "3" | "100003" | "miniseries" | "mini-series" | "mini_series" => push_unique(3),
            "4" | "100004" | "stand_up_comedy" | "stand-up comedy" | "standup comedy" => {
                push_unique(4)
            }
            "5" | "100005" | "live_performance" | "live performance" | "live-performance" => {
                push_unique(5)
            }
            "6" | "100006" | "movie_collection" | "movie collection" | "movie-collection" => {
                push_unique(6)
            }
            "movie" | "movies" | "film" | "films" => {
                for &(ptp_id, _) in NEWZNAB_CATEGORY_MAP {
                    push_unique(ptp_id);
                }
            }
            _ => {
                let Ok(code) = lower.parse::<i64>() else {
                    continue;
                };
                if (1..=6).contains(&code) {
                    push_unique(code);
                } else if (2000..3000).contains(&code) {
                    for &(ptp_id, _) in NEWZNAB_CATEGORY_MAP {
                        push_unique(ptp_id);
                    }
                }
            }
        }
    }

    out
}

/// Prowlarr `searchCriteria.FullImdbId`:
/// formats an IMDb ID as `tt` followed by at least 7 digits (`tt0076759` or
/// `tt12345678`). Zero or unparseable IDs are rejected.
fn extract_full_imdb_id(ids: &HashMap<String, String>) -> Option<String> {
    let raw = ids.get("imdb_id")?;
    normalize_full_imdb_id(raw)
}

fn normalize_full_imdb_id(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let digits = trimmed
        .strip_prefix("tt")
        .or_else(|| trimmed.strip_prefix("TT"))
        .unwrap_or(trimmed)
        .trim();
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let numeric = digits.parse::<u64>().ok()?;
    if numeric == 0 {
        return None;
    }
    if digits.len() >= 7 {
        Some(format!("tt{digits}"))
    } else {
        Some(format!("tt{numeric:07}"))
    }
}

fn clean_query_text(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if (trimmed.starts_with("tt") || trimmed.starts_with("TT"))
        && let Some(tt) = normalize_full_imdb_id(trimmed)
    {
        return tt;
    }
    trimmed.split_whitespace().collect::<Vec<_>>().join(" ")
}

// ---------------------------------------------------------------------------
// Transport and delivery classification
// ---------------------------------------------------------------------------

fn search_url(config: &PassThePopcornConfig, query: &TorrentQuery) -> String {
    let endpoint = format!("{}/torrents.php", config.base_url);
    let mut url = url::Url::parse(&endpoint).expect("base_url was validated by normalize_base_url");
    {
        let mut pairs = url.query_pairs_mut();
        if let Some(searchstr) = query.searchstr.as_deref().filter(|s| !s.is_empty()) {
            pairs.append_pair("searchstr", searchstr);
        }
        if query.freetorrent {
            pairs.append_pair("freetorrent", "1");
        }
        if query.golden_popcorn {
            pairs.append_pair("scene", "2");
        }
        pairs.append_pair("order_by", "time");
        pairs.append_pair("order_way", "desc");
        pairs.append_pair("action", "advanced");
        pairs.append_pair("json", "noredirect");
        pairs.append_pair("grouping", "0");
        for cat in &query.categories {
            pairs.append_pair(&format!("filter_cat[{cat}]"), "1");
        }
        if let Some(page) = query.page {
            pairs.append_pair("page", &page.to_string());
        }
    }
    url.into()
}

/// Prowlarr `PassThePopcorn.GetDownloadRequest` & `PassThePopcornParser.GetDownloadUrl`:
/// `{base_url}/torrents.php?action=download&id={torrentId}` authenticated via
/// `ApiUser` and `ApiKey` headers. When `AuthKey` and `PassKey` are returned in
/// the search response, we also include `authkey` and `torrent_pass` query
/// parameters so external download clients that don't attach custom headers can
/// still fetch the `.torrent` directly.
fn download_url(
    config: &PassThePopcornConfig,
    torrent_id: &str,
    auth_key: Option<&str>,
    pass_key: Option<&str>,
) -> String {
    let endpoint = format!("{}/torrents.php", config.base_url);
    let mut url = url::Url::parse(&endpoint).expect("base_url was validated by normalize_base_url");
    {
        let mut pairs = url.query_pairs_mut();
        pairs.append_pair("action", "download");
        pairs.append_pair("id", torrent_id);
        if let (Some(auth), Some(pass)) = (
            auth_key.map(str::trim).filter(|s| !s.is_empty()),
            pass_key.map(str::trim).filter(|s| !s.is_empty()),
        ) {
            pairs.append_pair("authkey", auth);
            pairs.append_pair("torrent_pass", pass);
        }
    }
    url.into()
}

/// Prowlarr `PassThePopcornParser.GetInfoUrl(groupId, torrentId)`:
/// `{base_url}/torrents.php?id={groupId}&torrentid={torrentId}`.
fn info_url(config: &PassThePopcornConfig, group_id: Option<&str>, torrent_id: &str) -> String {
    let endpoint = format!("{}/torrents.php", config.base_url);
    let mut url = url::Url::parse(&endpoint).expect("base_url was validated by normalize_base_url");
    {
        let mut pairs = url.query_pairs_mut();
        if let Some(gid) = group_id
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "0")
        {
            pairs.append_pair("id", gid);
        }
        pairs.append_pair("torrentid", torrent_id);
    }
    url.into()
}

async fn get_query(config: &PassThePopcornConfig, query: &TorrentQuery) -> Result<Vec<u8>, Error> {
    StartRateGate::new("passthepopcorn.request-start", 1, REQUEST_INTERVAL_MS)
        .acquire()
        .await
        .map_err(component::deadline_deferred_error)?;

    let response = component::http(PluginHttpRequest {
        url: search_url(config, query),
        method: Some("GET".to_string()),
        headers: BTreeMap::from([
            ("Accept".to_string(), "application/json".to_string()),
            ("User-Agent".to_string(), USER_AGENT.to_string()),
            ("ApiUser".to_string(), config.api_user.clone()),
            ("ApiKey".to_string(), config.api_key.clone()),
        ]),
        body: Vec::new(),
    })
    .await
    .map_err(|error| {
        deferred_error(
            IndexerSearchIncompleteReason::UpstreamFailure,
            None,
            "PassThePopcorn could not be reached".to_string(),
            format!("PassThePopcorn request failed: {error:?}"),
        )
    })?;

    classify_response(response.status, &response.headers, &response.body)?;
    Ok(response.body)
}

struct GrabbedTorrent {
    resolved_url: String,
    torrent: HeldPayload,
    filename: Option<String>,
}

async fn download_torrent(
    config: &PassThePopcornConfig,
    raw_url: &str,
) -> Result<GrabbedTorrent, Error> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return Err(typed_error(
            PluginErrorCode::Permanent,
            "PassThePopcorn grab requires a non-empty download_url".to_string(),
            "download_url was empty".to_string(),
            None,
            None,
        ));
    }
    let resolved_url = resolve_download_url(config, trimmed)?;

    StartRateGate::new("passthepopcorn.request-start", 1, REQUEST_INTERVAL_MS)
        .acquire()
        .await
        .map_err(component::deadline_deferred_error)?;

    let request = HttpRequest::new(&resolved_url)
        .with_header("Accept", format!("{TORRENT_MIME_TYPE}, */*"))
        .with_header("User-Agent", USER_AGENT)
        .with_header("ApiUser", &config.api_user)
        .with_header("ApiKey", &config.api_key);
    let response = held::http(&request, HeldBody::new(), Some(MAX_TORRENT_BYTES))
        .await
        .map_err(not_fetched)?;

    let headers = response.headers.into_iter().collect();
    let filename = torrent_filename_from_response(&headers, &resolved_url);
    let torrent = classify_download_response(response.status, &headers, response.body)?;
    Ok(GrabbedTorrent {
        resolved_url,
        torrent,
        filename,
    })
}

/// Resolve `raw_url` against `base_url` and accept it only when it stays on the
/// configured site (same scheme, host and port), so the `ApiUser`/`ApiKey`
/// headers are never sent to another host.
fn resolve_download_url(config: &PassThePopcornConfig, raw_url: &str) -> Result<String, Error> {
    let base = url::Url::parse(&format!("{}/", config.base_url))
        .map_err(|err| invalid_config_error("base_url", format!("invalid base_url: {err}")))?;
    let resolved = match url::Url::parse(raw_url) {
        Ok(parsed) => {
            if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
                return Err(typed_error(
                    PluginErrorCode::Permanent,
                    "PassThePopcorn download_url must be an http or https URL".to_string(),
                    raw_url.to_string(),
                    None,
                    None,
                ));
            }
            parsed
        }
        Err(_) => base.join(raw_url).map_err(|err| {
            typed_error(
                PluginErrorCode::Permanent,
                "PassThePopcorn download_url could not be resolved".to_string(),
                format!("{raw_url}: {err}"),
                None,
                None,
            )
        })?,
    };
    if resolved.scheme() != base.scheme()
        || resolved.host_str() != base.host_str()
        || resolved.port_or_known_default() != base.port_or_known_default()
    {
        return Err(typed_error(
            PluginErrorCode::Unsupported,
            "this indexer only fetches downloads from its configured base URL".to_string(),
            format!(
                "download_url host {:?} does not match base_url {}",
                resolved.host_str().unwrap_or(""),
                config.base_url
            ),
            None,
            None,
        ));
    }
    Ok(resolved.into())
}

fn torrent_filename_from_response(headers: &BTreeMap<String, String>, url: &str) -> Option<String> {
    if let Some(cd) = header_value(headers, "content-disposition") {
        for part in cd.split(';') {
            let trimmed = part.trim();
            if let Some(rest) = trimmed
                .strip_prefix("filename=")
                .or_else(|| trimmed.strip_prefix("FILENAME="))
            {
                let cleaned = rest.trim().trim_matches('"').trim_matches('\'').trim();
                if !cleaned.is_empty() {
                    return Some(cleaned.to_string());
                }
            }
        }
    }
    if let Ok(parsed) = url::Url::parse(url) {
        for (key, value) in parsed.query_pairs() {
            if key == "id" && !value.trim().is_empty() {
                return Some(format!("passthepopcorn-{}.torrent", value.trim()));
            }
        }
    }
    None
}

/// The downloaded torrent, or why the answer is not one. Only the ends of a
/// torrent are read.
fn classify_download_response(
    status: u16,
    headers: &BTreeMap<String, String>,
    body: HeldPayload,
) -> Result<HeldPayload, Error> {
    if status != 200 {
        let body = body.read_all(MAX_RESPONSE_BYTES)?;
        return Err(classify_non_200_status(status, headers, &body));
    }

    let starts = body.read(0, 1)? == b"d";
    if !starts || body.read(body.len().saturating_sub(1), 1)? != b"e" {
        let answer = describe_answer(
            status,
            content_type(headers),
            usize::try_from(body.len()).unwrap_or(usize::MAX),
        );
        let text = opening_text(&body.read(0, OPENING_BYTES)?);
        if looks_like_login_or_auth_failure(&text) {
            return Err(invalid_passkey_error(format!(
                "PassThePopcorn rejected the download credentials ({answer})"
            )));
        }
        return Err(typed_error(
            PluginErrorCode::UpstreamUnavailable,
            "PassThePopcorn returned a non-torrent payload for the download request".to_string(),
            answer,
            None,
            None,
        ));
    }

    Ok(body)
}

fn classify_response(
    status: u16,
    headers: &BTreeMap<String, String>,
    body: &[u8],
) -> Result<(), Error> {
    if status != 200 {
        return Err(classify_non_200_status(status, headers, body));
    }

    if body.len() > MAX_RESPONSE_BYTES {
        return Err(invalid_response_error(
            IndexerSearchInvalidResponseKind::TruncatedBody,
            format!(
                "PassThePopcorn returned {} bytes, above the {MAX_RESPONSE_BYTES} byte ceiling",
                body.len()
            ),
        ));
    }

    let text = std::str::from_utf8(body).map_err(|error| {
        invalid_response_error(
            IndexerSearchInvalidResponseKind::MalformedBody,
            format!("PassThePopcorn response was not valid UTF-8: {error}"),
        )
    })?;

    if !is_json_delivery(headers, text) {
        let opening = opening_text(body);
        if looks_like_login_or_auth_failure(&opening) {
            return Err(invalid_passkey_error(format!(
                "PassThePopcorn rejected the configured ApiUser/ApiKey and served a login page ({})",
                describe_answer(status, content_type(headers), body.len())
            )));
        }
        return Err(invalid_response_error(
            IndexerSearchInvalidResponseKind::UnexpectedContentType,
            format!(
                "PassThePopcorn returned content type {:?} instead of JSON; the site is likely blocked \
                 or behind an interstitial",
                header_value(headers, "content-type").unwrap_or("(absent)")
            ),
        ));
    }

    Ok(())
}

fn classify_non_200_status(status: u16, headers: &BTreeMap<String, String>, body: &[u8]) -> Error {
    match status {
        300..=399 => {
            let location = header_value(headers, "location").unwrap_or("(no Location header)");
            if looks_like_login_or_auth_failure(location) {
                return invalid_passkey_error(format!(
                    "PassThePopcorn redirected the API call with HTTP {status} to {location}"
                ));
            }
            invalid_config_error(
                "base_url",
                format!(
                    "PassThePopcorn redirected the API call with HTTP {status} to {location}; the \
                     configured site URL is not the API root"
                ),
            )
        }
        401 => invalid_passkey_error(format!(
            "PassThePopcorn rejected the account credentials ({})",
            describe_answer(status, content_type(headers), body.len())
        )),
        // Prowlarr `PassThePopcornParser.ParseResponse` treats every 403 from PTP
        // as "query limit reached".
        403 => {
            let text = opening_text(body);
            rate_limited_error(
                retry_after_seconds(headers)
                    .or_else(|| retry_minutes_from_body(&text).map(|value| value * 60))
                    .unwrap_or(RATE_LIMITED_FALLBACK_SECONDS),
                format!(
                    "PassThePopcorn returned {}",
                    describe_answer(status, content_type(headers), body.len())
                ),
            )
        }
        404 => typed_error(
            PluginErrorCode::from(codes::ENDPOINT_NOT_FOUND),
            "the PassThePopcorn API endpoint was not found".to_string(),
            format!(
                "PassThePopcorn returned {}",
                describe_answer(status, content_type(headers), body.len())
            ),
            None,
            None,
        ),
        429 => {
            let text = opening_text(body);
            if text
                .to_ascii_lowercase()
                .contains("we are not a tv indexer")
            {
                return typed_error(
                    PluginErrorCode::Permanent,
                    "PassThePopcorn rejected a TV search query ('We are not a TV indexer.')"
                        .to_string(),
                    format!(
                        "PassThePopcorn returned {}",
                        describe_answer(status, content_type(headers), body.len())
                    ),
                    None,
                    None,
                );
            }
            rate_limited_error(
                retry_after_seconds(headers)
                    .or_else(|| retry_minutes_from_body(&text).map(|value| value * 60))
                    .unwrap_or(RATE_LIMITED_FALLBACK_SECONDS),
                format!(
                    "PassThePopcorn returned {}",
                    describe_answer(status, content_type(headers), body.len())
                ),
            )
        }
        _ => deferred_error(
            IndexerSearchIncompleteReason::UpstreamFailure,
            None,
            format!("PassThePopcorn returned HTTP {status}"),
            format!(
                "PassThePopcorn returned {}",
                describe_answer(status, content_type(headers), body.len())
            ),
        ),
    }
}

fn looks_like_rate_limit(excerpt: &str) -> bool {
    let lowered = excerpt.to_ascii_lowercase();
    lowered.contains("rate-limit")
        || lowered.contains("rate limit")
        || lowered.contains("too many")
        || lowered.contains("try again")
        || lowered.contains("query limit")
        || lowered.contains("popcorn quota")
}

fn looks_like_login_or_auth_failure(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("login.php")
        || lower.contains("invalid api")
        || lower.contains("apiuser")
        || lower.contains("apikey")
        || lower.contains("api key")
        || lower.contains("not authorized")
        || lower.contains("unauthorized")
        || lower.contains("account is disabled")
}

fn retry_minutes_from_body(excerpt: &str) -> Option<i64> {
    let lowered = excerpt.to_ascii_lowercase();
    let index = lowered.find("minute")?;
    let reversed: String = lowered[..index]
        .chars()
        .rev()
        .skip_while(|ch| !ch.is_ascii_digit())
        .take_while(char::is_ascii_digit)
        .collect();
    let digits: String = reversed.chars().rev().collect();
    digits.parse::<i64>().ok().filter(|value| *value > 0)
}

fn is_json_delivery(headers: &BTreeMap<String, String>, body: &str) -> bool {
    match header_value(headers, "content-type") {
        Some(content_type) => {
            let mime = content_type.split(';').next().map(str::trim).unwrap_or("");
            if mime.ends_with("/json") || mime.ends_with("+json") {
                true
            } else if mime.contains("html") {
                body.trim_start().starts_with('{')
            } else {
                body.trim_start().starts_with(['[', '{'])
            }
        }
        None => body.trim_start().starts_with(['[', '{']),
    }
}

fn retry_after_seconds(headers: &BTreeMap<String, String>) -> Option<i64> {
    header_value(headers, "retry-after")
        .and_then(|value| value.trim().parse::<i64>().ok())
        .filter(|value| *value > 0)
}

fn header_value<'a>(headers: &'a BTreeMap<String, String>, name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

/// The start of a body, only to decide what a refusal means. It is never
/// repeated in an error.
fn opening_text(body: &[u8]) -> String {
    let text = String::from_utf8_lossy(body);
    let trimmed = text.trim();
    if trimmed.chars().count() <= 400 {
        return trimmed.to_string();
    }
    trimmed.chars().take(400).collect::<String>() + "…"
}

// ---------------------------------------------------------------------------
// Typed errors
// ---------------------------------------------------------------------------

fn typed_error(
    code: PluginErrorCode,
    public_message: String,
    debug_message: String,
    retry_after_seconds: Option<i64>,
    details: Option<IndexerSearchPluginError>,
) -> Error {
    let mut error = plugin_error(code, public_message).debug(debug_message);
    if let Some(seconds) = retry_after_seconds {
        error = error.retry_after_seconds(seconds);
    }
    if let Some(details) = details {
        error = error.details(PluginErrorDetails::IndexerSearch(details));
    }
    error.into_error()
}

/// A torrent the host did not hand over, by the host's own cause.
fn not_fetched(error: HeldHttpError) -> Error {
    let public = match error {
        HeldHttpError::ResponseTooLarge(_) | HeldHttpError::Payload(HeldError::TooLarge(_)) => {
            "PassThePopcorn returned an oversized torrent payload"
        }
        _ => "PassThePopcorn torrent download failed",
    };
    typed_error(
        scryer_plugin_pdk::error::plugin_error_from(&error.into()).code,
        public.to_string(),
        format!("PassThePopcorn download failed: {error}"),
        None,
        None,
    )
}

fn invalid_config_error(field: &str, detail: String) -> Error {
    typed_error(
        PluginErrorCode::InvalidConfig,
        format!("PassThePopcorn setting '{field}' is not usable"),
        detail,
        None,
        None,
    )
}

fn invalid_passkey_error(detail: String) -> Error {
    auth_error(PluginErrorCode::from(codes::INVALID_PASSKEY), detail)
}

fn auth_error(code: PluginErrorCode, detail: String) -> Error {
    typed_error(
        code,
        "PassThePopcorn rejected the configured 'api_user' and 'api_key'".to_string(),
        detail,
        None,
        None,
    )
}

fn rate_limited_error(retry_after_seconds: i64, detail: String) -> Error {
    typed_error(
        PluginErrorCode::RateLimited,
        "PassThePopcorn query limit reached; searches are paused until it resets".to_string(),
        detail,
        Some(retry_after_seconds),
        Some(IndexerSearchPluginError::Deferred {
            reason: IndexerSearchIncompleteReason::RateLimited,
            retry_after_seconds: Some(retry_after_seconds),
        }),
    )
}

fn deferred_error(
    reason: IndexerSearchIncompleteReason,
    retry_after_seconds: Option<i64>,
    public_message: String,
    debug_message: String,
) -> Error {
    let code = if reason == IndexerSearchIncompleteReason::RateLimited {
        PluginErrorCode::RateLimited
    } else {
        PluginErrorCode::UpstreamUnavailable
    };
    typed_error(
        code,
        public_message,
        debug_message,
        retry_after_seconds,
        Some(IndexerSearchPluginError::Deferred {
            reason,
            retry_after_seconds,
        }),
    )
}

fn invalid_response_error(kind: IndexerSearchInvalidResponseKind, detail: String) -> Error {
    typed_error(
        PluginErrorCode::from(codes::INVALID_RESPONSE),
        "PassThePopcorn returned a response Scryer could not read".to_string(),
        detail,
        None,
        Some(IndexerSearchPluginError::InvalidResponse { kind }),
    )
}

// ---------------------------------------------------------------------------
// Response parsing (`PassThePopcornParser` & `PassThePopcornApi`)
// ---------------------------------------------------------------------------

/// The rows of one response in order, `None` for one that is no release. A
/// movie is decoded when the iteration reaches it and each of its torrents in
/// turn, so an answer costs its body, one movie's members and one torrent. A
/// row that does not decode fails the answer: when the iteration reaches it,
/// or here when `prove` is set.
fn response_rows<'d>(
    config: &'d PassThePopcornConfig,
    body: &'d Document<'_>,
    prove: bool,
) -> Result<impl Iterator<Item = Result<Option<SearchResult>, Error>> + use<'d>, Error> {
    let root: ObjectOr<PtpRoot<'d>> = if prove {
        body.read_proved()
    } else {
        body.read()
    }
    .map_err(|error| malformed_answer(&error))?;

    let Some(mut obj) = root.into_object() else {
        return Err(invalid_response_error(
            IndexerSearchInvalidResponseKind::InvalidRoot,
            "PassThePopcorn response root is not a JSON object".to_string(),
        ));
    };

    // An answer with a row that does not decode is malformed before it is
    // anything else.
    let malformed = || {
        body.fault::<ObjectOr<PtpRoot<'d>>>()
            .map(|error| malformed_answer(&error))
    };

    // Check for explicit error responses (`{"Result": "ERROR", "Message": "..."}`).
    if let Some(result_status) = first_present([&obj.result, &obj.result_lower]).and_then(as_string)
        && result_status.eq_ignore_ascii_case("error")
    {
        let message = obj
            .message()
            .unwrap_or_else(|| "PassThePopcorn API returned Result=ERROR".to_string());
        return Err(malformed().unwrap_or_else(|| classify_api_error(&message)));
    }

    let movies = match (obj.movies.take(), obj.movies_lower.take()) {
        // The list that is not used still has to decode.
        (Some(movies), Some(_)) => match malformed() {
            Some(error) => return Err(error),
            None => movies.into_elements(),
        },
        (Some(movies), None) | (None, Some(movies)) => movies.into_elements(),
        (None, None) => None,
    };
    if movies.is_none()
        && let Some(message) = obj.message()
    {
        return Err(malformed().unwrap_or_else(|| classify_api_error(&message)));
    }

    let auth_key = first_present([&obj.auth_key, &obj.auth_key_lower]).and_then(as_string);
    let pass_key = first_present([&obj.pass_key, &obj.pass_key_lower]).and_then(as_string);

    // Prowlarr returns no results when `Movies` is absent or null
    // (`TotalResults` of "0" or blank).
    Ok(movies
        .unwrap_or_default()
        .iter()
        .flat_map(move |movie| {
            let (movie, torrents, refused) = match movie.and_then(movie_torrents) {
                Ok((movie, torrents)) => (movie, torrents, None),
                Err(refused) => (PtpMovie::default(), Elements::default(), Some(refused)),
            };
            let auth_key = auth_key.clone();
            let pass_key = pass_key.clone();
            refused
                .into_iter()
                .map(Err)
                .chain(torrents.iter().map(move |torrent| {
                    torrent.map(|torrent| {
                        parse_row(
                            config,
                            &movie,
                            &torrent.into_object()?,
                            auth_key.as_deref(),
                            pass_key.as_deref(),
                        )
                    })
                }))
        })
        .map(move |row| {
            row.map_err(|_| malformed_answer(&body.refusal::<ObjectOr<PtpRoot<'d>>>()))
        }))
}

/// A movie and the torrents listed under it; none for an entry that is not an
/// object.
fn movie_torrents(
    movie: ObjectOr<PtpMovie<'_>>,
) -> Result<(PtpMovie<'_>, Elements<'_, ObjectOr<PtpTorrent<'_>>>), Refused> {
    let mut movie = movie.into_object().unwrap_or_default();
    let torrents = match (movie.torrents.take(), movie.torrents_lower.take()) {
        (Some(torrents), unused) => {
            // The list that is not used still has to decode.
            if let Some(unused) = unused.and_then(ElementsOr::into_elements) {
                unused.iter().check_rest()?;
            }
            torrents.into_elements()
        }
        (None, torrents) => torrents.and_then(ElementsOr::into_elements),
    };
    Ok((movie, torrents.unwrap_or_default()))
}

fn malformed_answer(error: &scryer_plugin_pdk::json::JsonError) -> Error {
    invalid_response_error(
        IndexerSearchInvalidResponseKind::MalformedBody,
        format!("PassThePopcorn JSON parse failed: {error}"),
    )
}

fn classify_api_error(message: &str) -> Error {
    if message
        .to_ascii_lowercase()
        .contains("we are not a tv indexer")
    {
        return typed_error(
            PluginErrorCode::Permanent,
            "PassThePopcorn rejected a TV search query ('We are not a TV indexer.')".to_string(),
            format!("PassThePopcorn API error: {message}"),
            None,
            None,
        );
    }
    if looks_like_rate_limit(message) {
        let retry_after = retry_minutes_from_body(message)
            .map(|m| m * 60)
            .unwrap_or(RATE_LIMITED_FALLBACK_SECONDS);
        return rate_limited_error(
            retry_after,
            format!("PassThePopcorn API rate limit: {message}"),
        );
    }
    if looks_like_login_or_auth_failure(message) {
        return invalid_passkey_error(format!("PassThePopcorn API error: {message}"));
    }
    deferred_error(
        IndexerSearchIncompleteReason::UpstreamFailure,
        None,
        "PassThePopcorn reported an API error".to_string(),
        format!("PassThePopcorn API error: {message}"),
    )
}

fn parse_row(
    config: &PassThePopcornConfig,
    movie: &PtpMovie<'_>,
    row: &PtpTorrent<'_>,
    auth_key: Option<&str>,
    pass_key: Option<&str>,
) -> Option<SearchResult> {
    let golden_popcorn = field_bool(&row.golden_popcorn)
        .or_else(|| field_bool(&row.golden_popcorn_lower))
        .unwrap_or(false);
    let checked = field_bool(&row.checked)
        .or_else(|| field_bool(&row.checked_lower))
        .unwrap_or(false);
    let scene = field_bool(&row.scene)
        .or_else(|| field_bool(&row.scene_lower))
        .unwrap_or(false);
    let freeleech_type =
        field_str(&row.freeleech_type).or_else(|| field_str(&row.freeleech_type_lower));

    let (download_factor, upload_factor) = volume_factors(freeleech_type.as_deref());

    // Client-side enforcement of GoldenPopcornOnly and FreeleechOnly on every torrent
    // in a matched movie group. Prowlarr's `PassThePopcornParser.ParseResponse` keeps
    // every torrent whose download factor is 0 (Freeleech and Neutral Leech).
    if config.golden_popcorn_only && !golden_popcorn {
        return None;
    }
    if config.freeleech_only && download_factor.abs() > f64::EPSILON {
        return None;
    }

    let id_num = field_i64(&row.id).or_else(|| field_i64(&row.id_lower))?;
    if id_num <= 0 {
        return None;
    }
    let id = id_num.to_string();

    let release_name =
        field_str(&row.release_name).or_else(|| field_str(&row.release_name_lower))?;
    let title = release_name.trim().to_string();
    if title.is_empty() {
        return None;
    }

    let group_id_num = first_present([&movie.group_id, &movie.group_id_lower])
        .and_then(as_i64)
        .filter(|gid| *gid > 0);
    let group_id_str = group_id_num.map(|gid| gid.to_string());

    let details = info_url(config, group_id_str.as_deref(), &id);
    let dl_url = download_url(config, &id, auth_key, pass_key);

    let upload_time = field_str(&row.upload_time).or_else(|| field_str(&row.upload_time_lower));
    let published_at = upload_time.as_deref().and_then(normalize_published_at);

    let size_bytes = field_i64(&row.size)
        .or_else(|| field_i64(&row.size_lower))
        .filter(|n| *n >= 0);
    let seeders = field_i64(&row.seeders)
        .or_else(|| field_i64(&row.seeders_lower))
        .map(|n| n.max(0));
    let leechers = field_i64(&row.leechers)
        .or_else(|| field_i64(&row.leechers_lower))
        .map(|n| n.max(0));
    // Prowlarr `TorrentInfo.Peers = Leechers + Seeders`.
    let peers = match (seeders, leechers) {
        (Some(s), Some(l)) => Some(s + l),
        (Some(s), None) => Some(s),
        (None, Some(l)) => Some(l),
        (None, None) => None,
    };
    let grabs = field_i64(&row.snatched)
        .or_else(|| field_i64(&row.snatched_lower))
        .map(|n| n.max(0));

    let info_hash_v1 = field_str(&row.info_hash)
        .or_else(|| field_str(&row.info_hash_lower))
        .and_then(|hash| normalize_info_hash(&hash));

    let is_freeleech = download_factor.abs() < f64::EPSILON && upload_factor > f64::EPSILON;
    let is_halfleech = (download_factor - 0.5).abs() < f64::EPSILON;

    let mut tags: Vec<String> = Vec::new();
    if golden_popcorn {
        tags.push("golden".to_string());
    }
    if checked {
        tags.push("approved".to_string());
    }
    if scene {
        tags.push("scene".to_string());
    }
    if is_halfleech {
        tags.push("halfleech".to_string());
    }
    let indexer_flags = derive_indexer_flags(
        Some(download_factor),
        Some(upload_factor),
        &tags,
        Some(scene),
    );

    let mut external_ids = HashMap::new();
    if let Some(imdb_raw) =
        first_present([&movie.imdb_id, &movie.imdb_id_lower]).and_then(as_string)
        && let Some(full_imdb) = normalize_full_imdb_id(&imdb_raw)
    {
        external_ids.insert("imdb_id".to_string(), full_imdb);
    }

    let quality = field_str(&row.quality).or_else(|| field_str(&row.quality_lower));
    let source = field_str(&row.source).or_else(|| field_str(&row.source_lower));
    let container = field_str(&row.container).or_else(|| field_str(&row.container_lower));
    let codec = field_str(&row.codec).or_else(|| field_str(&row.codec_lower));
    let resolution = field_str(&row.resolution).or_else(|| field_str(&row.resolution_lower));
    let release_group =
        field_str(&row.release_group).or_else(|| field_str(&row.release_group_lower));
    let remaster_title =
        field_str(&row.remaster_title).or_else(|| field_str(&row.remaster_title_lower));
    let remaster_year =
        field_str(&row.remaster_year).or_else(|| field_str(&row.remaster_year_lower));

    // Optional per-movie category ID when present on the movie group (`"1"`..`"6"`);
    // defaults to Movies (`2000`), matching Prowlarr's
    // `Categories = new List<IndexerCategory> { NewznabStandardCategory.Movies }`.
    let category_id = first_present([&movie.category_id, &movie.category_id_lower])
        .and_then(as_i64)
        .filter(|cat| (1..=6).contains(cat));
    let mut provider_categories = vec!["2000".to_string()];
    if let Some(cat_id) = category_id {
        provider_categories.insert(0, cat_id.to_string());
    }
    let categories = match category_id.and_then(category_label) {
        Some(label) => vec!["Movies".to_string(), label.to_string()],
        None => vec!["Movies".to_string()],
    };

    let mut provider_extra = HashMap::new();
    provider_extra.insert("freeleech".to_string(), Value::Bool(is_freeleech));
    provider_extra.insert(
        "downloadvolumefactor".to_string(),
        Value::from(download_factor),
    );
    provider_extra.insert("uploadvolumefactor".to_string(), Value::from(upload_factor));
    provider_extra.insert("golden_popcorn".to_string(), Value::Bool(golden_popcorn));
    provider_extra.insert("checked".to_string(), Value::Bool(checked));
    provider_extra.insert(
        "boost_golden_popcorn".to_string(),
        Value::Bool(config.boost_golden_popcorn),
    );
    provider_extra.insert(
        "boost_checked_releases".to_string(),
        Value::Bool(config.boost_checked_releases),
    );
    provider_extra.insert("scene".to_string(), Value::Bool(scene));
    provider_extra.insert("torrent_id".to_string(), Value::from(id_num));
    provider_extra.insert("release_name".to_string(), Value::String(release_name));
    if let Some(gid) = group_id_num {
        provider_extra.insert("group_id".to_string(), Value::from(gid));
    }
    if let Some(movie_title) = first_present([&movie.title, &movie.title_lower]).and_then(as_string)
    {
        provider_extra.insert("movie_title".to_string(), Value::String(movie_title));
    }
    if let Some(movie_year) = first_present([&movie.year, &movie.year_lower])
        .and_then(as_i64)
        .filter(|y| *y > 0)
    {
        provider_extra.insert("movie_year".to_string(), Value::from(movie_year));
    }
    if let Some(ft) = &freeleech_type {
        provider_extra.insert("freeleech_type".to_string(), Value::String(ft.clone()));
    }
    if let Some(q) = &quality {
        provider_extra.insert("quality".to_string(), Value::String(q.clone()));
    }
    if let Some(rg) = &release_group {
        provider_extra.insert("release_group".to_string(), Value::String(rg.clone()));
    }
    if let Some(rt) = &remaster_title {
        provider_extra.insert("remaster_title".to_string(), Value::String(rt.clone()));
    }
    if let Some(ry) = &remaster_year {
        provider_extra.insert("remaster_year".to_string(), Value::String(ry.clone()));
    }
    if !tags.is_empty() {
        provider_extra.insert(
            "tags".to_string(),
            Value::Array(tags.into_iter().map(Value::String).collect()),
        );
    }

    Some(SearchResult {
        link: Some(details.clone()),
        info_url: Some(details.clone()),
        guid: Some(details),
        size_bytes,
        published_at,
        seeders,
        leechers,
        peers,
        grabs,
        info_hash_v1,
        download_volume_factor: Some(download_factor),
        upload_volume_factor: Some(upload_factor),
        indexer_flags,
        origin: scene.then(|| "Scene".to_string()),
        source,
        container,
        codec,
        resolution,
        minimum_seed_ratio: config.seed_ratio,
        minimum_seed_time_minutes: config.seed_time_minutes,
        external_ids,
        categories,
        provider_categories,
        provider_extra,
        ..torrent_result(title, Some(dl_url))
    })
}

fn normalize_info_hash(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.len() == 40 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(trimmed.to_ascii_lowercase())
    } else {
        None
    }
}

/// Prowlarr `PassThePopcornParser.ParseResponse` (`PassThePopcornParser.cs:99-111`):
/// - `"Freeleech"` -> `(0.0, 1.0)`
/// - `"Half Leech"` -> `(0.5, 1.0)`
/// - `"Neutral Leech"` -> `(0.0, 0.0)`
/// - `None` / other -> `(1.0, 1.0)`
fn volume_factors(freeleech_type: Option<&str>) -> (f64, f64) {
    match freeleech_type.map(str::trim) {
        Some(ft) if ft.eq_ignore_ascii_case("Freeleech") => (0.0, 1.0),
        Some(ft) if ft.eq_ignore_ascii_case("Half Leech") => (0.5, 1.0),
        Some(ft) if ft.eq_ignore_ascii_case("Neutral Leech") => (0.0, 0.0),
        _ => (1.0, 1.0),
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

// ---------------------------------------------------------------------------
// Lenient scalar extraction (handles number-or-string JSON fields)
// ---------------------------------------------------------------------------

loose_object! {
    /// The answer's root object. PassThePopcorn spells members in Pascal case;
    /// the snake-case spellings are read too.
    struct PtpRoot<'a> {
        result: Loose<'a> = "Result",
        result_lower: Loose<'a> = "result",
        message: Loose<'a> = "Message",
        message_lower: Loose<'a> = "message",
        error: Loose<'a> = "Error",
        error_lower: Loose<'a> = "error",
        movies: ElementsOr<'a, ObjectOr<PtpMovie<'a>>> = "Movies",
        movies_lower: ElementsOr<'a, ObjectOr<PtpMovie<'a>>> = "movies",
        auth_key: Loose<'a> = "AuthKey",
        auth_key_lower: Loose<'a> = "auth_key",
        pass_key: Loose<'a> = "PassKey",
        pass_key_lower: Loose<'a> = "pass_key",
    }
}

impl PtpRoot<'_> {
    /// The first message member present, as text.
    fn message(&self) -> Option<String> {
        first_present([
            &self.message,
            &self.message_lower,
            &self.error,
            &self.error_lower,
        ])
        .and_then(as_string)
    }
}

loose_object! {
    /// One movie group.
    struct PtpMovie<'a> {
        group_id: Loose<'a> = "GroupId",
        group_id_lower: Loose<'a> = "group_id",
        imdb_id: Loose<'a> = "ImdbId",
        imdb_id_lower: Loose<'a> = "imdb_id",
        category_id: Loose<'a> = "CategoryId",
        category_id_lower: Loose<'a> = "category_id",
        title: Loose<'a> = "Title",
        title_lower: Loose<'a> = "title",
        year: Loose<'a> = "Year",
        year_lower: Loose<'a> = "year",
        torrents: ElementsOr<'a, ObjectOr<PtpTorrent<'a>>> = "Torrents",
        torrents_lower: ElementsOr<'a, ObjectOr<PtpTorrent<'a>>> = "torrents",
    }
}

loose_object! {
    /// One torrent of a movie group.
    struct PtpTorrent<'a> {
        golden_popcorn: Loose<'a> = "GoldenPopcorn",
        golden_popcorn_lower: Loose<'a> = "golden_popcorn",
        checked: Loose<'a> = "Checked",
        checked_lower: Loose<'a> = "checked",
        scene: Loose<'a> = "Scene",
        scene_lower: Loose<'a> = "scene",
        freeleech_type: Loose<'a> = "FreeleechType",
        freeleech_type_lower: Loose<'a> = "freeleech_type",
        id: Loose<'a> = "Id",
        id_lower: Loose<'a> = "id",
        release_name: Loose<'a> = "ReleaseName",
        release_name_lower: Loose<'a> = "release_name",
        upload_time: Loose<'a> = "UploadTime",
        upload_time_lower: Loose<'a> = "upload_time",
        size: Loose<'a> = "Size",
        size_lower: Loose<'a> = "size",
        seeders: Loose<'a> = "Seeders",
        seeders_lower: Loose<'a> = "seeders",
        leechers: Loose<'a> = "Leechers",
        leechers_lower: Loose<'a> = "leechers",
        snatched: Loose<'a> = "Snatched",
        snatched_lower: Loose<'a> = "snatched",
        info_hash: Loose<'a> = "InfoHash",
        info_hash_lower: Loose<'a> = "info_hash",
        quality: Loose<'a> = "Quality",
        quality_lower: Loose<'a> = "quality",
        source: Loose<'a> = "Source",
        source_lower: Loose<'a> = "source",
        container: Loose<'a> = "Container",
        container_lower: Loose<'a> = "container",
        codec: Loose<'a> = "Codec",
        codec_lower: Loose<'a> = "codec",
        resolution: Loose<'a> = "Resolution",
        resolution_lower: Loose<'a> = "resolution",
        release_group: Loose<'a> = "ReleaseGroup",
        release_group_lower: Loose<'a> = "release_group",
        remaster_title: Loose<'a> = "RemasterTitle",
        remaster_title_lower: Loose<'a> = "remaster_title",
        remaster_year: Loose<'a> = "RemasterYear",
        remaster_year_lower: Loose<'a> = "remaster_year",
    }
}

/// The first of `members` that is present, whatever its value.
fn first_present<'v, 'a, const N: usize>(
    members: [&'v Option<Loose<'a>>; N],
) -> Option<&'v Loose<'a>> {
    members.into_iter().find_map(Option::as_ref)
}

fn field_i64(member: &Option<Loose<'_>>) -> Option<i64> {
    member.as_ref().and_then(as_i64)
}

fn field_str(member: &Option<Loose<'_>>) -> Option<String> {
    member.as_ref().and_then(as_string)
}

fn field_bool(member: &Option<Loose<'_>>) -> Option<bool> {
    member.as_ref().and_then(as_bool)
}

fn as_i64(value: &Loose<'_>) -> Option<i64> {
    match value {
        Loose::Number(number) => number
            .as_i64()
            .or_else(|| number.as_u64().and_then(|u| i64::try_from(u).ok()))
            .or_else(|| number.as_f64().map(|f| f as i64)),
        Loose::Str(text) => {
            let trimmed = text.trim();
            trimmed
                .parse::<i64>()
                .ok()
                .or_else(|| trimmed.parse::<f64>().ok().map(|f| f as i64))
        }
        Loose::Null | Loose::Bool(_) | Loose::Array { .. } | Loose::Object => None,
    }
}

fn as_string(value: &Loose<'_>) -> Option<String> {
    match value {
        Loose::Str(text) => {
            let trimmed = text.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        Loose::Number(number) => Some(number.to_string()),
        Loose::Null | Loose::Bool(_) | Loose::Array { .. } | Loose::Object => None,
    }
}

fn as_bool(value: &Loose<'_>) -> Option<bool> {
    match value {
        Loose::Bool(flag) => Some(*flag),
        Loose::Number(number) => number.as_i64().map(|n| n != 0),
        Loose::Str(text) => parse_bool(Some(text)),
        // PTP occasionally serialises falsy/empty arrays on boolean-like flags in older payloads.
        Loose::Array { empty: true } => Some(false),
        Loose::Null | Loose::Array { empty: false } | Loose::Object => None,
    }
}

// ---------------------------------------------------------------------------
// Dates
// ---------------------------------------------------------------------------

#[cfg(test)]
fn unix_to_rfc3339(timestamp: i64) -> Option<String> {
    if timestamp <= 0 {
        return None;
    }
    let days = timestamp.div_euclid(86_400);
    let seconds_of_day = timestamp.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = seconds_of_day / 3_600;
    let minute = (seconds_of_day % 3_600) / 60;
    let second = seconds_of_day % 60;
    Some(format!(
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z"
    ))
}

#[cfg(test)]
fn civil_from_days(days_since_epoch: i64) -> (i64, i64, i64) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_position = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_position + 2) / 5 + 1;
    let month = month_position + if month_position < 10 { 3 } else { -9 };
    (year + i64::from(month <= 2), month, day)
}

fn rfc3339_to_unix(raw: &str) -> Option<i64> {
    let raw = raw.trim();
    let (date, rest) = raw.split_once(['T', 't', ' '])?;
    if !matches_mask(date, "0000-00-00") || rest.len() < 8 || !rest.is_char_boundary(8) {
        return None;
    }
    let (time, rest) = rest.split_at(8);
    if !matches_mask(time, "00:00:00") {
        return None;
    }
    let zone = rest.trim_start_matches(|ch: char| ch == '.' || ch.is_ascii_digit());
    let offset_seconds = match zone {
        "Z" | "z" => 0,
        _ if zone.len() == 6 && zone.is_ascii() && matches_mask(&zone[1..], "00:00") => {
            let hours = zone[1..3].parse::<i64>().ok()?;
            let minutes = zone[4..6].parse::<i64>().ok()?;
            if hours > 23 || minutes > 59 {
                return None;
            }
            let magnitude = hours * 3_600 + minutes * 60;
            match &zone[..1] {
                "+" => magnitude,
                "-" => -magnitude,
                _ => return None,
            }
        }
        _ => return None,
    };
    let field = |value: &str| value.parse::<i64>().ok();
    let year = field(&date[..4])?;
    let month = field(&date[5..7])?;
    let day = field(&date[8..10])?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let hour = field(&time[..2])?;
    let minute = field(&time[3..5])?;
    let second = field(&time[6..8])?;
    if hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let days = days_from_civil(year, month, day);
    let seconds = hour * 3_600 + minute * 60 + second;
    Some(days * 86_400 + seconds - offset_seconds)
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month_position = if month > 2 { month - 3 } else { month + 9 };
    let day_of_year = (153 * month_position + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// Normalise PassThePopcorn's `UploadTime` (`"2017-01-23 02:19:53"` in UTC, as
/// parsed by Prowlarr via `DateTime.Parse(result.UploadTime + " +0000")`) or
/// ISO-8601 timestamps into RFC 3339 (`"2017-01-23T02:19:53Z"`).
fn normalize_published_at(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let (date, rest) = raw.split_once(['T', 't', ' '])?;
    let date = date.trim();
    if !matches_mask(date, "0000-00-00") {
        return None;
    }
    let (time, zone) = split_zone(rest.trim());
    let time = match time.len() {
        5 if matches_mask(time, "00:00") => format!("{time}:00"),
        8 if matches_mask(time, "00:00:00") => time.to_string(),
        _ => return None,
    };
    let candidate = format!("{date}T{time}{zone}");
    rfc3339_to_unix(&candidate)?;
    Some(candidate)
}

fn split_zone(rest: &str) -> (&str, String) {
    if let Some(time) = rest.strip_suffix(['Z', 'z']) {
        return (time, "Z".to_string());
    }
    for (index, ch) in rest.char_indices() {
        if (ch == '+' || ch == '-') && index > 0 {
            let (time, zone) = rest.split_at(index);
            let sign = &zone[..1];
            let digits: String = zone[1..].chars().filter(char::is_ascii_digit).collect();
            return match digits.len() {
                4 if digits == "0000" => (time, "Z".to_string()),
                4 => (time, format!("{sign}{}:{}", &digits[..2], &digits[2..])),
                2 if digits == "00" => (time, "Z".to_string()),
                2 => (time, format!("{sign}{digits}:00")),
                _ => (time, "Z".to_string()),
            };
        }
    }
    (rest, "Z".to_string())
}

fn matches_mask(value: &str, mask: &str) -> bool {
    if value.len() != mask.len() || !value.is_ascii() {
        return false;
    }
    value.bytes().zip(mask.bytes()).all(|(byte, mask)| {
        if mask == b'0' {
            byte.is_ascii_digit()
        } else {
            byte == mask
        }
    })
}

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct PassThePopcornConfig {
    /// Always without a trailing slash.
    base_url: String,
    api_user: String,
    api_key: String,
    freeleech_only: bool,
    golden_popcorn_only: bool,
    boost_golden_popcorn: bool,
    boost_checked_releases: bool,
    seed_ratio: Option<f64>,
    seed_time_minutes: Option<i64>,
}

#[derive(Debug, Default, Clone)]
struct HostSettings {
    base_url: Option<String>,
    api_user: Option<String>,
    api_key: Option<String>,
    freeleech_only: Option<String>,
    golden_popcorn_only: Option<String>,
    boost_golden_popcorn: Option<String>,
    boost_checked_releases: Option<String>,
    seed_ratio: Option<String>,
    seed_time_minutes: Option<String>,
}

impl PassThePopcornConfig {
    fn from_host() -> Result<Self, Error> {
        Self::resolve(HostSettings {
            base_url: config_value("base_url"),
            api_user: config_value("api_user"),
            api_key: config_value("api_key"),
            freeleech_only: config_value("freeleech_only"),
            golden_popcorn_only: config_value("golden_popcorn_only"),
            boost_golden_popcorn: config_value("boost_golden_popcorn"),
            boost_checked_releases: config_value("boost_checked_releases"),
            seed_ratio: config_value("seed_ratio"),
            seed_time_minutes: config_value("seed_time_minutes"),
        })
    }

    fn resolve(settings: HostSettings) -> Result<Self, Error> {
        let base_url = match settings.base_url.as_deref() {
            Some(raw) => normalize_base_url(raw)?,
            None => DEFAULT_BASE_URL.to_string(),
        };
        let api_user = settings
            .api_user
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .ok_or_else(|| {
                invalid_config_error(
                    "api_user",
                    "PassThePopcorn requires an api_user (ApiUser header)".to_string(),
                )
            })?;
        let api_key = settings
            .api_key
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .ok_or_else(|| {
                invalid_config_error(
                    "api_key",
                    "PassThePopcorn requires an api_key (ApiKey header)".to_string(),
                )
            })?;

        let freeleech_only =
            parse_bool_setting("freeleech_only", settings.freeleech_only.as_deref())?
                .unwrap_or(false);
        let golden_popcorn_only = parse_bool_setting(
            "golden_popcorn_only",
            settings.golden_popcorn_only.as_deref(),
        )?
        .unwrap_or(false);
        let boost_golden_popcorn = parse_bool_setting(
            "boost_golden_popcorn",
            settings.boost_golden_popcorn.as_deref(),
        )?
        .unwrap_or(true);
        let boost_checked_releases = parse_bool_setting(
            "boost_checked_releases",
            settings.boost_checked_releases.as_deref(),
        )?
        .unwrap_or(true);
        let seed_ratio = parse_optional_f64_setting("seed_ratio", settings.seed_ratio.as_deref())?;
        let seed_time_minutes =
            parse_optional_i64_setting("seed_time_minutes", settings.seed_time_minutes.as_deref())?;

        Ok(Self {
            base_url,
            api_user,
            api_key,
            freeleech_only,
            golden_popcorn_only,
            boost_golden_popcorn,
            boost_checked_releases,
            seed_ratio,
            seed_time_minutes,
        })
    }
}

fn normalize_base_url(value: &str) -> Result<String, Error> {
    let trimmed = value.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err(invalid_config_error(
            "base_url",
            "PassThePopcorn requires a site URL".to_string(),
        ));
    }
    let parsed = url::Url::parse(trimmed).map_err(|error| {
        invalid_config_error(
            "base_url",
            format!("'{trimmed}' is not a valid URL: {error}"),
        )
    })?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(invalid_config_error(
            "base_url",
            format!("'{trimmed}' must be an http(s) URL with a host"),
        ));
    }
    Ok(trimmed.to_string())
}

fn parse_bool(raw: Option<&str>) -> Option<bool> {
    match raw?.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

fn parse_bool_setting(name: &str, raw: Option<&str>) -> Result<Option<bool>, Error> {
    let Some(value) = raw else {
        return Ok(None);
    };
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    parse_bool(Some(trimmed))
        .map(Some)
        .ok_or_else(|| invalid_config_error(name, format!("'{trimmed}' is not a valid boolean")))
}

fn parse_optional_f64_setting(name: &str, raw: Option<&str>) -> Result<Option<f64>, Error> {
    let Some(value) = raw else {
        return Ok(None);
    };
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let parsed = trimmed
        .parse::<f64>()
        .map_err(|_| invalid_config_error(name, format!("'{trimmed}' is not a valid number")))?;
    if !parsed.is_finite() || parsed < 0.0 {
        return Err(invalid_config_error(
            name,
            format!("'{trimmed}' must be a non-negative finite number"),
        ));
    }
    Ok(Some(parsed))
}

fn parse_optional_i64_setting(name: &str, raw: Option<&str>) -> Result<Option<i64>, Error> {
    let Some(value) = raw else {
        return Ok(None);
    };
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let parsed = trimmed
        .parse::<i64>()
        .map_err(|_| invalid_config_error(name, format!("'{trimmed}' is not a valid integer")))?;
    if parsed < 0 {
        return Err(invalid_config_error(
            name,
            format!("'{trimmed}' must be a non-negative integer"),
        ));
    }
    Ok(Some(parsed))
}

fn config_value(key: &str) -> Option<String> {
    component::config_get(key)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

// ---------------------------------------------------------------------------
// Config field helpers
// ---------------------------------------------------------------------------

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

scryer_indexer_v1_3_component_main!(
    descriptor = build_descriptor,
    search_rows = search,
    action = handle_action,
);

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod measure_tests;

#[cfg(test)]
mod tests {
    use scryer_plugin_pdk::component::collect_rows;
    use serde_json::json;

    use super::*;
    use scryer_plugin_pdk::component::StructuredPluginError;
    use scryer_plugin_sdk::PluginError;

    /// Every row of one answer in order, `None` for one that is no release.
    fn read_rows(
        config: &PassThePopcornConfig,
        body: &str,
    ) -> Result<Vec<Option<SearchResult>>, Error> {
        response_rows(config, &Document::from_text(body), false)?.collect()
    }

    /// The releases of one answer.
    fn parse_response(
        config: &PassThePopcornConfig,
        body: &str,
    ) -> Result<Vec<SearchResult>, Error> {
        Ok(read_rows(config, body)?.into_iter().flatten().collect())
    }

    /// The releases of one answer, and how many rows it held.
    fn parse_response_rows(
        config: &PassThePopcornConfig,
        body: &str,
    ) -> Result<(Vec<SearchResult>, usize), Error> {
        let rows = read_rows(config, body)?;
        let sent = rows.len();
        Ok((rows.into_iter().flatten().collect(), sent))
    }

    #[test]
    fn a_torrent_that_was_not_fetched_keeps_the_host_s_cause() {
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
            let error = scryer_plugin_pdk::error::plugin_error_from(&not_fetched(cause));
            assert_eq!(error.code, code, "{cause:?}");
        }
    }

    /// A host that holds what [`HeldPayload::from_bytes`] gives it.
    mod held_host {
        use std::cell::RefCell;

        use scryer_plugin_pdk::held::{HeldError, HeldHost, HeldPayload, install_held_host};

        thread_local! {
            static HELD: RefCell<Vec<Vec<u8>>> = const { RefCell::new(Vec::new()) };
        }

        struct Host;

        fn with<T>(payload: u32, read: impl FnOnce(&mut Vec<u8>) -> T) -> Result<T, HeldError> {
            HELD.with(|held| {
                held.borrow_mut()
                    .get_mut(payload as usize)
                    .map(read)
                    .ok_or(HeldError::UnknownPayload)
            })
        }

        impl HeldHost for Host {
            fn length(&self, payload: u32) -> Result<u64, HeldError> {
                with(payload, |bytes| bytes.len() as u64)
            }

            fn read(&self, payload: u32, offset: u64, length: u32) -> Result<Vec<u8>, HeldError> {
                with(payload, |bytes| {
                    let rest = bytes.get(offset as usize..).unwrap_or_default();
                    rest[..rest.len().min(length as usize)].to_vec()
                })
            }

            fn create(&self) -> Result<u32, HeldError> {
                HELD.with(|held| {
                    let mut held = held.borrow_mut();
                    held.push(Vec::new());
                    Ok(u32::try_from(held.len() - 1).unwrap())
                })
            }

            fn append(&self, payload: u32, bytes: &[u8]) -> Result<(), HeldError> {
                with(payload, |held| held.extend_from_slice(bytes))
            }

            fn release(&self, payload: u32) {
                let _ = with(payload, Vec::clear);
            }
        }

        pub fn hold(bytes: &[u8]) -> HeldPayload {
            install_held_host(&Host);
            HeldPayload::from_bytes(bytes).unwrap()
        }

        /// Keep `bytes` as the host does and return their number.
        pub fn keep(bytes: Vec<u8>) -> u32 {
            install_held_host(&Host);
            HELD.with(|held| {
                let mut held = held.borrow_mut();
                held.push(bytes);
                u32::try_from(held.len() - 1).unwrap()
            })
        }
    }

    /// A torrent stays on the host; anything else is told apart by its status
    /// and its opening.
    #[test]
    fn a_download_is_accepted_only_as_a_torrent() {
        let headers = BTreeMap::new();
        let download = |status, body: &[u8]| {
            classify_download_response(status, &headers, held_host::hold(body))
        };

        let torrent = download(200, b"d4:infod6:lengthi1eee").unwrap();
        assert_eq!(torrent.read_all(64).unwrap(), b"d4:infod6:lengthi1eee");

        let refusal = |status, body: &[u8]| {
            scryer_plugin_pdk::error::plugin_error_from(&download(status, body).unwrap_err()).code
        };
        assert_eq!(refusal(200, b""), PluginErrorCode::UpstreamUnavailable);
        assert_eq!(
            refusal(200, b"d4:infod6:length"),
            PluginErrorCode::UpstreamUnavailable
        );
        assert_eq!(
            refusal(200, b"<form action=\"login.php\">Login</form>"),
            PluginErrorCode::from("passthepopcorn.invalid_credentials")
        );
        assert_eq!(
            refusal(401, b""),
            PluginErrorCode::from("passthepopcorn.invalid_credentials")
        );
        assert_eq!(refusal(403, b""), PluginErrorCode::RateLimited);
    }

    /// Prowlarr `src/NzbDrone.Core.Test/Files/Indexers/PassThePopcorn/imdbsearch.json`
    /// (`PTPFixture.Should_parse_recent_feed_from_PTP`).
    const PROWLARR_IMDB_SEARCH_FIXTURE: &str = r#"{
  "TotalResults": "50",
  "Movies": [
    {
      "Title": "20th Century Women",
      "Year": "2016",
      "ImdbId": "4385888",
      "ReleaseDate": "2016-10-08",
      "GroupId": "155054",
      "Cover": "https://ptpimg.me/test.jpg",
      "Tags": [
        "comedy",
        "drama"
      ],
      "Directors": [
        {
          "Name": "Mike Mills",
          "Id": "1043525"
        }
      ],
      "TotalLeechers": 2,
      "TotalSeeders": 59,
      "TotalSnatched": 268,
      "MaxSize": 1916523989,
      "LastUploadTime": "2017-01-23 02:19:53",
      "Torrents": [
        {
          "Id": 506669,
          "Quality": "Standard Definition",
          "Source": "DVD",
          "Container": "MKV",
          "Codec": "x264",
          "Resolution": "NTSC",
          "VersionAttributes": [],
          "Scene": false,
          "Size": "1881562802",
          "UploadTime": "2017-01-23 02:19:53",
          "RemasterTitle": "Dolby AC-3",
          "Snatched": "143",
          "Seeders": "27",
          "Leechers": "0",
          "ReleaseName": "20th.Century.Women.2016.DVDSCR.x264.AC3-SHQ",
          "ReleaseGroup": "SHQ",
          "Checked": true,
          "GoldenPopcorn": true,
          "FreeleechType": "Freeleech"
        },
        {
          "Id": 506458,
          "Quality": "Standard Definition",
          "Source": "DVD",
          "Container": "AVI",
          "Codec": "XviD",
          "Resolution": "720x400",
          "VersionAttributes": [],
          "Scene": true,
          "Size": "1916523989",
          "UploadTime": "2017-01-22 02:27:47",
          "Snatched": "125",
          "Seeders": "32",
          "Leechers": "2",
          "ReleaseName": "20th.Century.Women.2016.DVDScr.XVID.AC3.HQ.Hive-CM8",
          "ReleaseGroup": "CM8",
          "Checked": false,
          "GoldenPopcorn": false
        }
      ]
    },
    {
      "Title": "Arrival",
      "Year": "2016",
      "ImdbId": "2543164",
      "ReleaseDate": "2016-09-01",
      "GroupId": "144150",
      "Cover": "https://ptpimg.me/test.jpg",
      "Tags": [
        "drama",
        "mystery",
        "sci.fi"
      ],
      "Directors": [
        {
          "Name": "Denis Villeneuve",
          "Id": "1012649"
        }
      ],
      "TotalLeechers": 23,
      "TotalSeeders": 599,
      "TotalSnatched": 2651,
      "MaxSize": 7758619184,
      "LastUploadTime": "2017-01-22 23:29:15",
      "Torrents": [
        {
          "Id": 506635,
          "Quality": "High Definition",
          "Source": "WEB",
          "Container": "MKV",
          "Codec": "x264",
          "Resolution": "720p",
          "VersionAttributes": [],
          "Scene": true,
          "Size": "3450057851",
          "UploadTime": "2017-01-22 23:25:15",
          "Snatched": "207",
          "Seeders": "71",
          "Leechers": "4",
          "ReleaseName": "Arrival.2016.720p.WEB-DL.DD5.1.H264-FGT",
          "ReleaseGroup": "FGT",
          "Checked": false,
          "GoldenPopcorn": false
        },
        {
          "Id": 506637,
          "Quality": "High Definition",
          "Source": "WEB",
          "Container": "MKV",
          "Codec": "x264",
          "Resolution": "1080p",
          "VersionAttributes": [],
          "Scene": false,
          "Size": "4112292373",
          "UploadTime": "2017-01-22 23:29:15",
          "Snatched": "529",
          "Seeders": "159",
          "Leechers": "14",
          "ReleaseName": "Arrival.2016.1080p.WEB-DL.DD5.1.H264-FGT",
          "ReleaseGroup": "FGT",
          "Checked": true,
          "GoldenPopcorn": false
        }
      ]
    }
  ],
  "AuthKey": "5201a7dc5fa6c48a3a7a26a0c2a8c28c",
  "PassKey": "d1a0b752a2b4c6d8e0f2a4b6c8d0e2f4"
}"#;

    pub(crate) fn config() -> PassThePopcornConfig {
        PassThePopcornConfig {
            base_url: DEFAULT_BASE_URL.to_string(),
            api_user: "myuser".to_string(),
            api_key: "mykey".to_string(),
            freeleech_only: false,
            golden_popcorn_only: false,
            boost_golden_popcorn: true,
            boost_checked_releases: true,
            seed_ratio: None,
            seed_time_minutes: None,
        }
    }

    fn credentials() -> HostSettings {
        HostSettings {
            api_user: Some("myuser".to_string()),
            api_key: Some("mykey".to_string()),
            ..HostSettings::default()
        }
    }

    fn request() -> SearchRequest {
        SearchRequest {
            limit: 1000,
            ..SearchRequest::default()
        }
    }

    fn plugin_error(error: &Error) -> PluginError {
        error
            .downcast_ref::<StructuredPluginError>()
            .expect("error should be a structured plugin error")
            .plugin_error()
            .clone()
    }

    fn error_code(error: &Error) -> PluginErrorCode {
        plugin_error(error).code
    }

    // -- Descriptor & Configuration -----------------------------------------

    #[test]
    fn descriptor_declares_movie_only_imdb_and_ptp_categories() {
        let descriptor = build_descriptor();
        assert_eq!(descriptor.id, "passthepopcorn");
        assert_eq!(descriptor.name, "PassThePopcorn Indexer");
        let ProviderDescriptor::Indexer(idx) = descriptor.provider else {
            panic!("expected indexer descriptor");
        };
        assert_eq!(idx.provider_type, "passthepopcorn");
        assert!(idx.provider_aliases.contains(&"ptp".to_string()));
        assert_eq!(idx.source_kind, IndexerSourceKind::Torrent);
        assert_eq!(idx.rate_limit_seconds, Some(4));
        assert!(idx.capabilities.search);
        assert!(idx.capabilities.imdb_search);
        assert!(!idx.capabilities.tvdb_search);
        assert!(!idx.capabilities.anidb_search);
        assert!(idx.capabilities.rss);
        assert_eq!(idx.capabilities.supported_query_facets, vec!["movie"]);
        assert_eq!(
            idx.capabilities.supported_ids.get("movie"),
            Some(&vec!["imdb_id".to_string()])
        );

        let category_model = idx
            .capabilities
            .category_model
            .expect("category model present");
        assert_eq!(category_model.categories.len(), 6);
        assert_eq!(category_model.categories[0].value, "1");
        assert_eq!(
            category_model.categories[0].label.as_deref(),
            Some("Feature Film")
        );
        assert_eq!(category_model.categories[5].value, "6");
        assert_eq!(
            category_model.categories[5].label.as_deref(),
            Some("Movie Collection")
        );
        assert_eq!(category_model.categories[0].facets, vec!["movie"]);

        let keys: Vec<&str> = idx.config_fields.iter().map(|f| f.key.as_str()).collect();
        assert!(keys.contains(&"base_url"));
        assert!(keys.contains(&"api_user"));
        assert!(keys.contains(&"api_key"));
        assert!(keys.contains(&"freeleech_only"));
        assert!(keys.contains(&"golden_popcorn_only"));
        assert!(keys.contains(&"boost_golden_popcorn"));
        assert!(keys.contains(&"boost_checked_releases"));

        assert_eq!(idx.scoring_policies.len(), 2);
        assert_eq!(idx.scoring_policies[0].name, "ptp_golden_popcorn_bonus");
        assert_eq!(idx.scoring_policies[0].applied_facets, vec!["movie"]);
        assert!(
            idx.scoring_policies[0]
                .rego_source
                .contains("input.release.extra.golden_popcorn == true")
        );
        assert!(
            idx.scoring_policies[0]
                .rego_source
                .contains("input.release.extra.boost_golden_popcorn != false")
        );
        assert_eq!(idx.scoring_policies[1].name, "ptp_checked_release_bonus");
        assert_eq!(idx.scoring_policies[1].applied_facets, vec!["movie"]);
        assert!(
            idx.scoring_policies[1]
                .rego_source
                .contains("input.release.extra.checked == true")
        );
        assert!(
            idx.scoring_policies[1]
                .rego_source
                .contains("input.release.extra.boost_checked_releases != false")
        );
    }

    #[test]
    fn configuration_validates_credentials_base_url_and_flags() {
        let resolved = PassThePopcornConfig::resolve(credentials()).expect("resolves");
        assert_eq!(resolved.base_url, "https://passthepopcorn.me");
        assert_eq!(resolved.api_user, "myuser");
        assert_eq!(resolved.api_key, "mykey");
        assert!(!resolved.freeleech_only);
        assert!(!resolved.golden_popcorn_only);
        assert!(resolved.boost_golden_popcorn);
        assert!(resolved.boost_checked_releases);

        let err = PassThePopcornConfig::resolve(HostSettings {
            api_user: None,
            ..credentials()
        })
        .unwrap_err();
        assert_eq!(error_code(&err), PluginErrorCode::InvalidConfig);

        let err = PassThePopcornConfig::resolve(HostSettings {
            api_key: Some("   ".to_string()),
            ..credentials()
        })
        .unwrap_err();
        assert_eq!(error_code(&err), PluginErrorCode::InvalidConfig);

        let err = PassThePopcornConfig::resolve(HostSettings {
            base_url: Some("ftp://passthepopcorn.me".to_string()),
            ..credentials()
        })
        .unwrap_err();
        assert_eq!(error_code(&err), PluginErrorCode::InvalidConfig);

        let err = PassThePopcornConfig::resolve(HostSettings {
            freeleech_only: Some("maybe".to_string()),
            ..credentials()
        })
        .unwrap_err();
        assert_eq!(error_code(&err), PluginErrorCode::InvalidConfig);

        let with_seed = PassThePopcornConfig::resolve(HostSettings {
            base_url: Some("https://passthepopcorn.me/".to_string()),
            freeleech_only: Some("true".to_string()),
            golden_popcorn_only: Some("1".to_string()),
            boost_golden_popcorn: Some("false".to_string()),
            boost_checked_releases: Some("0".to_string()),
            seed_ratio: Some("1.5".to_string()),
            seed_time_minutes: Some("4320".to_string()),
            ..credentials()
        })
        .expect("resolves");
        assert_eq!(with_seed.base_url, "https://passthepopcorn.me");
        assert!(with_seed.freeleech_only);
        assert!(with_seed.golden_popcorn_only);
        assert!(!with_seed.boost_golden_popcorn);
        assert!(!with_seed.boost_checked_releases);
        assert_eq!(with_seed.seed_ratio, Some(1.5));
        assert_eq!(with_seed.seed_time_minutes, Some(4320));
    }

    // -- Prowlarr Fixture Parsing -------------------------------------------

    #[test]
    fn parses_prowlarr_imdbsearch_fixture_matching_ptp_fixture_assertions() {
        let results = parse_response(&config(), PROWLARR_IMDB_SEARCH_FIXTURE).expect("parses");
        assert_eq!(results.len(), 4);

        let first = &results[0];
        assert_eq!(first.title, "20th.Century.Women.2016.DVDSCR.x264.AC3-SHQ");
        assert_eq!(
            first.download_url.as_deref(),
            Some(
                "https://passthepopcorn.me/torrents.php?action=download&id=506669&authkey=5201a7dc5fa6c48a3a7a26a0c2a8c28c&torrent_pass=d1a0b752a2b4c6d8e0f2a4b6c8d0e2f4"
            )
        );
        assert_eq!(
            first.info_url.as_deref(),
            Some("https://passthepopcorn.me/torrents.php?id=155054&torrentid=506669")
        );
        assert_eq!(first.guid, first.info_url);
        assert_eq!(first.published_at.as_deref(), Some("2017-01-23T02:19:53Z"));
        assert_eq!(first.size_bytes, Some(1_881_562_802));
        assert_eq!(first.seeders, Some(27));
        assert_eq!(first.leechers, Some(0));
        assert_eq!(first.peers, Some(27));
        assert_eq!(first.grabs, Some(143));
        assert_eq!(first.download_volume_factor, Some(0.0));
        assert_eq!(first.upload_volume_factor, Some(1.0));
        assert_eq!(
            first.provider_extra.get("freeleech"),
            Some(&Value::Bool(true))
        );
        assert_eq!(
            first.provider_extra.get("downloadvolumefactor"),
            Some(&Value::from(0.0))
        );
        assert_eq!(
            first.provider_extra.get("uploadvolumefactor"),
            Some(&Value::from(1.0))
        );
        assert_eq!(
            first.provider_extra.get("golden_popcorn"),
            Some(&Value::Bool(true))
        );
        assert_eq!(
            first.provider_extra.get("checked"),
            Some(&Value::Bool(true))
        );
        assert_eq!(
            first.provider_extra.get("boost_golden_popcorn"),
            Some(&Value::Bool(true))
        );
        assert_eq!(
            first.provider_extra.get("boost_checked_releases"),
            Some(&Value::Bool(true))
        );
        assert!(first.indexer_flags.iter().any(|f| f == "freeleech"));
        assert!(first.indexer_flags.iter().any(|f| f == "golden"));
        assert!(first.indexer_flags.iter().any(|f| f == "approved"));
        assert!(!first.indexer_flags.iter().any(|f| f == "scene"));
        assert_eq!(
            first.external_ids.get("imdb_id").map(String::as_str),
            Some("tt4385888")
        );
        assert_eq!(first.source.as_deref(), Some("DVD"));
        assert_eq!(first.container.as_deref(), Some("MKV"));
        assert_eq!(first.codec.as_deref(), Some("x264"));
        assert_eq!(first.resolution.as_deref(), Some("NTSC"));

        let second = &results[1];
        assert_eq!(
            second.title,
            "20th.Century.Women.2016.DVDScr.XVID.AC3.HQ.Hive-CM8"
        );
        assert_eq!(second.seeders, Some(32));
        assert_eq!(second.leechers, Some(2));
        assert_eq!(second.peers, Some(34));
        assert_eq!(second.grabs, Some(125));
        assert_eq!(second.download_volume_factor, Some(1.0));
        assert_eq!(second.upload_volume_factor, Some(1.0));
        assert!(second.indexer_flags.iter().any(|f| f == "scene"));
        assert_eq!(second.origin.as_deref(), Some("Scene"));

        let fourth = &results[3];
        assert_eq!(fourth.title, "Arrival.2016.1080p.WEB-DL.DD5.1.H264-FGT");
        assert!(fourth.indexer_flags.iter().any(|f| f == "approved"));
        assert!(!fourth.indexer_flags.iter().any(|f| f == "golden"));
        assert_eq!(
            fourth.external_ids.get("imdb_id").map(String::as_str),
            Some("tt2543164")
        );
    }

    #[test]
    fn enforces_freeleech_only_and_golden_popcorn_only_client_side() {
        let mut fl_config = config();
        fl_config.freeleech_only = true;
        let fl_results = parse_response(&fl_config, PROWLARR_IMDB_SEARCH_FIXTURE).expect("parses");
        assert_eq!(fl_results.len(), 1);
        assert!(fl_results[0].title.starts_with("20th.Century.Women"));

        let mut gp_config = config();
        gp_config.golden_popcorn_only = true;
        let gp_results = parse_response(&gp_config, PROWLARR_IMDB_SEARCH_FIXTURE).expect("parses");
        assert_eq!(gp_results.len(), 1);
        assert_eq!(
            gp_results[0].provider_extra.get("golden_popcorn"),
            Some(&Value::Bool(true))
        );
    }

    #[test]
    fn maps_freeleech_half_leech_and_neutral_leech_volume_factors() {
        let body = r#"{
          "TotalResults": "3",
          "Movies": [{
            "Title": "Test",
            "Year": "2020",
            "ImdbId": "0076759",
            "GroupId": "10",
            "Torrents": [
              {
                "Id": 1,
                "ReleaseName": "Test.Freeleech",
                "FreeleechType": "Freeleech",
                "InfoHash": "ABCDEF0123456789ABCDEF0123456789ABCDEF01"
              },
              {
                "Id": 2,
                "ReleaseName": "Test.HalfLeech",
                "FreeleechType": "Half Leech"
              },
              {
                "Id": 3,
                "ReleaseName": "Test.NeutralLeech",
                "FreeleechType": "Neutral Leech"
              }
            ]
          }]
        }"#;
        let results = parse_response(&config(), body).expect("parses");
        assert_eq!(results.len(), 3);

        assert_eq!(results[0].download_volume_factor, Some(0.0));
        assert_eq!(results[0].upload_volume_factor, Some(1.0));
        assert!(results[0].indexer_flags.iter().any(|f| f == "freeleech"));
        assert_eq!(
            results[0].info_hash_v1.as_deref(),
            Some("abcdef0123456789abcdef0123456789abcdef01")
        );
        assert_eq!(
            results[0].external_ids.get("imdb_id").map(String::as_str),
            Some("tt0076759")
        );

        assert_eq!(results[1].download_volume_factor, Some(0.5));
        assert_eq!(results[1].upload_volume_factor, Some(1.0));
        assert!(results[1].indexer_flags.iter().any(|f| f == "halfleech"));

        assert_eq!(results[2].download_volume_factor, Some(0.0));
        assert_eq!(results[2].upload_volume_factor, Some(0.0));
        assert!(
            results[2]
                .indexer_flags
                .iter()
                .any(|f| f == "neutral_upload")
        );

        // Freeleech-only keeps every torrent with a zero download factor.
        let mut fl_config = config();
        fl_config.freeleech_only = true;
        let fl_results = parse_response(&fl_config, body).expect("parses");
        let fl_titles: Vec<&str> = fl_results.iter().map(|r| r.title.as_str()).collect();
        assert_eq!(fl_titles, vec!["Test.Freeleech", "Test.NeutralLeech"]);
    }

    #[test]
    fn response_without_movies_is_zero_results() {
        for body in [
            r#"{"TotalResults":"0"}"#,
            r#"{"TotalResults":"","Movies":null}"#,
            r#"{}"#,
        ] {
            let (results, rows) = parse_response_rows(&config(), body).expect("zero results");
            assert!(results.is_empty());
            assert_eq!(rows, 0);
        }

        let err = parse_response(
            &config(),
            r#"{"Result":"ERROR","Message":"Something broke"}"#,
        )
        .unwrap_err();
        assert_eq!(error_code(&err), PluginErrorCode::UpstreamUnavailable);
    }

    // -- Request Generation -------------------------------------------------

    #[test]
    fn builds_recent_imdb_and_text_search_urls_like_prowlarr() {
        let cfg = config();

        // Recent poll: no searchstr
        let recent_tiers = build_query_tiers(&cfg, &request());
        assert_eq!(recent_tiers.len(), 1);
        assert_eq!(
            search_url(&cfg, &recent_tiers[0]),
            "https://passthepopcorn.me/torrents.php?order_by=time&order_way=desc&action=advanced&json=noredirect&grouping=0"
        );

        // Movie search with IMDb ID and fallback query text: 2 tiers
        let mut req = request();
        req.facet = Some("movie".to_string());
        req.ids.insert("imdb_id".to_string(), "76759".to_string());
        req.query = "Star Wars".to_string();
        let tiers = build_query_tiers(&cfg, &req);
        assert_eq!(tiers.len(), 2);
        assert_eq!(tiers[0].searchstr.as_deref(), Some("tt0076759"));
        assert_eq!(tiers[1].searchstr.as_deref(), Some("Star Wars"));
        assert_eq!(
            search_url(&cfg, &tiers[0]),
            "https://passthepopcorn.me/torrents.php?searchstr=tt0076759&order_by=time&order_way=desc&action=advanced&json=noredirect&grouping=0"
        );
    }

    #[test]
    fn includes_freeleech_golden_popcorn_categories_and_page_in_search_url() {
        let mut cfg = config();
        cfg.freeleech_only = true;
        cfg.golden_popcorn_only = true;

        let mut req = request();
        req.query = "Dune".to_string();
        req.categories = vec!["2000".to_string()];
        let tiers = build_query_tiers(&cfg, &req);
        assert_eq!(tiers.len(), 1);
        let paged = page_query(&tiers[0], 2);
        assert_eq!(
            search_url(&cfg, &paged),
            "https://passthepopcorn.me/torrents.php?searchstr=Dune&freetorrent=1&scene=2&order_by=time&order_way=desc&action=advanced&json=noredirect&grouping=0&filter_cat%5B1%5D=1&filter_cat%5B2%5D=1&filter_cat%5B3%5D=1&filter_cat%5B4%5D=1&filter_cat%5B5%5D=1&filter_cat%5B6%5D=1&page=3"
        );
    }

    #[test]
    fn skips_tv_series_anime_and_non_movie_category_requests() {
        let cfg = config();

        let mut series_req = request();
        series_req.facet = Some("series".to_string());
        series_req.query = "Breaking Bad".to_string();
        assert!(build_query_tiers(&cfg, &series_req).is_empty());

        let mut ep_req = request();
        ep_req.query = "Breaking Bad".to_string();
        ep_req.season = Some(1);
        ep_req.episode = Some(1);
        assert!(build_query_tiers(&cfg, &ep_req).is_empty());

        let mut tv_cat_req = request();
        tv_cat_req.query = "Breaking Bad".to_string();
        tv_cat_req.categories = vec!["5000".to_string()];
        assert!(build_query_tiers(&cfg, &tv_cat_req).is_empty());

        // Jackett-style unscoped TV episode query string
        let mut s01e02_req = request();
        s01e02_req.query = "Breaking Bad S01E02".to_string();
        assert!(build_query_tiers(&cfg, &s01e02_req).is_empty());

        let mut season_token_req = request();
        season_token_req.query = "Breaking.Bad.S01.1080p".to_string();
        assert!(build_query_tiers(&cfg, &season_token_req).is_empty());

        // Non-movie external ID (tvdb_id without imdb_id)
        let mut tvdb_req = request();
        tvdb_req.query = "Breaking Bad".to_string();
        tvdb_req
            .ids
            .insert("tvdb_id".to_string(), "81189".to_string());
        assert!(build_query_tiers(&cfg, &tvdb_req).is_empty());

        // A TV-style id on an explicit movie request falls through to the text tier.
        let mut movie_tvdb_req = tvdb_req.clone();
        movie_tvdb_req.facet = Some("movie".to_string());
        movie_tvdb_req.query = "Arrival".to_string();
        let movie_tvdb_tiers = build_query_tiers(&cfg, &movie_tvdb_req);
        assert_eq!(movie_tvdb_tiers.len(), 1);
        assert_eq!(movie_tvdb_tiers[0].searchstr.as_deref(), Some("Arrival"));

        movie_tvdb_req.query = String::new();
        assert!(build_query_tiers(&cfg, &movie_tvdb_req).is_empty());

        // An explicit movie facet does not let episode requests through.
        let mut movie_ep_req = movie_tvdb_req.clone();
        movie_ep_req.query = "Breaking Bad S01E02".to_string();
        assert!(build_query_tiers(&cfg, &movie_ep_req).is_empty());

        // Category 6 (Movie Collection) is accepted as a valid movie category
        let mut col_req = request();
        col_req.query = "Star Wars".to_string();
        col_req.categories = vec!["6".to_string()];
        let col_tiers = build_query_tiers(&cfg, &col_req);
        assert_eq!(col_tiers.len(), 1);
        assert_eq!(col_tiers[0].categories, vec![6]);
    }

    #[test]
    fn parses_ptp_wiki_interstellar_grouped_and_ungrouped_payloads() {
        // Excerpt from the official PTP API wiki article (wiki.php?action=article&id=91)
        // exercising empty AuthKey/PassKey, BuildTime, Page, CategoryId, null ReleaseGroup,
        // null group totals on ungrouped results, and FilePath/FileList.
        let wiki_payload = r#"{
            "TotalResults": "1",
            "BuildTime": "2025-07-05 03:24:04",
            "Movies": [
                {
                    "GroupId": "120055",
                    "CategoryId": "1",
                    "Title": "Interstellar",
                    "Year": "2014",
                    "Cover": "",
                    "Tags": ["drama", "adventure", "sci.fi"],
                    "Directors": [{"Name": "Christopher Nolan", "Id": "4"}],
                    "ImdbId": "0816692",
                    "LastUploadTime": null,
                    "MaxSize": null,
                    "TotalSnatched": null,
                    "TotalSeeders": null,
                    "TotalLeechers": null,
                    "Torrents": [
                        {
                            "Id": 444986,
                            "Quality": "High Definition",
                            "Source": "Blu-ray",
                            "Container": "MKV",
                            "Codec": "x264",
                            "Resolution": "1080p",
                            "Scene": false,
                            "Size": "22607720948",
                            "UploadTime": "2016-09-06 01:54:01",
                            "FilePath": "Interstellar.2014.PROPER.1080p.BluRay.DTS.x264-SoP",
                            "FileList": [
                                {
                                    "Path": "Interstellar.2014.PROPER.1080p.BluRay.DTS.x264-SoP.mkv",
                                    "Size": "22607720948"
                                }
                            ],
                            "Snatched": "4725",
                            "Seeders": "938",
                            "Leechers": "0",
                            "ReleaseName": "Interstellar.2014.PROPER.1080p.BluRay.DTS.x264-SoP",
                            "ReleaseGroup": null,
                            "Checked": true,
                            "GoldenPopcorn": true
                        }
                    ]
                }
            ],
            "Page": "Browse",
            "AuthKey": "",
            "PassKey": ""
        }"#;

        let results = parse_response(&config(), wiki_payload).expect("parses wiki payload");
        assert_eq!(results.len(), 1);
        let r = &results[0];
        assert_eq!(
            r.title,
            "Interstellar.2014.PROPER.1080p.BluRay.DTS.x264-SoP"
        );
        // Empty AuthKey/PassKey omits authkey & torrent_pass from the download URL
        assert_eq!(
            r.download_url.as_deref(),
            Some("https://passthepopcorn.me/torrents.php?action=download&id=444986")
        );
        assert_eq!(
            r.info_url.as_deref(),
            Some("https://passthepopcorn.me/torrents.php?id=120055&torrentid=444986")
        );
        assert_eq!(
            r.external_ids.get("imdb_id").map(String::as_str),
            Some("tt0816692")
        );
        assert_eq!(r.categories, vec!["Movies", "Feature Film"]);
        assert_eq!(r.provider_categories, vec!["1", "2000"]);
    }

    // -- Error Classification & End-to-End Canned Host ----------------------

    mod canned_host {
        use std::cell::RefCell;
        use std::collections::HashMap;
        use std::future::Future;
        use std::pin::Pin;
        use std::task::{Context, Poll, Waker};

        use super::held_host;
        use scryer_plugin_pdk::held::{
            HeldHttpError, HeldHttpHost, HostHttpRequest, HostHttpResponse, install_held_http_host,
        };
        use scryer_plugin_pdk::runtime::{
            HostError, HostRuntime, PluginHttpFieldsResponse, PluginHttpRequest,
            install_host_runtime,
        };

        #[derive(Clone)]
        pub struct CannedReply {
            pub status: u16,
            pub headers: Vec<(String, String)>,
            pub body: Vec<u8>,
        }

        #[derive(Default)]
        struct Canned {
            active: bool,
            config: HashMap<String, String>,
            replies: Vec<CannedReply>,
            requests: Vec<PluginHttpRequest>,
            now_ms: u64,
        }

        thread_local! {
            static CANNED: RefCell<Canned> = RefCell::new(Canned::default());
        }

        struct CannedHost;

        static HOST: CannedHost = CannedHost;

        /// Record `request` and take the next reply; the last one repeats.
        fn answer(request: PluginHttpRequest) -> Option<CannedReply> {
            CANNED.with(|canned| {
                let mut canned = canned.borrow_mut();
                if !canned.active {
                    return None;
                }
                canned.requests.push(request);
                if canned.replies.len() > 1 {
                    Some(canned.replies.remove(0))
                } else {
                    canned.replies.first().cloned()
                }
            })
        }

        impl HeldHttpHost for CannedHost {
            fn http(
                &self,
                request: HostHttpRequest,
            ) -> Pin<Box<dyn Future<Output = Result<HostHttpResponse, HeldHttpError>> + '_>>
            {
                Box::pin(async move {
                    let recorded = PluginHttpRequest {
                        url: request.url,
                        method: Some(request.method),
                        headers: request.headers.into_iter().collect(),
                        body: Vec::new(),
                    };
                    let reply = answer(recorded).ok_or(HeldHttpError::Transport)?;
                    let length = reply.body.len() as u64;
                    match request.max_response_bytes {
                        Some(limit) if length > limit => {
                            Err(HeldHttpError::ResponseTooLarge(limit))
                        }
                        _ => Ok(HostHttpResponse {
                            status: reply.status,
                            headers: reply.headers,
                            body: held_host::keep(reply.body),
                            length,
                        }),
                    }
                })
            }
        }

        impl HostRuntime for CannedHost {
            fn http_fields(
                &self,
                request: PluginHttpRequest,
            ) -> Pin<Box<dyn Future<Output = Result<PluginHttpFieldsResponse, HostError>> + '_>>
            {
                Box::pin(async move {
                    let reply = answer(request).ok_or(HostError::Transport)?;
                    Ok(PluginHttpFieldsResponse {
                        status: reply.status,
                        headers: reply.headers,
                        body: reply.body,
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

        pub fn setup(config: &[(&str, &str)], replies: Vec<CannedReply>) {
            install_host_runtime(&HOST);
            install_held_http_host(&HOST);
            CANNED.with(|canned| {
                *canned.borrow_mut() = Canned {
                    active: true,
                    config: config
                        .iter()
                        .map(|(k, v)| (k.to_string(), v.to_string()))
                        .collect(),
                    replies,
                    requests: Vec::new(),
                    now_ms: 1_000_000,
                };
            });
        }

        pub fn recorded_requests() -> Vec<PluginHttpRequest> {
            CANNED.with(|canned| canned.borrow().requests.clone())
        }

        pub fn run<T>(future: impl Future<Output = T>) -> T {
            let mut future = std::pin::pin!(future);
            match future
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
            {
                Poll::Ready(output) => output,
                Poll::Pending => panic!("canned host never suspends"),
            }
        }
    }

    #[test]
    fn tiered_search_falls_back_from_empty_imdb_tier_to_text_tier_and_sends_auth_headers() {
        let empty_json = r#"{"TotalResults":"0","Movies":[],"AuthKey":"a","PassKey":"p"}"#;
        canned_host::setup(
            &[("api_user", "alice"), ("api_key", "secret123")],
            vec![
                canned_host::CannedReply {
                    status: 200,
                    headers: vec![("Content-Type".to_string(), "application/json".to_string())],
                    body: empty_json.as_bytes().to_vec(),
                },
                canned_host::CannedReply {
                    status: 200,
                    headers: vec![("Content-Type".to_string(), "application/json".to_string())],
                    body: PROWLARR_IMDB_SEARCH_FIXTURE.as_bytes().to_vec(),
                },
            ],
        );

        let mut req = request();
        req.facet = Some("movie".to_string());
        req.ids
            .insert("imdb_id".to_string(), "tt4385888".to_string());
        req.query = "20th Century Women".to_string();

        let mut rows = RowSink::collecting();
        let response = canned_host::run(search(req, &mut rows)).expect("search succeeds");
        assert!(response.results.is_empty());
        let pushed: Vec<Option<String>> = rows
            .into_collected()
            .into_iter()
            .map(|row| row.guid)
            .collect();
        let in_answer_order: Vec<Option<String>> =
            parse_response(&config(), PROWLARR_IMDB_SEARCH_FIXTURE)
                .expect("parses")
                .into_iter()
                .map(|row| row.guid)
                .collect();
        assert_eq!(pushed.len(), 4);
        assert_eq!(pushed, in_answer_order);

        let requests = canned_host::recorded_requests();
        assert_eq!(requests.len(), 2);
        assert!(requests[0].url.contains("searchstr=tt4385888"));
        assert!(requests[1].url.contains("searchstr=20th+Century+Women"));
        assert_eq!(
            requests[0].headers.get("ApiUser").map(String::as_str),
            Some("alice")
        );
        assert_eq!(
            requests[0].headers.get("ApiKey").map(String::as_str),
            Some("secret123")
        );
    }

    #[test]
    fn classifies_401_429_redirects_and_html_login_pages() {
        let headers = BTreeMap::new();
        let err_401 = classify_response(401, &headers, b"Unauthorized").unwrap_err();
        assert_eq!(
            error_code(&err_401),
            PluginErrorCode::from(codes::INVALID_PASSKEY)
        );

        let headers_429 = BTreeMap::from([("Retry-After".to_string(), "120".to_string())]);
        let err_429 = classify_response(429, &headers_429, b"Too Many Requests").unwrap_err();
        let pe_429 = plugin_error(&err_429);
        assert_eq!(pe_429.code, PluginErrorCode::RateLimited);
        assert_eq!(pe_429.retry_after_seconds, Some(120));

        // Popcorn Quota 429 message from official PTP API docs
        let err_quota = classify_response(
            429,
            &headers,
            b"Your popcorn quota has been reached, come back later!",
        )
        .unwrap_err();
        assert_eq!(error_code(&err_quota), PluginErrorCode::RateLimited);

        // TV search block 429 message from official PTP API docs ("We are not a TV indexer. ")
        // is classified as a permanent error rather than a retryable rate-limit
        let err_tv_block =
            classify_response(429, &headers, b"We are not a TV indexer. ").unwrap_err();
        assert_eq!(error_code(&err_tv_block), PluginErrorCode::Permanent);

        // Every 403 is PTP's query limit, whatever the body says.
        let err_403 = classify_response(403, &headers, b"Forbidden").unwrap_err();
        let pe_403 = plugin_error(&err_403);
        assert_eq!(pe_403.code, PluginErrorCode::RateLimited);
        assert_eq!(
            pe_403.retry_after_seconds,
            Some(RATE_LIMITED_FALLBACK_SECONDS)
        );
        let err_403_minutes =
            classify_response(403, &headers, b"Query limit reached, wait 15 minutes").unwrap_err();
        assert_eq!(
            plugin_error(&err_403_minutes).retry_after_seconds,
            Some(900)
        );

        let headers_login_redirect = BTreeMap::from([(
            "Location".to_string(),
            "https://passthepopcorn.me/login.php".to_string(),
        )]);
        let err_redirect = classify_response(302, &headers_login_redirect, b"").unwrap_err();
        assert_eq!(
            error_code(&err_redirect),
            PluginErrorCode::from(codes::INVALID_PASSKEY)
        );

        let headers_html = BTreeMap::from([("Content-Type".to_string(), "text/html".to_string())]);
        let err_html = classify_response(
            200,
            &headers_html,
            b"<html><form action=\"login.php\">Login</form></html>",
        )
        .unwrap_err();
        assert_eq!(
            error_code(&err_html),
            PluginErrorCode::from(codes::INVALID_PASSKEY)
        );
    }

    #[test]
    fn grab_action_fetches_bencoded_torrent_with_api_headers() {
        let fake_torrent =
            b"d8:announce35:https://passthepopcorn.me/announce4:infod4:name8:test.mkvee";
        canned_host::setup(
            &[("api_user", "alice"), ("api_key", "secret123")],
            vec![
                canned_host::CannedReply {
                    status: 200,
                    headers: vec![(
                        "Content-Disposition".to_string(),
                        "attachment; filename=\"20th.Century.Women.torrent\"".to_string(),
                    )],
                    body: fake_torrent.to_vec(),
                },
                canned_host::CannedReply {
                    status: 200,
                    headers: vec![],
                    body: fake_torrent.to_vec(),
                },
            ],
        );

        // Host sends `{"url": "..."}` during `indexer_grab`
        let action_req = PluginActionRequest {
            action: "grab".to_string(),
            payload: json!({
                "url": "https://passthepopcorn.me/torrents.php?action=download&id=506669"
            }),
        };
        let action_resp = canned_host::run(handle_action(action_req)).expect("grab succeeds");
        assert_eq!(
            action_resp.url,
            "https://passthepopcorn.me/torrents.php?action=download&id=506669"
        );
        assert_eq!(action_resp.method, None);
        assert_eq!(action_resp.headers, None);
        assert_eq!(
            action_resp.file,
            Some(component::GrabFile {
                file_name: Some("20th.Century.Women.torrent".to_string()),
                content_type: TORRENT_MIME_TYPE.to_string(),
            })
        );
        assert_eq!(action_resp.body.read_all(1024).unwrap(), fake_torrent);

        // Also supports bare string URL payload
        let bare_req = PluginActionRequest {
            action: "grab".to_string(),
            payload: Value::String(
                "https://passthepopcorn.me/torrents.php?action=download&id=506669".to_string(),
            ),
        };
        let bare_resp = canned_host::run(handle_action(bare_req)).expect("bare string grab");
        assert_eq!(
            bare_resp.file.and_then(|file| file.file_name).as_deref(),
            Some("passthepopcorn-506669.torrent")
        );

        // Relative URLs resolve against base_url.
        let relative_req = PluginActionRequest {
            action: "grab".to_string(),
            payload: json!({ "url": "torrents.php?action=download&id=506669" }),
        };
        let relative_resp =
            canned_host::run(handle_action(relative_req)).expect("relative url grab");
        assert_eq!(
            relative_resp.url,
            "https://passthepopcorn.me/torrents.php?action=download&id=506669"
        );

        let requests = canned_host::recorded_requests();
        assert_eq!(requests.len(), 3);
        assert_eq!(
            requests[0].headers.get("ApiUser").map(String::as_str),
            Some("alice")
        );
        assert_eq!(
            requests[0].headers.get("ApiKey").map(String::as_str),
            Some("secret123")
        );
    }

    /// The reply names the torrent, which stays on the host.
    #[test]
    fn a_grab_names_the_held_torrent() {
        canned_host::setup(
            &[("api_user", "alice"), ("api_key", "secret123")],
            vec![canned_host::CannedReply {
                status: 200,
                headers: vec![],
                body: b"d4:infod4:name1:\xffee".to_vec(),
            }],
        );
        let encoded = canned_host::run(component::dispatch_action(
            br#"{"action":"grab","payload":{"url":"torrents.php?action=download&id=506669"}}"#
                .to_vec(),
            handle_action,
        ))
        .unwrap();
        assert_eq!(
            String::from_utf8(encoded).unwrap(),
            r#"{"ok":{"payload":{"url":"https://passthepopcorn.me/torrents.php?action=download&id=506669","held_body":0,"file_name":"passthepopcorn-506669.torrent","content_type":"application/x-bittorrent"}}}"#
        );
    }

    /// A body of the size a grab reply is measured at.
    #[test]
    #[ignore = "measurement; run explicitly in release"]
    fn measure_passthepopcorn_grab() {
        const FILE: usize = 15_000_000;
        let mut body = b"d4:infod4:name1:a6:pieces".to_vec();
        body.extend((body.len()..FILE - 1).map(|index| (index * 167) as u8));
        body.push(b'e');
        canned_host::setup(
            &[("api_user", "alice"), ("api_key", "secret123")],
            vec![canned_host::CannedReply {
                status: 200,
                headers: vec![],
                body,
            }],
        );
        let (reply, peak, time) = scryer_plugin_measure::measure_once(|| {
            canned_host::run(component::dispatch_action(
                br#"{"action":"grab","payload":{"url":"torrents.php?action=download&id=1"}}"#
                    .to_vec(),
                handle_action,
            ))
            .unwrap()
        });
        eprintln!(
            "measure passthepopcorn grab torrent={FILE} B reply={} B peak_heap={peak} B time={:.2} ms",
            reply.len(),
            time.as_secs_f64() * 1000.0
        );
    }

    #[test]
    fn grab_action_refuses_urls_off_the_configured_base_url() {
        canned_host::setup(
            &[("api_user", "alice"), ("api_key", "secret123")],
            vec![canned_host::CannedReply {
                status: 200,
                headers: vec![],
                body: b"d4:infod4:name1:xee".to_vec(),
            }],
        );

        for url in [
            "https://elsewhere.example/torrents.php?action=download&id=1",
            "http://passthepopcorn.me/torrents.php?action=download&id=1",
            "https://passthepopcorn.me:8443/torrents.php?action=download&id=1",
            "//elsewhere.example/torrents.php?action=download&id=1",
        ] {
            let req = PluginActionRequest {
                action: "grab".to_string(),
                payload: json!({ "url": url }),
            };
            let err = canned_host::run(handle_action(req)).unwrap_err();
            assert_eq!(error_code(&err), PluginErrorCode::Unsupported, "{url}");
        }
        assert!(canned_host::recorded_requests().is_empty());
    }

    #[test]
    fn rfc3339_roundtrips_unix_timestamps() {
        for ts in [1, 951_782_400, 1_485_137_993, 1_800_000_000] {
            let rendered = unix_to_rfc3339(ts).expect("renders");
            assert_eq!(rfc3339_to_unix(&rendered), Some(ts));
        }
        assert_eq!(
            normalize_published_at("2017-01-23 02:19:53"),
            Some("2017-01-23T02:19:53Z".to_string())
        );
        assert_eq!(
            normalize_published_at("2017-01-23T02:19:53+0000"),
            Some("2017-01-23T02:19:53Z".to_string())
        );
    }

    // -- RSS Catch-Up Paging ------------------------------------------------

    const NEWEST_TIME: i64 = 1_800_000_000;
    const NEWEST_ID: i64 = 500_000;

    fn published_at_for(id: i64) -> String {
        unix_to_rfc3339(NEWEST_TIME - (NEWEST_ID - id) * 60).unwrap()
    }

    fn feed_movie(id: i64) -> String {
        format!(
            r#"{{"GroupId":"100","Torrents":[{{"Id":{id},"ReleaseName":"Synthetic.Movie.{id}.2024.1080p.BluRay.x264-GROUP","UploadTime":"{}"}}]}}"#,
            published_at_for(id).replace('T', " ").trim_end_matches('Z')
        )
    }

    fn feed_page(index: usize) -> Vec<u8> {
        let newest = NEWEST_ID - (index * MAX_PAGE_SIZE) as i64;
        let movies: Vec<String> = (0..MAX_PAGE_SIZE as i64)
            .map(|n| feed_movie(newest - n))
            .collect();
        format!(r#"{{"Movies":[{}],"AuthKey":"ak"}}"#, movies.join(",")).into_bytes()
    }

    fn marker(identity: Option<&str>, published: String) -> PluginRssCatchUp {
        PluginRssCatchUp {
            last_seen_published_at: published,
            last_seen_identity: identity.map(str::to_string),
        }
    }

    fn details(error: &Error) -> IndexerSearchPluginError {
        match plugin_error(error).details {
            Some(PluginErrorDetails::IndexerSearch(details)) => details,
            other => panic!("expected IndexerSearch details, got {other:?}"),
        }
    }

    fn partial_results(error: &Error) -> (SearchResponse, IndexerSearchIncompleteReason) {
        match details(error) {
            IndexerSearchPluginError::PartialResults {
                response, reason, ..
            } => (*response, reason),
            other => panic!("expected partial results, got {other:?}"),
        }
    }

    fn run_catch_up(
        marker: &PluginRssCatchUp,
        respond: impl Fn(usize) -> Result<Vec<u8>, Error>,
    ) -> (Result<SearchResponse, Error>, Vec<usize>) {
        let pages = std::cell::RefCell::new(Vec::new());
        let outcome = canned_host::run(collect_rows(async |rows: &mut RowSink| {
            catch_up_search(
                marker,
                &config(),
                async |page| {
                    pages.borrow_mut().push(page);
                    respond(page)
                },
                || true,
                rows,
            )
            .await
        }));
        (outcome, pages.into_inner())
    }

    #[test]
    fn catch_up_paging_uses_one_based_page_parameter_and_stops_at_marker() {
        let recent = build_query_tiers(&config(), &request()).remove(0);
        assert_eq!(page_query(&recent, 0).page, None);
        assert_eq!(page_query(&recent, 1).page, Some(2));
        assert_eq!(page_query(&recent, 2).page, Some(3));

        let last_seen = NEWEST_ID - 2 * MAX_PAGE_SIZE as i64 - 7;
        let m = marker(
            Some(&format!(
                "https://passthepopcorn.me/torrents.php?id=100&torrentid={last_seen}"
            )),
            published_at_for(last_seen),
        );
        let (outcome, pages) = run_catch_up(&m, |page| Ok(feed_page(page)));
        assert_eq!(outcome.expect("complete").results.len(), 3 * MAX_PAGE_SIZE);
        assert_eq!(pages, vec![0, 1, 2]);
    }

    #[test]
    fn catch_up_returns_partial_results_when_rate_limited_or_page_ceiling_reached() {
        let m = marker(
            Some("https://passthepopcorn.me/torrents.php?id=100&torrentid=1"),
            published_at_for(1),
        );
        let (outcome, pages) = run_catch_up(&m, |page| Ok(feed_page(page)));
        assert_eq!(pages.len(), MAX_CATCH_UP_PAGES);
        let err = outcome.expect_err("ceiling reached");
        let (resp, reason) = partial_results(&err);
        assert_eq!(reason, IndexerSearchIncompleteReason::PageCeilingReached);
        assert_eq!(resp.results.len(), MAX_CATCH_UP_PAGES * MAX_PAGE_SIZE);

        let (rl_outcome, rl_pages) = run_catch_up(&m, |page| {
            if page < 2 {
                Ok(feed_page(page))
            } else {
                Err(rate_limited_error(600, "429".to_string()))
            }
        });
        assert_eq!(rl_pages, vec![0, 1, 2]);
        let rl_err = rl_outcome.expect_err("rate limited on page 2");
        assert_eq!(error_code(&rl_err), PluginErrorCode::RateLimited);
        let (rl_resp, rl_reason) = partial_results(&rl_err);
        assert_eq!(rl_reason, IndexerSearchIncompleteReason::RateLimited);
        assert_eq!(rl_resp.results.len(), 2 * MAX_PAGE_SIZE);
    }

    #[test]
    fn parse_response_rows_counts_filtered_rows_for_page_fullness() {
        let mut gp_config = config();
        gp_config.golden_popcorn_only = true;
        let (results, raw_rows) =
            parse_response_rows(&gp_config, PROWLARR_IMDB_SEARCH_FIXTURE).expect("parses");
        assert_eq!(results.len(), 1);
        assert_eq!(raw_rows, 4);
    }

    #[test]
    fn loose_answers_read_as_before() {
        // Snake-case members, numbers as strings, string flags, an empty array
        // as a flag, a repeated member (last wins), a null and unknown members.
        let body = r#"{
            "auth_key": "ak", "pass_key": 77,
            "movies": [
                7,
                {"title": "Ignored", "torrents": {"not": "an array"}},
                {
                    "group_id": 12.0, "imdb_id": 816692, "category_id": "1",
                    "title": "  Spaced Title  ", "year": "2014", "Extra": {"deep": [[1]]},
                    "torrents": [
                        "not an object",
                        {
                            "id": "506670", "id": "506671",
                            "release_name": " Some.Release.2014-GRP ",
                            "size": 1.5e3, "seeders": "-4", "leechers": null,
                            "snatched": "12", "golden_popcorn": "yes",
                            "checked": 1, "scene": [], "freeleech_type": "Half Leech",
                            "upload_time": "2017-01-22 02:27:47",
                            "info_hash": "ABCDEFABCDEFABCDEFABCDEFABCDEFABCDEFABCD",
                            "quality": 5, "Codec": "", "codec": "x265"
                        },
                        {"Id": 0, "ReleaseName": "Zero.Id"},
                        {"Id": 9, "ReleaseName": "   "}
                    ]
                }
            ]
        }"#;
        let (results, raw_rows) = parse_response_rows(&config(), body).expect("parses");
        assert_eq!(raw_rows, 4);
        assert_eq!(results.len(), 1);
        let row = &results[0];
        assert_eq!(row.title, "Some.Release.2014-GRP");
        assert_eq!(
            row.guid.as_deref(),
            Some("https://passthepopcorn.me/torrents.php?id=12&torrentid=506671")
        );
        assert_eq!(
            row.download_url.as_deref(),
            Some(
                "https://passthepopcorn.me/torrents.php?action=download&id=506671&authkey=ak&torrent_pass=77"
            )
        );
        assert_eq!(row.size_bytes, Some(1500));
        assert_eq!(row.seeders, Some(0));
        assert_eq!(row.leechers, None);
        assert_eq!(row.peers, Some(0));
        assert_eq!(row.grabs, Some(12));
        assert_eq!(row.download_volume_factor, Some(0.5));
        assert_eq!(row.upload_volume_factor, Some(1.0));
        assert_eq!(row.codec.as_deref(), Some("x265"));
        assert_eq!(row.published_at.as_deref(), Some("2017-01-22T02:27:47Z"));
        assert_eq!(
            row.info_hash_v1.as_deref(),
            Some("abcdefabcdefabcdefabcdefabcdefabcdefabcd")
        );
        assert_eq!(
            row.external_ids.get("imdb_id").map(String::as_str),
            Some("tt0816692")
        );
        assert_eq!(row.provider_categories, ["1", "2000"]);
        assert_eq!(row.origin, None);
        let extra = &row.provider_extra;
        assert_eq!(extra.get("quality"), Some(&json!("5")));
        assert_eq!(extra.get("movie_title"), Some(&json!("Spaced Title")));
        assert_eq!(extra.get("movie_year"), Some(&json!(2014)));
        assert_eq!(extra.get("group_id"), Some(&json!(12)));
        assert_eq!(extra.get("golden_popcorn"), Some(&json!(true)));
        assert_eq!(extra.get("checked"), Some(&json!(true)));
        assert_eq!(extra.get("scene"), Some(&json!(false)));
        assert_eq!(
            extra.get("tags"),
            Some(&json!(["golden", "approved", "halfleech"]))
        );

        // A Pascal-case member wins over its snake-case spelling, even when
        // its value is unusable.
        let (results, raw_rows) = parse_response_rows(
            &config(),
            r#"{"Movies": {"x": 1}, "movies": [{"Torrents": [{"Id": 1, "ReleaseName": "A"}]}]}"#,
        )
        .expect("parses");
        assert_eq!((results.len(), raw_rows), (0, 0));

        // Error answers, in the order they are checked.
        let err = parse_response(
            &config(),
            r#"{"result":"error","error":"Too many requests. Try again in 3 minutes."}"#,
        )
        .unwrap_err();
        assert_eq!(error_code(&err), PluginErrorCode::RateLimited);
        assert_eq!(plugin_error(&err).retry_after_seconds, Some(180));
        let err = parse_response(&config(), r#"{"Result":"Error"}"#).unwrap_err();
        assert_eq!(
            plugin_error(&err).debug_message.as_deref(),
            Some("PassThePopcorn API error: PassThePopcorn API returned Result=ERROR")
        );
        let err = parse_response(&config(), r#"{"Movies":"none","message":42}"#).unwrap_err();
        assert_eq!(
            plugin_error(&err).debug_message.as_deref(),
            Some("PassThePopcorn API error: 42")
        );

        // Roots that are not objects, and bodies that are not JSON.
        for body in ["[]", "\"x\"", "12", "null"] {
            let err = parse_response(&config(), body).unwrap_err();
            assert!(
                matches!(
                    plugin_error(&err).details,
                    Some(PluginErrorDetails::IndexerSearch(
                        IndexerSearchPluginError::InvalidResponse {
                            kind: IndexerSearchInvalidResponseKind::InvalidRoot
                        }
                    ))
                ),
                "{body}"
            );
        }
        for body in ["", "{", "{\"Movies\":[}", "<html>"] {
            let err = parse_response(&config(), body).unwrap_err();
            assert!(
                matches!(
                    plugin_error(&err).details,
                    Some(PluginErrorDetails::IndexerSearch(
                        IndexerSearchPluginError::InvalidResponse {
                            kind: IndexerSearchInvalidResponseKind::MalformedBody
                        }
                    ))
                ),
                "{body}"
            );
        }
    }

    fn search_error(body: &str, limit: usize) -> (Error, usize) {
        canned_host::setup(
            &[("api_user", "alice"), ("api_key", "secret123")],
            vec![canned_host::CannedReply {
                status: 200,
                headers: Vec::new(),
                body: body.as_bytes().to_vec(),
            }],
        );
        let mut rows = RowSink::collecting();
        let request = SearchRequest { limit, ..request() };
        let error = canned_host::run(search(request, &mut rows)).unwrap_err();
        (error, rows.into_collected().len())
    }

    fn is_malformed(error: &Error) -> bool {
        matches!(
            details(error),
            IndexerSearchPluginError::InvalidResponse {
                kind: IndexerSearchInvalidResponseKind::MalformedBody
            }
        )
    }

    #[test]
    fn a_page_cut_inside_a_torrent_fails_with_its_place() {
        let (error, pushed) = search_error(
            r#"{"Movies":[{"GroupId":"1","Torrents":[{"Id":1,"ReleaseName":"One"},{"Id":2,"Rel"#,
            0,
        );
        assert!(is_malformed(&error));
        assert_eq!(
            plugin_error(&error).debug_message.as_deref(),
            Some(
                "PassThePopcorn JSON parse failed: JSON input ended early at line 1 column 79: EOF while parsing"
            )
        );
        assert_eq!(pushed, 0);
    }

    #[test]
    fn a_later_page_that_fails_gives_the_partial_answer_none_of_its_rows() {
        let m = marker(None, published_at_for(1));
        let (outcome, pages) = run_catch_up(&m, |page| {
            let mut body = feed_page(page);
            if page > 0 {
                body.truncate(1_000);
            }
            Ok(body)
        });
        assert_eq!(pages, vec![0, 1]);
        let (response, reason) = partial_results(&outcome.expect_err("incomplete"));
        assert_eq!(reason, IndexerSearchIncompleteReason::UpstreamFailure);
        assert_eq!(response.results.len(), MAX_PAGE_SIZE);
    }
}
