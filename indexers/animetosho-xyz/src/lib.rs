use std::collections::{HashMap, HashSet};

use newznab_common::{
    Capabilities, ConfigFieldDef, ConfigFieldRole, ConfigFieldType, IndexerCategoryModel,
    IndexerCategoryValueKind, IndexerDescriptor, IndexerFeedMode, IndexerLimitCapabilities,
    IndexerProtocol, IndexerResponseFeatures, IndexerSearchInput, IndexerSourceKind,
    IndexerTorrentCapabilities, MetadataExtractor, NewznabConfig, NewznabHttpBehavior,
    PluginActionRequest, PluginActionResponse, PluginDescriptor, ProviderDescriptor, SDK_VERSION,
    SearchRequest, SearchResponse, SearchResult, SearchRows, current_sdk_constraint,
    execute_full_search_rows, extract_base_metadata, polite_http_get,
};
use scryer_plugin_pdk::component::RowSink;
use scryer_plugin_pdk::json::lazy::{Document, Elements};
use scryer_plugin_pdk::json::loose::Loose;
use scryer_plugin_pdk::json::shape::ObjectOr;
use scryer_plugin_pdk::*;
use scryer_plugin_sdk::{ConfigFieldOption, ConfigFieldValueSource};

const PROVIDER_ID: &str = "animetosho-xyz";
const DEFAULT_BASE_URL: &str = "https://feed.animetosho.net";
const DEFAULT_USER_AGENT: &str = concat!(env!("CARGO_PKG_NAME"), " v", env!("CARGO_PKG_VERSION"));
const PAGE_SIZE: usize = 200;
const NATIVE_PAGE_SIZE: usize = 75;
const MAX_PAGES: usize = 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DownloadMode {
    Nzb,
    Torrent,
}

impl DownloadMode {
    fn from_config() -> Result<Self, Error> {
        match config_string("download_mode")?
            .unwrap_or_else(|| "nzb".to_string())
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "nzb" | "usenet" => Ok(Self::Nzb),
            "torrent" | "torznab" => Ok(Self::Torrent),
            other => plugin_error(
                PluginErrorCode::InvalidConfig,
                "the download_mode setting must be nzb or torrent",
            )
            .debug(format!("download_mode was '{other}'"))
            .err(),
        }
    }

    fn api_path(self) -> &'static str {
        match self {
            Self::Nzb => "/api/newznab",
            Self::Torrent => "/api/torznab",
        }
    }

    fn source_kind(self) -> IndexerSourceKind {
        match self {
            Self::Nzb => IndexerSourceKind::Usenet,
            Self::Torrent => IndexerSourceKind::Torrent,
        }
    }

    fn protocol(self) -> IndexerProtocol {
        match self {
            Self::Nzb => IndexerProtocol::Usenet,
            Self::Torrent => IndexerProtocol::Torrent,
        }
    }

    fn extractor(self) -> MetadataExtractor {
        match self {
            Self::Nzb => extract_base_metadata,
            Self::Torrent => torrent_metadata_extractor,
        }
    }
}

fn build_descriptor() -> PluginDescriptor {
    PluginDescriptor {
        id: PROVIDER_ID.to_string(),
        name: "AnimeTosho.net Indexer".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        sdk_version: SDK_VERSION.to_string(),
        sdk_constraint: current_sdk_constraint(),
        socket_permissions: vec![],
        settings: Vec::new(),
        provider: ProviderDescriptor::Indexer(IndexerDescriptor {
            provider_type: PROVIDER_ID.to_string(),
            provider_aliases: vec![],
            provider_profiles: vec![],
            search_semantics_version: Some(2),
            strategy_plan: Some(scryer_plugin_sdk::IndexerStrategyPlanCapability {
                version: 1,
                max_parallel_strategies: 4,
            }),
            source_kind: IndexerSourceKind::Generic,
            capabilities: Capabilities {
                raw_nab_search: false,
                resolve_network_endpoints: false,
                http: None,
                dynamic_config_fields: None,
                supported_ids: HashMap::from([("anime".to_string(), vec!["anidb_id".to_string()])]),
                deduplicates_aliases: false,
                season_param: Some("season".into()),
                episode_param: Some("ep".into()),
                query_param: Some("q".into()),
                supported_query_facets: vec!["anime".to_string()],
                search: true,
                imdb_search: false,
                tvdb_search: false,
                anidb_search: true,
                rss: true,
                protocols: vec![IndexerProtocol::Usenet, IndexerProtocol::Torrent],
                feed_modes: vec![
                    IndexerFeedMode::Recent,
                    IndexerFeedMode::Rss,
                    IndexerFeedMode::AutomaticSearch,
                    IndexerFeedMode::InteractiveSearch,
                ],
                search_inputs: vec![
                    IndexerSearchInput::TitleQuery,
                    IndexerSearchInput::IdQuery,
                    IndexerSearchInput::AggregateIdQuery,
                    IndexerSearchInput::Season,
                    IndexerSearchInput::Episode,
                    IndexerSearchInput::AbsoluteEpisode,
                    IndexerSearchInput::Category,
                    IndexerSearchInput::Limit,
                ],
                supported_external_ids: vec![
                    "tvdb_id".to_string(),
                    "tmdb_id".to_string(),
                    "anidb_id".to_string(),
                ],
                category_model: Some(IndexerCategoryModel {
                    value_kinds: vec![IndexerCategoryValueKind::Numeric],
                    separate_anime_categories: true,
                    provider_category_metadata: true,
                    ..IndexerCategoryModel::default()
                }),
                limits: Some(IndexerLimitCapabilities {
                    page_size: Some(PAGE_SIZE as u32),
                    max_page_size: Some(PAGE_SIZE as u32),
                    max_pages: Some(MAX_PAGES as u32),
                    rate_limit_hint_seconds: Some(2),
                    api_quota_supported: true,
                    grab_quota_supported: false,
                    paged_search: false,
                }),
                torrent: Some(IndexerTorrentCapabilities {
                    reports_seeders: true,
                    reports_peers: true,
                    reports_leechers: true,
                    reports_info_hash: true,
                    reports_magnet_uri: true,
                    reports_volume_factors: true,
                    supports_private_tracker_flags: false,
                    supports_seed_requirements: false,
                }),
                response_features: Some(IndexerResponseFeatures {
                    languages: true,
                    grabs: true,
                    comments: true,
                    info_url: true,
                    guid: true,
                    raw_provider_metadata: true,
                    ..IndexerResponseFeatures::default()
                }),
                ..Capabilities::default()
            },
            scoring_policies: vec![],
            config_fields: config_fields(),
            // Saved .xyz URLs are migrated before HTTP; the host must also
            // authorize the destination independently of the saved base URL.
            allowed_hosts: vec!["animetosho.net".into(), "*.animetosho.net".into()],
            rate_limit_seconds: Some(2),
        }),
    }
}

async fn search(mut req: SearchRequest, rows: &mut RowSink) -> FnResult<SearchResponse> {
    let mode = DownloadMode::from_config()?;
    let config = animetosho_config(mode)?;
    if req.ids.contains_key("anidb_id") {
        return execute_anidb_search(&config, &req, mode, rows).await;
    }
    normalize_request(&mut req);
    let rows = SearchRows::mapped(rows, |row| Some(annotated(row, mode)));
    execute_full_search_rows(&config, &req, mode.extractor(), rows).await
}

async fn action(request: PluginActionRequest) -> FnResult<PluginActionResponse> {
    if request.action.trim() == "newznabCategories" {
        let config = animetosho_config(DownloadMode::from_config()?)?;
        return Ok(PluginActionResponse {
            payload: newznab_common::newznab_categories_with_config(&config).await,
        });
    }
    newznab_common::execute_provider_action(request).await
}

fn config_fields() -> Vec<ConfigFieldDef> {
    vec![
        ConfigFieldDef {
            key: "base_url".to_string(),
            label: "Base URL".to_string(),
            field_type: ConfigFieldType::String,
            required: true,
            default_value: Some(DEFAULT_BASE_URL.to_string()),
            value_source: ConfigFieldValueSource::User,
            role: Some(ConfigFieldRole::ConnectionUrl),
            host_binding: None,
            options: vec![],
            help_text: Some("AnimeTosho.net feed API base URL".to_string()),
            ..Default::default()
        },
        ConfigFieldDef {
            key: "api_key".to_string(),
            label: "API Key".to_string(),
            field_type: ConfigFieldType::Password,
            required: false,
            default_value: None,
            value_source: ConfigFieldValueSource::User,
            role: None,
            host_binding: None,
            options: vec![],
            help_text: Some("Leave empty for AnimeTosho.net".to_string()),
            ..Default::default()
        },
        ConfigFieldDef {
            key: "download_mode".to_string(),
            label: "Download Mode".to_string(),
            field_type: ConfigFieldType::Select,
            required: false,
            default_value: Some("nzb".to_string()),
            value_source: ConfigFieldValueSource::User,
            role: None,
            host_binding: None,
            options: vec![
                ConfigFieldOption {
                    value: "nzb".to_string(),
                    label: "NZB".to_string(),
                    config_overrides: Default::default(),
                },
                ConfigFieldOption {
                    value: "torrent".to_string(),
                    label: "Torrent".to_string(),
                    config_overrides: Default::default(),
                },
            ],
            help_text: Some("Use NZB/Newznab results or torrent/Torznab results".to_string()),
            ..Default::default()
        },
        ConfigFieldDef {
            key: "additional_params".to_string(),
            label: "Additional Parameters".to_string(),
            field_type: ConfigFieldType::String,
            required: false,
            default_value: None,
            value_source: ConfigFieldValueSource::User,
            role: None,
            host_binding: None,
            options: vec![],
            help_text: Some("Extra query parameters appended to every request".to_string()),
            ..Default::default()
        },
    ]
}

fn animetosho_config(mode: DownloadMode) -> Result<NewznabConfig, Error> {
    animetosho_config_from(mode, config_string)
}

fn animetosho_config_from(
    mode: DownloadMode,
    mut read: impl FnMut(&str) -> Result<Option<String>, Error>,
) -> Result<NewznabConfig, Error> {
    let base_url = read("base_url")?.unwrap_or_else(|| DEFAULT_BASE_URL.to_string());
    let base_url = if base_url.trim().is_empty() {
        DEFAULT_BASE_URL.to_string()
    } else {
        migrate_animetosho_url(&base_url)
    };
    let api_key = read("api_key")?.unwrap_or_default().trim().to_string();
    Ok(NewznabConfig {
        base_url,
        api_key,
        api_path: mode.api_path().to_string(),
        additional_params: read("additional_params")?.unwrap_or_default(),
        page_size: PAGE_SIZE,
        http_behavior: NewznabHttpBehavior {
            plugin_id: PROVIDER_ID.to_string(),
            user_agent: DEFAULT_USER_AGENT.to_string(),
            max_search_pages: MAX_PAGES,
            ..NewznabHttpBehavior::default()
        },
    })
}

fn normalize_request(req: &mut SearchRequest) {
    req.ids.clear();
    req.facet = Some("anime".to_string());
    req.category = Some("anime".to_string());
    req.season = None;
    req.episode = None;
    req.absolute_episode = None;
}

async fn execute_anidb_search(
    config: &NewznabConfig,
    req: &SearchRequest,
    mode: DownloadMode,
    rows: &mut RowSink,
) -> Result<SearchResponse, Error> {
    let anidb_id = anidb_id(req)?;
    let query = native_episode_query(req);
    let max_results = if req.limit == 0 {
        NATIVE_PAGE_SIZE * MAX_PAGES
    } else {
        req.limit.min(NATIVE_PAGE_SIZE * MAX_PAGES)
    };
    let mut seen = HashSet::new();

    for page in 1..=MAX_PAGES {
        let url = native_search_url(config, anidb_id, query.as_deref(), page);
        let (status, body) =
            polite_http_get(&url, "application/json", &config.http_behavior).await?;
        if status == 404 {
            return plugin_error(
                codes::ENDPOINT_NOT_FOUND,
                "the AnimeTosho search endpoint was not found",
            )
            .debug(format!("HTTP {status}"))
            .err();
        }
        check_http_status(status, None)?;
        let page_len = push_native_page(&body, mode, max_results, &mut seen, rows).await?;

        if rows.pushed() >= max_results || page_len < NATIVE_PAGE_SIZE {
            break;
        }
    }

    Ok(SearchResponse::default())
}

fn anidb_id(req: &SearchRequest) -> Result<u64, Error> {
    req.ids
        .get("anidb_id")
        .ok_or_else(|| {
            plugin_error(
                PluginErrorCode::Permanent,
                "an AniDB search needs an anidb_id",
            )
            .into_error()
        })?
        .trim()
        .parse::<u64>()
        .ok()
        .filter(|value| *value > 0)
        .ok_or_else(|| {
            plugin_error(
                PluginErrorCode::Permanent,
                "the anidb_id must be a positive integer",
            )
            .into_error()
        })
}

fn native_episode_query(req: &SearchRequest) -> Option<String> {
    if let Some(absolute_episode) = req.absolute_episode {
        Some(absolute_episode.to_string())
    } else if let (Some(season), Some(episode)) = (req.season, req.episode) {
        Some(format!("S{season:02}E{episode:02}"))
    } else if let Some(episode) = req.episode {
        Some(format!("E{episode:02}"))
    } else if let Some(season) = req.season {
        Some(format!("S{season:02}"))
    } else {
        let query = req.query.trim();
        (!query.is_empty()).then(|| query.to_string())
    }
}

fn native_search_url(
    config: &NewznabConfig,
    anidb_id: u64,
    query: Option<&str>,
    page: usize,
) -> String {
    let mut params = config
        .additional_params
        .trim()
        .trim_start_matches(['?', '&'])
        .split('&')
        .filter(|param| !param.trim().is_empty())
        .filter(|param| {
            let key = param.split_once('=').map_or(*param, |(key, _)| key).trim();
            !matches!(
                key.to_ascii_lowercase().as_str(),
                "apikey" | "api_key" | "t" | "aid" | "aids" | "q" | "season" | "ep" | "page"
            )
        })
        .map(ToString::to_string)
        .collect::<Vec<_>>();
    if !config.api_key.trim().is_empty() {
        params.push(format!("apikey={}", url_encode(&config.api_key)));
    }
    params.push(format!("aid={anidb_id}"));
    if let Some(query) = query {
        params.push(format!("q={}", url_encode(query)));
    }
    params.push(format!("page={page}"));
    format!(
        "{}/json?{}",
        config.base_url.trim_end_matches('/'),
        params.join("&")
    )
}

/// Pushes the rows of one page of the JSON feed until `max_results` have gone
/// out, and gives the number of entries on it. One entry is decoded at a time,
/// so nothing but the body and that entry is in memory. Entries that are not
/// objects count toward the page but are skipped, and an entry past the limit
/// still has to be one that reads.
async fn push_native_page(
    body: &str,
    mode: DownloadMode,
    max_results: usize,
    seen: &mut HashSet<String>,
    rows: &mut RowSink,
) -> Result<usize, Error> {
    const UNREADABLE: &str = "AnimeTosho returned a response that could not be read";
    type Page<'a> = Elements<'a, ObjectOr<NativeItem<'a>>>;

    let body = Document::from_text(body);
    let page: Page<'_> = body
        .read()
        .or_plugin_error(codes::INVALID_RESPONSE, UNREADABLE)?;
    let mut page_len = 0;
    for entry in page.iter() {
        let entry = entry
            .map_err(|_| body.refusal::<Page<'_>>())
            .or_plugin_error(codes::INVALID_RESPONSE, UNREADABLE)?;
        page_len += 1;
        if rows.pushed() >= max_results {
            continue;
        }
        let Some(result) = entry
            .into_object()
            .and_then(|item| native_search_result(&item, mode))
        else {
            continue;
        };
        let Some(download_url) = result.download_url.as_deref() else {
            continue;
        };
        if seen.insert(download_url.to_ascii_lowercase()) {
            rows.push(annotated(result, mode)).await?;
        }
    }
    Ok(page_len)
}

scryer_plugin_pdk::json::loose_object! {
    /// One entry of the JSON feed, holding the members the plugin reads.
    struct NativeItem<'a> {
        title: Loose<'a> = "title",
        link: Loose<'a> = "link",
        nzb_url: Loose<'a> = "nzb_url",
        torrent_url: Loose<'a> = "torrent_url",
        timestamp: Loose<'a> = "timestamp",
        total_size: Loose<'a> = "total_size",
        torrent_downloaded_count: Loose<'a> = "torrent_downloaded_count",
        anidb_aid: Loose<'a> = "anidb_aid",
        anidb_eid: Loose<'a> = "anidb_eid",
        num_files: Loose<'a> = "num_files",
        info_hash: Loose<'a> = "info_hash",
        info_hash_v2: Loose<'a> = "info_hash_v2",
        magnet_uri: Loose<'a> = "magnet_uri",
        seeders: Loose<'a> = "seeders",
        leechers: Loose<'a> = "leechers",
    }
}

fn native_search_result(item: &NativeItem<'_>, mode: DownloadMode) -> Option<SearchResult> {
    let title = item.title.as_ref()?.as_str()?.trim();
    if title.is_empty() {
        return None;
    }
    let download_url = match mode {
        DownloadMode::Nzb => &item.nzb_url,
        DownloadMode::Torrent => &item.torrent_url,
    }
    .as_ref()?
    .as_str()?
    .trim();
    if download_url.is_empty() {
        return None;
    }

    let seeders = json_i64(&item.seeders);
    let leechers = json_i64(&item.leechers);
    let mut provider_extra = HashMap::new();
    for (key, member) in [
        ("anidb_aid", &item.anidb_aid),
        ("anidb_eid", &item.anidb_eid),
        ("num_files", &item.num_files),
    ] {
        if let Some(value) = member
            .as_ref()
            .and_then(Loose::as_number)
            .and_then(serde_json::Number::as_i64)
        {
            provider_extra.insert(key.to_string(), serde_json::Value::from(value));
        }
    }
    let external_ids = json_i64(&item.anidb_aid)
        .map(|id| HashMap::from([("anidb_id".to_string(), id.to_string())]))
        .unwrap_or_default();
    let info_hash_v1 = matches!(mode, DownloadMode::Torrent)
        .then(|| item.info_hash.as_ref().and_then(Loose::as_str))
        .flatten()
        .map(normalize_info_hash)
        .filter(|hash| hash.len() == 40);
    let info_hash_v2 = matches!(mode, DownloadMode::Torrent)
        .then(|| item.info_hash_v2.as_ref().and_then(Loose::as_str))
        .flatten()
        .map(normalize_info_hash)
        .filter(|hash| hash.len() == 64);
    let link = json_string(&item.link);

    Some(SearchResult {
        title: title.to_string(),
        link: link.clone(),
        download_url: Some(download_url.to_string()),
        size_bytes: json_i64(&item.total_size),
        published_at: json_i64(&item.timestamp).and_then(format_timestamp),
        grabs: json_i64(&item.torrent_downloaded_count),
        provider_extra,
        external_ids,
        magnet_url: matches!(mode, DownloadMode::Torrent)
            .then(|| json_string(&item.magnet_uri))
            .flatten(),
        info_hash_v1,
        info_hash_v2,
        info_url: link,
        seeders: matches!(mode, DownloadMode::Torrent)
            .then_some(seeders)
            .flatten(),
        leechers: matches!(mode, DownloadMode::Torrent)
            .then_some(leechers)
            .flatten(),
        peers: matches!(mode, DownloadMode::Torrent)
            .then(|| {
                seeders
                    .zip(leechers)
                    .map(|(seeders, leechers)| seeders + leechers)
            })
            .flatten(),
        ..SearchResult::default()
    })
}

fn json_i64(member: &Option<Loose<'_>>) -> Option<i64> {
    member.as_ref().and_then(|value| {
        value
            .as_number()
            .and_then(serde_json::Number::as_i64)
            .or_else(|| value.as_str()?.trim().parse().ok())
    })
}

fn json_string(member: &Option<Loose<'_>>) -> Option<String> {
    member
        .as_ref()
        .and_then(Loose::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
}

fn url_encode(input: &str) -> String {
    let mut output = String::with_capacity(input.len() * 2);
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                output.push(byte as char)
            }
            b' ' => output.push_str("%20"),
            _ => {
                output.push('%');
                output.push_str(&format!("{byte:02X}"));
            }
        }
    }
    output
}

/// A Unix timestamp as an RFC 3339 UTC date and time.
///
/// `None` outside 1970 to 9999: the feed supplies the number, no release has
/// such a date, and a year past four digits is not RFC 3339. The work is the
/// same for every value.
fn format_timestamp(timestamp: i64) -> Option<String> {
    /// 9999-12-31T23:59:59Z.
    const LAST_TIMESTAMP: i64 = 253_402_300_799;
    const SECONDS_PER_DAY: i64 = 86_400;
    /// Days in a 400-year cycle of the Gregorian calendar.
    const DAYS_PER_ERA: i64 = 146_097;
    /// Days from 0000-03-01 to 1970-01-01.
    const EPOCH_DAYS: i64 = 719_468;

    if !(0..=LAST_TIMESTAMP).contains(&timestamp) {
        return None;
    }

    let second_of_day = timestamp % SECONDS_PER_DAY;
    let (hour, minute, second) = (
        second_of_day / 3_600,
        second_of_day / 60 % 60,
        second_of_day % 60,
    );

    // Years are counted from 1 March, which puts the leap day last.
    let days = timestamp / SECONDS_PER_DAY + EPOCH_DAYS;
    let era = days / DAYS_PER_ERA;
    let day_of_era = days % DAYS_PER_ERA;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let months_from_march = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * months_from_march + 2) / 5 + 1;
    let month = if months_from_march < 10 {
        months_from_march + 3
    } else {
        months_from_march - 9
    };
    let year = era * 400 + year_of_era + i64::from(month <= 2);

    Some(format!(
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z"
    ))
}

fn annotated(mut result: SearchResult, mode: DownloadMode) -> SearchResult {
    for url in [&mut result.download_url, &mut result.info_url]
        .into_iter()
        .flatten()
    {
        *url = migrate_animetosho_url(url);
    }
    result.source_kind = Some(mode.source_kind());
    result.protocol = Some(mode.protocol());
    result.provider_extra.insert(
        "download_mode".to_string(),
        serde_json::Value::from(match mode {
            DownloadMode::Nzb => "nzb",
            DownloadMode::Torrent => "torrent",
        }),
    );
    result
}

fn config_string(key: &str) -> Result<Option<String>, Error> {
    Ok(config::get(key)
        .map_err(|error| {
            plugin_error(
                PluginErrorCode::InvalidConfig,
                format!("the {key} setting could not be read"),
            )
            .debug(error)
            .into_error()
        })?
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty()))
}

fn torrent_metadata_extractor(
    pairs: &[(String, String)],
) -> (Vec<String>, Option<i64>, HashMap<String, serde_json::Value>) {
    let mut grabs = None;
    let mut seeders = None;
    let mut leechers = None;
    let mut peers = None;
    let mut downloads = None;
    let mut download_volume_factor = None;
    let mut upload_volume_factor = None;
    let mut info_hash = None;
    let mut magnet_uri = None;
    let mut languages = Vec::new();

    for (name, value) in pairs {
        let normalized = normalize_key(name);
        let trimmed = value.trim();
        match normalized.as_str() {
            "language" => languages.extend(split_multi_value(trimmed)),
            "grabs" => grabs = parse_i64(trimmed),
            "seeders" => seeders = parse_i64(trimmed),
            "leechers" => leechers = parse_i64(trimmed),
            "peers" => peers = parse_i64(trimmed),
            "downloads" => downloads = parse_i64(trimmed),
            "downloadvolumefactor" => download_volume_factor = parse_f64(trimmed),
            "uploadvolumefactor" => upload_volume_factor = parse_f64(trimmed),
            "infohash" => {
                let value = normalize_info_hash(trimmed);
                if !value.is_empty() {
                    info_hash = Some(value);
                }
            }
            "magneturl" if !trimmed.is_empty() => magnet_uri = Some(trimmed.to_string()),
            _ => {}
        }
    }

    let mut extra = HashMap::new();
    if let Some(value) = seeders {
        extra.insert("seeders".to_string(), serde_json::Value::from(value));
    }
    if let Some(value) = leechers {
        extra.insert("leechers".to_string(), serde_json::Value::from(value));
    }
    let derived_peers = peers.or_else(|| {
        seeders
            .zip(leechers)
            .map(|(seeders, leechers)| seeders + leechers)
    });
    if let Some(value) = derived_peers {
        extra.insert("peers".to_string(), serde_json::Value::from(value));
    }
    if let Some(value) = downloads {
        extra.insert("downloads".to_string(), serde_json::Value::from(value));
    }
    if let Some(value) = download_volume_factor {
        extra.insert(
            "downloadvolumefactor".to_string(),
            serde_json::Value::from(value),
        );
        if (value - 0.0).abs() < f64::EPSILON {
            extra.insert("freeleech".to_string(), serde_json::Value::from(true));
        }
    }
    if let Some(value) = upload_volume_factor {
        extra.insert(
            "uploadvolumefactor".to_string(),
            serde_json::Value::from(value),
        );
    }
    if let Some(ref value) = info_hash {
        extra.insert(
            "info_hash".to_string(),
            serde_json::Value::from(value.as_str()),
        );
    }
    if let Some(value) = magnet_uri {
        extra.insert("magnet_uri".to_string(), serde_json::Value::from(value));
    }

    (dedupe(languages), grabs, extra)
}

fn normalize_key(value: &str) -> String {
    value
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .collect::<String>()
        .to_ascii_lowercase()
}

fn split_multi_value(value: &str) -> Vec<String> {
    value
        .split(['/', '|', ','])
        .flat_map(|part| part.split(" - "))
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(ToString::to_string)
        .collect()
}

fn parse_i64(value: &str) -> Option<i64> {
    value.replace(',', "").parse::<i64>().ok()
}

fn parse_f64(value: &str) -> Option<f64> {
    value.replace(',', "").parse::<f64>().ok()
}

fn normalize_info_hash(value: &str) -> String {
    value
        .trim()
        .chars()
        .filter(|ch| ch.is_ascii_hexdigit())
        .collect::<String>()
        .to_ascii_lowercase()
}

fn dedupe(values: Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    for value in values {
        if out
            .iter()
            .all(|existing: &String| !existing.eq_ignore_ascii_case(&value))
        {
            out.push(value);
        }
    }
    out
}

scryer_plugin_pdk::scryer_indexer_v1_3_component_main!(
    descriptor = build_descriptor,
    search_rows = search,
    action = action,
);

#[cfg(test)]
mod tests {
    use super::*;

    fn pairs(items: &[(&str, &str)]) -> Vec<(String, String)> {
        items
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect()
    }

    #[test]
    fn descriptor_allows_empty_api_key_and_supports_both_protocols() {
        let descriptor = build_descriptor();
        let ProviderDescriptor::Indexer(indexer) = descriptor.provider else {
            panic!("expected indexer descriptor");
        };

        let api_key = indexer
            .config_fields
            .iter()
            .find(|field| field.key == "api_key")
            .expect("api_key field");
        assert!(!api_key.required);
        assert_eq!(
            indexer.capabilities.protocols,
            vec![IndexerProtocol::Usenet, IndexerProtocol::Torrent]
        );
        assert_eq!(
            indexer.capabilities.supported_ids.get("anime"),
            Some(&vec!["anidb_id".to_string()])
        );
        assert_eq!(indexer.capabilities.season_param.as_deref(), Some("season"));
        assert_eq!(indexer.capabilities.episode_param.as_deref(), Some("ep"));
        assert!(indexer.capabilities.anidb_search);
        assert!(
            indexer
                .capabilities
                .search_inputs
                .contains(&IndexerSearchInput::AbsoluteEpisode)
        );
        assert_eq!(
            indexer
                .capabilities
                .limits
                .as_ref()
                .and_then(|limits| limits.page_size),
            Some(PAGE_SIZE as u32)
        );
    }

    #[test]
    fn torrent_metadata_extracts_peer_fields() {
        let (_, _, extra) = torrent_metadata_extractor(&pairs(&[
            ("seeders", "3"),
            ("leechers", "28"),
            ("peers", "31"),
            ("infohash", "7E189F4382634CC21D2A31E5106C8CB6894A2C83"),
            ("magneturl", "magnet:?xt=urn:btih:abc"),
            ("downloadvolumefactor", "0"),
        ]));

        assert_eq!(extra.get("seeders"), Some(&serde_json::Value::from(3)));
        assert_eq!(extra.get("leechers"), Some(&serde_json::Value::from(28)));
        assert_eq!(extra.get("peers"), Some(&serde_json::Value::from(31)));
        assert_eq!(
            extra.get("info_hash"),
            Some(&serde_json::Value::from(
                "7e189f4382634cc21d2a31e5106c8cb6894a2c83"
            ))
        );
        assert_eq!(extra.get("freeleech"), Some(&serde_json::Value::from(true)));
    }

    #[test]
    fn normalize_text_request_drops_id_search_shape() {
        let mut request = SearchRequest {
            query: "Example Animation S02E01".to_string(),
            ids: HashMap::from([("tvdb_id".to_string(), "424536".to_string())]),
            season: Some(2),
            episode: Some(1),
            categories: vec!["5070".to_string()],
            ..SearchRequest::default()
        };

        normalize_request(&mut request);

        assert!(request.ids.is_empty());
        assert_eq!(request.facet.as_deref(), Some("anime"));
        assert_eq!(request.category.as_deref(), Some("anime"));
        assert_eq!(request.season, None);
        assert_eq!(request.episode, None);
    }

    #[test]
    fn anidb_season_search_uses_native_id_and_structured_query() {
        let request = SearchRequest {
            query: "Synthetic Animation S02E03".to_string(),
            ids: HashMap::from([
                ("anidb_id".to_string(), "01535".to_string()),
                ("tvdb_id".to_string(), "424536".to_string()),
            ]),
            season: Some(2),
            episode: Some(3),
            ..SearchRequest::default()
        };
        let config = NewznabConfig {
            base_url: DEFAULT_BASE_URL.to_string(),
            api_key: "test-key".to_string(),
            api_path: "/api/newznab".to_string(),
            additional_params: "foo=bar&q=stale&aids=1&season=9&ep=9&t=tvsearch".to_string(),
            page_size: PAGE_SIZE,
            http_behavior: NewznabHttpBehavior::default(),
        };

        assert_eq!(anidb_id(&request).expect("valid AniDB ID"), 1535);
        assert_eq!(native_episode_query(&request).as_deref(), Some("S02E03"));
        let url = native_search_url(&config, 1535, Some("S02E03"), 1);

        assert_eq!(
            url,
            "https://feed.animetosho.net/json?foo=bar&apikey=test-key&aid=1535&q=S02E03&page=1"
        );
        assert!(!url.contains("Synthetic"));
    }

    #[test]
    fn anidb_absolute_search_uses_absolute_number() {
        let request = SearchRequest {
            query: "Synthetic Animation 21".to_string(),
            ids: HashMap::from([("anidb_id".to_string(), "1535".to_string())]),
            season: Some(2),
            episode: Some(3),
            absolute_episode: Some(21),
            ..SearchRequest::default()
        };
        let config = NewznabConfig {
            base_url: DEFAULT_BASE_URL.to_string(),
            api_key: "test-key".to_string(),
            api_path: "/api/torznab".to_string(),
            additional_params: String::new(),
            page_size: PAGE_SIZE,
            http_behavior: NewznabHttpBehavior::default(),
        };

        assert_eq!(native_episode_query(&request).as_deref(), Some("21"));
        assert_eq!(
            native_search_url(&config, 1535, Some("21"), 1),
            "https://feed.animetosho.net/json?apikey=test-key&aid=1535&q=21&page=1"
        );
    }

    #[test]
    fn configuration_accepts_missing_and_blank_api_keys() {
        for mode in [DownloadMode::Nzb, DownloadMode::Torrent] {
            for api_key in [None, Some(""), Some("   ")] {
                let config = animetosho_config_from(mode, |key| {
                    Ok(if key == "api_key" {
                        api_key.map(str::to_string)
                    } else {
                        None
                    })
                })
                .expect("AnimeTosho does not require an API key");
                assert_eq!(config.base_url, "https://feed.animetosho.net");
                assert!(config.api_key.is_empty());
                assert_eq!(config.api_path, mode.api_path());
                assert_eq!(
                    native_search_url(&config, 1535, Some("21"), 1),
                    "https://feed.animetosho.net/json?aid=1535&q=21&page=1"
                );
            }
        }
    }

    #[test]
    fn configuration_migrates_legacy_default_and_preserves_custom_urls() {
        for (configured, expected) in [
            ("https://feed.animetosho.xyz", "https://feed.animetosho.net"),
            (
                "https://feed.animetosho.xyz/",
                "https://feed.animetosho.net/",
            ),
            ("", "https://feed.animetosho.net"),
            ("https://feed.host.example", "https://feed.host.example"),
            (
                "https://feed.animetosho.xyz.host.example",
                "https://feed.animetosho.xyz.host.example",
            ),
        ] {
            let config = animetosho_config_from(DownloadMode::Nzb, |key| {
                Ok((key == "base_url").then(|| configured.to_string()))
            })
            .expect("valid configuration");
            assert_eq!(config.base_url, expected);
        }
    }

    #[test]
    fn invalid_anidb_id_is_rejected() {
        let request = SearchRequest {
            query: "Synthetic Animation S02E03".to_string(),
            ids: HashMap::from([("anidb_id".to_string(), "not-an-id".to_string())]),
            season: Some(2),
            episode: Some(3),
            ..SearchRequest::default()
        };
        let error = anidb_id(&request).expect_err("invalid AniDB IDs must not become searches");
        assert_eq!(error.to_string(), "the anidb_id must be a positive integer");
    }

    #[test]
    fn native_torrent_result_preserves_identity_and_peer_metadata() {
        let item = serde_json::json!({
            "title": "Synthetic Animation S02E03 1080p WEB-DL",
            "link": "https://host.example/view/42",
            "torrent_url": "https://host.example/download/42/torrent",
            "nzb_url": "https://host.example/nzb/42",
            "timestamp": 1_700_000_000_i64,
            "total_size": 1_234_567_i64,
            "torrent_downloaded_count": 9,
            "anidb_aid": 1535,
            "anidb_eid": 9001,
            "num_files": 1,
            "info_hash": "7E189F4382634CC21D2A31E5106C8CB6894A2C83",
            "magnet_uri": "magnet:?xt=urn:btih:7e189f4382634cc21d2a31e5106c8cb6894a2c83",
            "seeders": 3,
            "leechers": 28
        });

        let item = item.to_string();
        let item: NativeItem<'_> = scryer_plugin_pdk::json::from_str(&item).expect("item decodes");
        let result = native_search_result(&item, DownloadMode::Torrent)
            .expect("synthetic native result should map");

        assert_eq!(
            result.download_url.as_deref(),
            Some("https://host.example/download/42/torrent")
        );
        assert_eq!(
            result.external_ids.get("anidb_id").map(String::as_str),
            Some("1535")
        );
        assert_eq!(
            result.info_hash_v1.as_deref(),
            Some("7e189f4382634cc21d2a31e5106c8cb6894a2c83")
        );
        assert_eq!(result.seeders, Some(3));
        assert_eq!(result.leechers, Some(28));
        assert_eq!(result.peers, Some(31));
        assert_eq!(result.published_at.as_deref(), Some("2023-11-14T22:13:20Z"));
    }

    #[test]
    fn timestamps_format_as_utc_dates() {
        for (timestamp, expected) in [
            (0, "1970-01-01T00:00:00Z"),
            (86_399, "1970-01-01T23:59:59Z"),
            (86_400, "1970-01-02T00:00:00Z"),
            (31_535_999, "1970-12-31T23:59:59Z"),
            (31_536_000, "1971-01-01T00:00:00Z"),
            (68_169_600, "1972-02-29T00:00:00Z"),
            (68_256_000, "1972-03-01T00:00:00Z"),
            (951_782_400, "2000-02-29T00:00:00Z"),
            (951_868_800, "2000-03-01T00:00:00Z"),
            (978_307_199, "2000-12-31T23:59:59Z"),
            (978_307_200, "2001-01-01T00:00:00Z"),
            (1_700_000_000, "2023-11-14T22:13:20Z"),
            (1_709_251_199, "2024-02-29T23:59:59Z"),
            (1_735_689_599, "2024-12-31T23:59:59Z"),
            (1_735_689_600, "2025-01-01T00:00:00Z"),
            // 2100 is not a leap year.
            (4_107_542_399, "2100-02-28T23:59:59Z"),
            (4_107_542_400, "2100-03-01T00:00:00Z"),
            (253_402_300_799, "9999-12-31T23:59:59Z"),
        ] {
            assert_eq!(
                format_timestamp(timestamp).as_deref(),
                Some(expected),
                "{timestamp}"
            );
        }
    }

    #[test]
    fn a_timestamp_without_a_four_digit_year_gives_no_date() {
        for timestamp in [
            serde_json::json!(253_402_300_800_i64),
            serde_json::json!(i64::MAX),
            serde_json::json!(i64::MIN),
            serde_json::json!(-1),
            serde_json::json!(i64::MAX.to_string()),
            serde_json::json!(i64::MIN.to_string()),
            serde_json::json!("-86400"),
        ] {
            let item = serde_json::json!({
                "title": "Synthetic Show 01",
                "nzb_url": "https://host.example/nzb/1",
                "timestamp": timestamp,
            })
            .to_string();
            let item: NativeItem<'_> =
                scryer_plugin_pdk::json::from_str(&item).expect("item decodes");
            let result = native_search_result(&item, DownloadMode::Nzb)
                .expect("the release is kept without its date");
            assert_eq!(result.published_at, None, "{timestamp}");
        }
    }

    #[test]
    fn loose_feed_entries_read_as_before() {
        let body = r#"[
            7, "x", null, [1],
            {"title": " T1 ", "title": "Synthetic Show 01", "nzb_url": " https://host.example/nzb/1 ",
             "torrent_url": null, "seeders": "4", "leechers": 2.0, "total_size": " 99 ",
             "timestamp": 18446744073709551615, "anidb_aid": "15", "anidb_eid": 9, "num_files": 1.0,
             "link": "   ", "extra": {"deep": [[{}]]}},
            {"title": "", "nzb_url": "https://host.example/nzb/2"},
            {"title": 5, "nzb_url": "https://host.example/nzb/3"}
        ]"#;
        let (outcome, results) = native_page(body, DownloadMode::Nzb, 10);
        assert_eq!(outcome.expect("page parses"), 7);
        assert_eq!(results.len(), 1);
        let result = &results[0];
        assert_eq!(result.title, "Synthetic Show 01");
        assert_eq!(
            result.download_url.as_deref(),
            Some("https://host.example/nzb/1")
        );
        assert_eq!(result.size_bytes, Some(99));
        assert_eq!(result.published_at, None);
        assert_eq!(result.link, None);
        assert_eq!(result.seeders, None);
        assert_eq!(
            result.external_ids.get("anidb_id").map(String::as_str),
            Some("15")
        );
        let mut extra: Vec<(&str, String)> = result
            .provider_extra
            .iter()
            .map(|(key, value)| (key.as_str(), value.to_string()))
            .collect();
        extra.sort();
        assert_eq!(
            extra,
            [("anidb_eid", "9"), ("download_mode", "\"nzb\"")]
                .map(|(key, value)| (key, value.to_string()))
        );

        let torrent: NativeItem<'_> = scryer_plugin_pdk::json::from_str(
            r#"{"title":"T","torrent_url":"u","seeders":"4","leechers":2.0,"info_hash":"AB"}"#,
        )
        .unwrap();
        let result = native_search_result(&torrent, DownloadMode::Torrent).unwrap();
        assert_eq!(
            (result.seeders, result.leechers, result.peers),
            (Some(4), None, None)
        );
        assert_eq!(result.info_hash_v1, None);

        for body in [r#"{"title":"T"}"#, "", "[", "12"] {
            let (outcome, results) = native_page(body, DownloadMode::Nzb, 10);
            assert!(outcome.is_err(), "{body}");
            assert!(results.is_empty(), "{body}");
        }
    }

    /// The outcome of one page of the JSON feed and the rows it pushed.
    fn native_page(
        body: &str,
        mode: DownloadMode,
        max_results: usize,
    ) -> (Result<usize, Error>, Vec<SearchResult>) {
        let mut seen = HashSet::new();
        let mut rows = RowSink::collecting();
        let outcome = {
            let push = push_native_page(body, mode, max_results, &mut seen, &mut rows);
            let mut push = std::pin::pin!(push);
            match push
                .as_mut()
                .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
            {
                std::task::Poll::Ready(outcome) => outcome,
                std::task::Poll::Pending => panic!("the sink never suspends"),
            }
        };
        (outcome, rows.into_collected())
    }

    fn native_entry(number: usize) -> String {
        format!(r#"{{"title":"Show {number}","nzb_url":"https://host.example/nzb/{number}"}}"#)
    }

    #[test]
    fn a_native_page_is_pushed_once_each_in_order_up_to_the_limit() {
        let body = format!("[{}]", [1, 2, 1, 3, 4].map(native_entry).join(","));
        for (max_results, expected) in [
            (10, &["Show 1", "Show 2", "Show 3", "Show 4"][..]),
            (3, &["Show 1", "Show 2", "Show 3"]),
        ] {
            let (outcome, results) = native_page(&body, DownloadMode::Nzb, max_results);
            assert_eq!(outcome.expect("page parses"), 5);
            let titles: Vec<&str> = results.iter().map(|row| row.title.as_str()).collect();
            assert_eq!(titles, expected);
        }
    }

    #[test]
    fn a_native_page_cut_inside_an_entry_fails() {
        let whole = format!("[{}]", [1, 2].map(native_entry).join(","));
        let (outcome, results) = native_page(&whole[..whole.len() - 20], DownloadMode::Nzb, 1);
        let error = scryer_plugin_pdk::error::plugin_error_from(&outcome.unwrap_err());
        assert!(results.is_empty());
        assert_eq!(error.code, PluginErrorCode::from(codes::INVALID_RESPONSE));
        assert_eq!(
            error.public_message,
            "AnimeTosho returned a response that could not be read"
        );
        assert_eq!(
            error.debug_message.as_deref(),
            Some("JSON input ended early at line 1 column 97: EOF while parsing")
        );
    }
}

// Rewrite only the URL hostname, never credentials, paths, or lookalike domains.
fn migrate_animetosho_url(value: &str) -> String {
    let value = value.trim();
    let Some((scheme, rest)) = value.split_once("://") else {
        return value.to_string();
    };
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return value.to_string();
    }
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let host_start = authority.rfind('@').map_or(0, |index| index + 1);
    let host_end = authority[host_start..]
        .find(':')
        .map_or(authority.len(), |index| host_start + index);
    let hostname = authority[host_start..host_end]
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if hostname != "animetosho.xyz" && !hostname.ends_with(".animetosho.xyz") {
        return value.to_string();
    }
    let hostname = format!("{}.net", hostname.strip_suffix(".xyz").unwrap());
    format!(
        "{scheme}://{}{hostname}{}{}",
        &authority[..host_start],
        &authority[host_end..],
        &rest[authority_end..]
    )
}

#[cfg(test)]
mod legacy_url_tests {
    use super::*;
    #[test]
    fn descriptor_authorizes_the_migration_domain() {
        let descriptor = build_descriptor();
        let hosts = descriptor.allowed_hosts();
        assert!(hosts.iter().any(|host| host == "animetosho.net"));
        assert!(hosts.iter().any(|host| host == "*.animetosho.net"));
        assert!(!hosts.iter().any(|host| host == "*"));
    }

    #[test]
    fn migrates_only_legacy_hostnames() {
        for (before, after) in [
            ("https://feed.animetosho.xyz", "https://feed.animetosho.net"),
            (
                " http://FEED.ANIMETOSHO.XYZ:8080/api?q=1#part ",
                "http://feed.animetosho.net:8080/api?q=1#part",
            ),
            (
                "https://animetosho.xyz./download/42",
                "https://animetosho.net/download/42",
            ),
            (
                "https://storage.animetosho.xyz/releases/42.xz",
                "https://storage.animetosho.net/releases/42.xz",
            ),
            (
                "https://user:pass@feed.animetosho.xyz/api",
                "https://user:pass@feed.animetosho.net/api",
            ),
        ] {
            assert_eq!(migrate_animetosho_url(before), after);
        }
        for custom in [
            "https://feed.animetosho.xyz.host.example/path",
            "https://notanimetosho.xyz/",
            "https://feed.animetosho.xyz@host.example/path",
            "https://host.example/?url=https://animetosho.xyz",
            "https://host.example/animetosho.xyz",
            "https://feed.animetosho.net/",
            "http://[::1]:8080/",
        ] {
            assert_eq!(migrate_animetosho_url(custom), custom);
        }
    }
}

#[cfg(test)]
mod legacy_result_tests {
    use super::*;
    #[test]
    fn download_and_info_links_migrate_without_changing_identity() {
        let result = annotated(
            SearchResult {
                download_url: Some("https://storage.animetosho.xyz/releases/42.nzb".into()),
                info_url: Some("https://animetosho.xyz/view/42".into()),
                ..SearchResult::default()
            },
            DownloadMode::Nzb,
        );
        assert_eq!(
            result.download_url.as_deref(),
            Some("https://storage.animetosho.net/releases/42.nzb")
        );
        assert_eq!(
            result.info_url.as_deref(),
            Some("https://animetosho.net/view/42")
        );
    }
    #[test]
    fn both_download_modes_migrate_saved_base_urls() {
        for mode in [DownloadMode::Nzb, DownloadMode::Torrent] {
            let config = animetosho_config_from(mode, |key| {
                Ok((key == "base_url").then(|| "http://FEED.ANIMETOSHO.XYZ:8080/proxy".into()))
            })
            .unwrap();
            assert_eq!(config.base_url, "http://feed.animetosho.net:8080/proxy");
            assert_eq!(config.api_path, mode.api_path());
        }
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

    fn synthetic_config(mode: DownloadMode) -> NewznabConfig {
        animetosho_config_from(mode, |key| {
            Ok(match key {
                "base_url" => Some("https://feed.example.invalid".to_string()),
                "api_key" => Some("synthetic-key".to_string()),
                _ => None,
            })
        })
        .expect("synthetic config")
    }

    #[test]
    fn a_rejected_api_key_reaches_the_host_as_invalid_api_key() {
        canned_host::answer(
            &[],
            200,
            r#"<?xml version="1.0" encoding="UTF-8"?><error code="100" description="Invalid API Key"/>"#,
        );
        let mode = DownloadMode::Nzb;
        let config = synthetic_config(mode);
        let request = SearchRequest {
            query: "Synthetic Title".to_string(),
            ..SearchRequest::default()
        };

        let error = canned_host::run(newznab_common::execute_full_search(
            &config,
            &request,
            mode.extractor(),
        ))
        .expect_err("the key is rejected");
        let error = scryer_plugin_pdk::error::plugin_error_from(&error);
        assert_eq!(error.code, PluginErrorCode::from(codes::INVALID_API_KEY));
        assert!(!error.public_message.contains("Invalid API Key"));
    }

    #[test]
    fn an_unreadable_anidb_answer_is_invalid_response() {
        canned_host::answer(&[], 200, "<html>not json</html>");
        let mode = DownloadMode::Nzb;
        let config = synthetic_config(mode);
        let mut request = SearchRequest::default();
        request.ids.insert("anidb_id".to_string(), "42".to_string());

        let mut rows = RowSink::collecting();
        let error = canned_host::run(execute_anidb_search(&config, &request, mode, &mut rows))
            .expect_err("the body is not JSON");
        let error = scryer_plugin_pdk::error::plugin_error_from(&error);
        assert_eq!(error.code, PluginErrorCode::from(codes::INVALID_RESPONSE));
    }

    #[test]
    fn a_missing_anidb_endpoint_is_endpoint_not_found() {
        canned_host::answer(&[], 404, "");
        let mode = DownloadMode::Torrent;
        let config = synthetic_config(mode);
        let mut request = SearchRequest::default();
        request.ids.insert("anidb_id".to_string(), "42".to_string());

        let mut rows = RowSink::collecting();
        let error = canned_host::run(execute_anidb_search(&config, &request, mode, &mut rows))
            .expect_err("the endpoint is missing");
        let error = scryer_plugin_pdk::error::plugin_error_from(&error);
        assert_eq!(error.code, PluginErrorCode::from(codes::ENDPOINT_NOT_FOUND));
    }

    #[test]
    fn anidb_rows_are_pushed_once_each_in_feed_order() {
        canned_host::answer(
            &[],
            200,
            r#"[{"title":"One","nzb_url":"https://host.example/nzb/1"},
                {"title":"Again","nzb_url":"https://HOST.example/nzb/1"},
                {"title":"Two","nzb_url":"https://host.example/nzb/2"}]"#,
        );
        let mode = DownloadMode::Nzb;
        let config = synthetic_config(mode);
        let mut request = SearchRequest::default();
        request.ids.insert("anidb_id".to_string(), "42".to_string());

        let mut rows = RowSink::collecting();
        let response = canned_host::run(execute_anidb_search(&config, &request, mode, &mut rows))
            .expect("the page is read");
        assert!(response.results.is_empty());
        let rows = rows.into_collected();
        let titles: Vec<&str> = rows.iter().map(|row| row.title.as_str()).collect();
        assert_eq!(titles, ["One", "Two"]);
        assert!(
            rows.iter()
                .all(|row| row.source_kind == Some(mode.source_kind()))
        );
    }
}
