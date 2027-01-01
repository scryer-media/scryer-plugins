use std::collections::{BTreeSet, HashMap, HashSet};
use std::time::Duration;

use download_client_common::name_refusal;
use scryer_plugin_pdk::json::Answer;
use scryer_plugin_pdk::payload::{Payload, PayloadBody, PayloadError};
use scryer_plugin_pdk::*;
use scryer_plugin_sdk::current_sdk_constraint;
use scryer_plugin_sdk::{
    ConfigFieldDef, ConfigFieldOption, ConfigFieldType, DownloadClientCapabilities,
    DownloadClientDescriptor, DownloadControlAction, DownloadInputKind, DownloadIsolationMode,
    DownloadItemState, DownloadTorrentCapabilities, PluginCompletedDownload, PluginDescriptor,
    PluginDownloadClientAddRequest, PluginDownloadClientAddResponse,
    PluginDownloadClientControlRequest, PluginDownloadClientMarkImportedRequest,
    PluginDownloadClientStatus, PluginDownloadFeedbackScope, PluginDownloadItem,
    PluginDownloadOutputKind, PluginDownloadScopedListResponse, PluginErrorCode, PluginResult,
    PluginTorrentContentLayout, PluginTorrentInitialState, PluginTorrentItem, ProviderDescriptor,
    SDK_VERSION,
};
use serde::Deserialize;
use sha1::{Digest, Sha1};
use sha2::Sha256;

use download_client_common::multipart::free_boundary;

const COOKIE_VAR_KEY: &str = "qbittorrent.sid";
const IMPORTED_TAG_DEFAULT: &str = "scryer:imported";

/// An operation's own refusal and its unexpected errors, as one result.
fn flatten<T>(result: Result<PluginResult<T>, Error>) -> PluginResult<T> {
    result.unwrap_or_else(|error| to_plugin_result(Err(error)))
}

fn scoped_response<T>(items: Vec<T>) -> PluginDownloadScopedListResponse<T> {
    PluginDownloadScopedListResponse {
        items,
        failures: Vec::new(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RoutingMode {
    Category,
    Tag,
}

#[derive(Debug, Clone)]
struct QbittorrentConfig {
    webui_url: String,
    api_root: String,
    api_key: String,
    username: String,
    password: String,
    routing_mode: RoutingMode,
    static_tags: Vec<String>,
    add_title_tags: bool,
    auto_tmm: bool,
    start_paused: bool,
    force_start: bool,
    skip_checking: bool,
    imported_tag: String,
    tag_after_import: bool,
}

#[derive(Debug, Default, Deserialize)]
struct QbTorrent {
    hash: String,
    /// Absent on qBittorrent builds that predate v2 torrent support.
    #[serde(default)]
    infohash_v1: String,
    #[serde(default)]
    infohash_v2: String,
    name: String,
    state: String,
    #[serde(default)]
    category: Option<String>,
    #[serde(default)]
    save_path: Option<String>,
    #[serde(default)]
    content_path: Option<String>,
    #[serde(default)]
    size: Option<i64>,
    #[serde(default)]
    total_size: Option<i64>,
    #[serde(default)]
    amount_left: Option<i64>,
    #[serde(default)]
    eta: Option<i64>,
    #[serde(default)]
    progress: Option<f64>,
    #[serde(default)]
    completion_on: Option<i64>,
    #[serde(default)]
    added_on: Option<i64>,
    #[serde(default)]
    tags: Option<String>,
    #[serde(default)]
    uploaded: Option<i64>,
    #[serde(default)]
    downloaded: Option<i64>,
    #[serde(default)]
    upspeed: Option<i64>,
    #[serde(default)]
    dlspeed: Option<i64>,
    #[serde(default)]
    ratio: Option<f64>,
    #[serde(default)]
    seeding_time: Option<i64>,
    #[serde(default)]
    private: Option<bool>,
    /// Per-torrent share ratio limit. `-2` defers to the global limit, `-1` means unlimited.
    /// Absent on qBittorrent builds that predate the field: treated as "defer to global".
    #[serde(default)]
    ratio_limit: Option<f64>,
    /// Per-torrent seeding time limit in minutes (`-2` global, `-1` unlimited).
    #[serde(default)]
    seeding_time_limit: Option<i64>,
    /// Per-torrent inactive seeding time limit in minutes (`-2` global, `-1` unlimited).
    #[serde(default)]
    inactive_seeding_time_limit: Option<i64>,
    /// Unix seconds of the last piece transfer, used for the inactive seeding limit.
    #[serde(default)]
    last_activity: Option<i64>,
}

#[derive(Debug, Default, Clone, Deserialize)]
struct QbPreferences {
    #[serde(default)]
    save_path: Option<String>,
    #[serde(default)]
    auto_tmm_enabled: Option<bool>,
    #[serde(default)]
    queueing_enabled: Option<bool>,
    #[serde(default)]
    max_ratio_enabled: Option<bool>,
    #[serde(default)]
    max_ratio: Option<f64>,
    #[serde(default)]
    max_seeding_time_enabled: Option<bool>,
    #[serde(default)]
    max_seeding_time: Option<i64>,
    #[serde(default)]
    max_inactive_seeding_time_enabled: Option<bool>,
    #[serde(default)]
    max_inactive_seeding_time: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
struct QbCategory {
    #[serde(default, rename = "savePath")]
    save_path: Option<String>,
}

fn build_descriptor() -> PluginDescriptor {
    PluginDescriptor {
        id: "qbittorrent".to_string(),
        name: "qBittorrent".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        sdk_version: SDK_VERSION.to_string(),
        sdk_constraint: current_sdk_constraint(),
        socket_permissions: vec![],
        settings: vec![],
        provider: ProviderDescriptor::DownloadClient(DownloadClientDescriptor {
            provider_type: "qbittorrent".to_string(),
            provider_aliases: vec!["qbit".to_string()],
            config_fields: config_fields(),
            default_base_url: None,
            allowed_hosts: vec![],
            accepted_inputs: vec![
                DownloadInputKind::MagnetUri,
                DownloadInputKind::TorrentUrl,
                DownloadInputKind::TorrentBytes,
                DownloadInputKind::TorrentFile,
            ],
            isolation_modes: vec![
                DownloadIsolationMode::Category,
                DownloadIsolationMode::Tag,
                DownloadIsolationMode::Directory,
            ],
            capabilities: DownloadClientCapabilities {
                category_scoped_feedback: true,
                pause: true,
                resume: true,
                remove: true,
                remove_with_data: true,
                mark_imported: true,
                mark_imported_non_destructive: true,
                prepare_for_import: false,
                client_status: true,
                queue_priority: false,
                seed_limits: true,
                start_paused: true,
                force_start: true,
                per_download_directory: true,
                host_fs_required: false,
                test_connection: true,
                torrent: Some(DownloadTorrentCapabilities {
                    supported_sources: vec![
                        DownloadInputKind::MagnetUri,
                        DownloadInputKind::TorrentUrl,
                        DownloadInputKind::TorrentBytes,
                        DownloadInputKind::TorrentFile,
                    ],
                    preferred_sources: vec![
                        DownloadInputKind::MagnetUri,
                        DownloadInputKind::TorrentBytes,
                        DownloadInputKind::TorrentUrl,
                        DownloadInputKind::TorrentFile,
                    ],
                    isolation_modes: vec![
                        DownloadIsolationMode::Category,
                        DownloadIsolationMode::Tag,
                        DownloadIsolationMode::Directory,
                    ],
                    post_import_isolation_modes: vec![
                        DownloadIsolationMode::Category,
                        DownloadIsolationMode::Tag,
                    ],
                    supports_seed_ratio_limit: true,
                    supports_seed_time_limit: true,
                    supports_start_paused: true,
                    supports_force_start: true,
                    supports_sequential_download: true,
                    supports_first_last_piece_priority: true,
                    supports_content_layout: true,
                    supports_skip_checking: true,
                    supports_auto_management: true,
                    supports_post_import_isolation: true,
                    reports_content_paths: true,
                    ..DownloadTorrentCapabilities::default()
                }),
                http: None,
                ..DownloadClientCapabilities::default()
            },
        }),
    }
}

fn handle_download_add(
    config: QbittorrentConfig,
    mut request: PluginDownloadClientAddRequest,
) -> Result<PluginResult<PluginDownloadClientAddResponse>, Error> {
    let tags = build_tags(&config, &request);
    let download_directory = normalize_non_empty(request.routing.download_directory.clone());
    let auto_tmm = if download_directory.is_some() {
        false
    } else {
        config.auto_tmm
    };

    let torrent = Payload::take(&mut request).map_err(unusable_torrent)?;
    let (body, content_type) = if let Some(torrent) = &torrent {
        let file_name = derive_torrent_filename(
            request.source.source_title.as_deref(),
            &request.title.title_name,
        );
        let options = AddOptions {
            category: category_for_add(&config, &request),
            tags: tags_to_csv(&tags),
            savepath: download_directory.clone(),
            ratio_limit: request
                .torrent
                .as_ref()
                .and_then(|torrent| torrent.seed_goal_ratio)
                .or(request.release.seed_goal_ratio),
            seeding_time_limit_minutes: request
                .torrent
                .as_ref()
                .and_then(|torrent| torrent.seed_goal_seconds)
                .or(request.release.seed_goal_seconds)
                .and_then(seconds_to_minutes),
            auto_tmm: request_auto_tmm(&config, &request, auto_tmm),
            paused: request_paused(&config, &request),
            stop_condition: None,
            content_layout: request_content_layout(&request),
            skip_checking: request_skip_checking(&config, &request),
            sequential_download: request_sequential_download(&request),
            first_last_piece_prio: request_first_last_piece_prio(&request),
            force_start: request_force_start(&config, &request),
        };
        let boundary =
            add_multipart_boundary(&file_name, &options, torrent).map_err(unusable_torrent)?;
        (
            build_add_multipart_body(&boundary, &file_name, options),
            format!("multipart/form-data; boundary={boundary}"),
        )
    } else {
        if request.source.kind == DownloadInputKind::HttpResource {
            return Ok(PluginResult::Err(
                plugin_error(
                    PluginErrorCode::Unsupported,
                    "qBittorrent cannot download HTTP resources",
                )
                .build(),
            ));
        }
        let Some(source_value) = submitted_link(&request).map(str::to_string) else {
            return Ok(PluginResult::Err(
                plugin_error(PluginErrorCode::Permanent, "download source is missing").build(),
            ));
        };

        let mut form_fields = vec![("urls".to_string(), source_value)];
        maybe_push_field(
            &mut form_fields,
            "category",
            category_for_add(&config, &request),
        );
        maybe_push_field(&mut form_fields, "tags", tags_to_csv(&tags));
        maybe_push_field(&mut form_fields, "savepath", download_directory);
        maybe_push_field(
            &mut form_fields,
            "ratioLimit",
            request
                .torrent
                .as_ref()
                .and_then(|torrent| torrent.seed_goal_ratio)
                .or(request.release.seed_goal_ratio)
                .map(float_to_string),
        );
        maybe_push_field(
            &mut form_fields,
            "seedingTimeLimit",
            request
                .torrent
                .as_ref()
                .and_then(|torrent| torrent.seed_goal_seconds)
                .or(request.release.seed_goal_seconds)
                .and_then(seconds_to_minutes)
                .map(|value| value.to_string()),
        );
        form_fields.extend(add_boolean_fields(
            request_auto_tmm(&config, &request, auto_tmm),
            request_paused(&config, &request),
            request_skip_checking(&config, &request),
            request_force_start(&config, &request),
        ));
        maybe_push_field(
            &mut form_fields,
            "contentLayout",
            request_content_layout(&request),
        );
        if request_sequential_download(&request) {
            form_fields.push(("sequentialDownload".to_string(), "true".to_string()));
        }
        if request_first_last_piece_prio(&request) {
            form_fields.push(("firstLastPiecePrio".to_string(), "true".to_string()));
        }
        (
            PayloadBody::new().bytes(form_encode(&form_fields)),
            "application/x-www-form-urlencoded".to_string(),
        )
    };
    let expected =
        derive_expected_identity(&request, torrent.as_ref()).map_err(unusable_torrent)?;

    let before = list_torrents(&config, Some("all"))?;
    let before_hashes: HashSet<String> = before
        .iter()
        .map(|torrent| normalize_hash(&torrent.hash))
        .collect();

    // The raw answer, because what a refusal means depends on whether
    // qBittorrent already holds the torrent.
    let add_response = request_with_auth(
        &config,
        "POST",
        TORRENTS_ADD_PATH,
        &body,
        torrent.as_ref(),
        Some(&content_type),
    )?;
    let hash = match add_disposition(
        &config,
        &answer(&add_response),
        expected.as_ref(),
        |expected| held_torrent_hash(&config, &before, expected),
    )? {
        AddDisposition::Accepted => {
            resolve_added_hash(&config, &request, &before_hashes, expected)?
        }
        AddDisposition::AlreadyPresent(hash) => hash,
    };
    let response = PluginDownloadClientAddResponse {
        client_item_id: hash.clone(),
        info_hash: Some(hash),
    };
    Ok(PluginResult::Ok(response))
}

/// The link an add without a file submits.
fn submitted_link(request: &PluginDownloadClientAddRequest) -> Option<&str> {
    let source = &request.source;
    let magnet = source.magnet_uri.as_deref();
    let url = source.download_url.as_deref();
    match source.kind {
        DownloadInputKind::MagnetUri | DownloadInputKind::Nzb | DownloadInputKind::NzbUrl => {
            magnet.or(url)
        }
        DownloadInputKind::TorrentFile
        | DownloadInputKind::TorrentUrl
        | DownloadInputKind::TorrentBytes => source.torrent_url.as_deref().or(url).or(magnet),
        DownloadInputKind::HttpResource => None,
    }
}

fn unusable_torrent(error: PayloadError) -> Error {
    plugin_error(
        PluginErrorCode::Permanent,
        "the torrent file could not be decoded",
    )
    .debug(error)
    .into_error()
}

fn list_queue(
    scope: Option<&PluginDownloadFeedbackScope>,
) -> Result<Vec<PluginDownloadItem>, Error> {
    let config = QbittorrentConfig::from_config()?;
    let torrents = list_torrents(&config, Some("all"))?;
    // Identity lives in Scryer's durable submission/binding, keyed by client and hash.
    // Retire old title labels only after a successful connection/listing. Migration
    // failure must not hide the queue or interfere with seeding management.
    if let Err(error) = migrate_legacy_title_tags(&config, scope, now_unix_seconds()) {
        eprintln!("event=qbittorrent_title_tag_migration_failed error={error}");
    }
    let torrents = torrents
        .into_iter()
        .filter(|torrent| {
            scope.is_none_or(|scope| torrent_matches_feedback_scope(&config, scope, torrent))
        })
        .collect::<Vec<_>>();
    let preferences = seed_preferences(&config, &torrents);
    Ok(torrents
        .into_iter()
        .map(|torrent| torrent_to_item_with_preferences(torrent, preferences.as_ref()))
        .collect())
}

/// Fetches `/app/preferences` once per listing, and only when at least one torrent actually
/// defers to a global seeding limit. Failures are non-fatal: without globals the affected
/// axes report `Unknown`, which maps to `can_remove: None` rather than a guess.
fn seed_preferences(config: &QbittorrentConfig, torrents: &[QbTorrent]) -> Option<QbPreferences> {
    let needs_globals = torrents
        .iter()
        .any(|torrent| is_completed_state(&torrent.state) && defers_to_global_limits(torrent));
    if !needs_globals {
        return None;
    }
    get_json::<QbPreferences>(config, "/app/preferences").ok()
}

/// Only `-2` (or an absent field) defers to the global limits; `-1` means unlimited and
/// never consults them.
fn defers_to_global_limits(torrent: &QbTorrent) -> bool {
    torrent.ratio_limit.is_none_or(|limit| limit == -2.0)
        || torrent.seeding_time_limit.is_none_or(|limit| limit == -2)
        || torrent
            .inactive_seeding_time_limit
            .is_none_or(|limit| limit == -2)
}

fn completed_downloads(
    config: &QbittorrentConfig,
    limit: Option<usize>,
) -> Result<Vec<PluginCompletedDownload>, Error> {
    let torrents = list_completed_torrents(config)?;
    let raw_count = torrents.len();
    // Telemetry only: imported torrents are returned like any other, so this never narrows the feed.
    let imported_tag_count = torrents
        .iter()
        .filter(|torrent| torrent_has_tag(torrent, &config.imported_tag))
        .count();
    let (downloads, converted_count) =
        convert_completed_torrents(torrents, &config.imported_tag, limit);
    eprintln!(
        "event=qbittorrent_completed_feedback_poll client=qbittorrent scope=unfiltered \
         raw_count={raw_count} imported_tag_count={imported_tag_count} returned_count={} \
         limit={limit:?} saturated={}",
        downloads.len(),
        limit.is_some_and(|limit| converted_count >= limit)
    );
    Ok(downloads)
}

fn feedback_scope_allows(scope: &PluginDownloadFeedbackScope, category: Option<&str>) -> bool {
    let categories = scope
        .categories
        .iter()
        .map(|category| category.trim())
        .filter(|category| !category.is_empty())
        .collect::<Vec<_>>();
    categories.is_empty()
        || category.is_some_and(|actual| {
            categories
                .into_iter()
                .any(|category| category.eq_ignore_ascii_case(actual.trim()))
        })
}

fn feedback_scope_allows_tags(scope: &PluginDownloadFeedbackScope, tags: Option<&str>) -> bool {
    let categories = scope
        .categories
        .iter()
        .map(|category| sanitize_tag_fragment(category.trim()))
        .filter(|category| !category.is_empty())
        .collect::<Vec<_>>();
    categories.is_empty()
        || tags.is_some_and(|tags| {
            tags.split(',').map(sanitize_tag_fragment).any(|tag| {
                categories
                    .iter()
                    .any(|category| category.eq_ignore_ascii_case(&tag))
            })
        })
}

fn torrent_matches_feedback_scope(
    config: &QbittorrentConfig,
    scope: &PluginDownloadFeedbackScope,
    torrent: &QbTorrent,
) -> bool {
    match config.routing_mode {
        RoutingMode::Category => feedback_scope_allows(scope, torrent.category.as_deref()),
        RoutingMode::Tag => feedback_scope_allows_tags(scope, torrent.tags.as_deref()),
    }
}

fn scoped_completed_downloads(
    scope: &PluginDownloadFeedbackScope,
    limit: Option<usize>,
) -> Result<PluginDownloadScopedListResponse<PluginCompletedDownload>, Error> {
    let config = QbittorrentConfig::from_config()?;
    let torrents = list_completed_torrents(&config)?
        .into_iter()
        .filter(|torrent| torrent_matches_feedback_scope(&config, scope, torrent))
        .collect::<Vec<_>>();
    let (items, _) = convert_completed_torrents(torrents, &config.imported_tag, limit);
    Ok(scoped_response(items))
}

/// The caller's `limit` is a budget for torrents Scryer has not imported yet; imported ones are
/// always returned.
///
/// The two things this feed serves pull in opposite directions under a hard limit. The import
/// path only needs the un-imported torrents, and needs each of them to reach the host
/// eventually: a limit that always fills with the newest completions would let a few hundred
/// already-imported torrents pin the window and starve an older un-imported backlog forever. The
/// tracker, on the other hand, treats this listing as authoritative for every torrent Scryer
/// started, imported ones included, and ends the binding of anything the feed stops naming. So
/// the budget is spent on un-imported torrents only, newest first, and a torrent Scryer has
/// tagged as imported never competes for it. The imported set is bounded by what Scryer itself
/// imported and has not yet cleaned up, so the response stays bounded too.
fn convert_completed_torrents(
    torrents: Vec<QbTorrent>,
    imported_tag: &str,
    limit: Option<usize>,
) -> (Vec<PluginCompletedDownload>, usize) {
    let converted = torrents
        .into_iter()
        .filter_map(|torrent| {
            let imported = torrent_has_tag(&torrent, imported_tag);
            torrent_to_completed_download(torrent).map(|download| (imported, download))
        })
        .collect::<Vec<_>>();
    let converted_count = converted.len();
    let mut budget = limit;
    let downloads = converted
        .into_iter()
        .filter(|(imported, _)| {
            if *imported {
                return true;
            }
            match budget.as_mut() {
                None => true,
                Some(0) => false,
                Some(remaining) => {
                    *remaining -= 1;
                    true
                }
            }
        })
        .map(|(_, download)| download)
        .collect::<Vec<_>>();
    (downloads, converted_count)
}

fn completed_history_items(config: &QbittorrentConfig) -> Result<Vec<PluginDownloadItem>, Error> {
    let torrents = list_completed_torrents(config)?;
    let preferences = seed_preferences(config, &torrents);
    Ok(torrents
        .into_iter()
        .map(|torrent| torrent_to_item_with_preferences(torrent, preferences.as_ref()))
        .collect::<Vec<_>>())
}

fn list_completed_torrents(config: &QbittorrentConfig) -> Result<Vec<QbTorrent>, Error> {
    let mut torrents =
        collect_completed_torrents(|filter| list_completed_torrents_for_filter(config, filter))?;
    sort_and_dedupe_completed_torrents(&mut torrents);
    Ok(torrents)
}

fn torrent_has_tag(torrent: &QbTorrent, tag: &str) -> bool {
    torrent.tags.as_deref().is_some_and(|tags| {
        tags.split(',')
            .any(|candidate| candidate.trim().eq_ignore_ascii_case(tag.trim()))
    })
}

/// Completion order only. The imported tag used to sort tagged torrents last, which — once a
/// caller's limit truncated the feed — hid torrents qBittorrent still holds. (The limit itself is
/// now spent on un-imported torrents only; see `convert_completed_torrents`.) Scryer's tracker
/// treats the listing as authoritative and ends the binding of anything it stops seeing, so a
/// demoted imported torrent was re-adopted as a foreign observation on the next pass. Sonarr never
/// hides or demotes imported torrents either: the host's identity layer dedupes by hash and owns
/// "already imported", so the marker stays data and never decides who is listed.
fn sort_and_dedupe_completed_torrents(torrents: &mut Vec<QbTorrent>) {
    torrents.sort_by(|left, right| {
        right
            .completion_on
            .cmp(&left.completion_on)
            .then_with(|| left.hash.cmp(&right.hash))
    });
    let mut seen = HashSet::new();
    torrents.retain(|torrent| seen.insert(normalize_hash(&torrent.hash)));
}

fn collect_completed_torrents<F>(mut fetch: F) -> Result<Vec<QbTorrent>, Error>
where
    F: FnMut(Option<&str>) -> Result<Vec<QbTorrent>, Error>,
{
    let mut first_error: Option<Error> = None;
    for filter in [Some("completed"), Some("all"), None] {
        match fetch(filter) {
            Ok(torrents) => {
                let completed = torrents
                    .into_iter()
                    .filter(|torrent| is_completed_state(&torrent.state))
                    .collect::<Vec<_>>();
                if !completed.is_empty() || filter.is_none() {
                    return Ok(completed);
                }
            }
            Err(error) => {
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
    }

    Err(first_error.unwrap_or_else(|| {
        Error::msg("qBittorrent completed torrent listing returned no usable response".to_string())
    }))
}

fn handle_download_control(
    request: PluginDownloadClientControlRequest,
) -> Result<PluginResult<()>, Error> {
    let hash = normalize_hash(&request.client_item_id);
    if hash.is_empty() {
        return Ok(PluginResult::Err(
            plugin_error(PluginErrorCode::Permanent, "client_item_id is required").build(),
        ));
    }
    if matches!(request.action, DownloadControlAction::ForceStart) {
        return Ok(PluginResult::Err(
            plugin_error(
                PluginErrorCode::Unsupported,
                "unsupported control action: force_start",
            )
            .build(),
        ));
    }

    let config = QbittorrentConfig::from_config()?;

    match request.action {
        DownloadControlAction::Pause | DownloadControlAction::Resume => {
            let version = get_text(&config, "/app/version")?;
            let endpoint = control_endpoint(request.action, &version);
            post_form(&config, endpoint, &[("hashes".to_string(), hash)])?
        }
        DownloadControlAction::Remove => post_form(
            &config,
            "/torrents/delete",
            &[
                ("hashes".to_string(), hash),
                (
                    "deleteFiles".to_string(),
                    if request.remove_data {
                        "true".to_string()
                    } else {
                        "false".to_string()
                    },
                ),
            ],
        )?,
        DownloadControlAction::ForceStart => unreachable!("handled before config lookup"),
    }

    Ok(PluginResult::Ok(()))
}

fn control_endpoint(action: DownloadControlAction, version: &str) -> &'static str {
    let is_v5_or_newer = version
        .trim()
        .trim_start_matches('v')
        .split('.')
        .next()
        .and_then(|major| major.parse::<u64>().ok())
        .is_some_and(|major| major >= 5);

    match (action, is_v5_or_newer) {
        (DownloadControlAction::Pause, true) => "/torrents/stop",
        (DownloadControlAction::Resume, true) => "/torrents/start",
        (DownloadControlAction::Pause, false) => "/torrents/pause",
        (DownloadControlAction::Resume, false) => "/torrents/resume",
        _ => unreachable!("control endpoint requested for unsupported action"),
    }
}

/// Serves both marks: neither removes the torrent.
fn mark_imported(request: PluginDownloadClientMarkImportedRequest) -> Result<(), Error> {
    let hash = normalize_hash(
        &request
            .info_hash
            .clone()
            .unwrap_or_else(|| request.client_item_id.clone()),
    );
    if hash.is_empty() {
        return plugin_error(PluginErrorCode::Permanent, "client_item_id is required").err();
    }

    let config = QbittorrentConfig::from_config()?;

    if torrent_by_hash(&config, &hash)?.is_none() {
        return Ok(());
    }

    apply_post_import_isolation(&config, &hash, &request)?;

    if config.tag_after_import {
        create_tag_if_missing(&config, &config.imported_tag)?;
        post_form(
            &config,
            "/torrents/addTags",
            &[
                ("hashes".to_string(), hash.clone()),
                ("tags".to_string(), config.imported_tag.clone()),
            ],
        )?;
    }

    Ok(())
}

fn status() -> Result<PluginDownloadClientStatus, Error> {
    let config = QbittorrentConfig::from_config()?;
    let version = get_text(&config, "/app/version")?;
    let preferences: QbPreferences = get_json(&config, "/app/preferences")?;
    let categories: HashMap<String, QbCategory> = get_json(&config, "/torrents/categories")?;

    let mut roots = BTreeSet::new();
    if let Some(root) = normalize_non_empty(preferences.save_path) {
        roots.insert(root);
    }
    for category in categories.values() {
        if let Some(root) = normalize_non_empty(category.save_path.clone()) {
            roots.insert(root);
        }
    }

    let mut warnings = Vec::new();
    if config.auto_tmm {
        warnings.push(
            "automatic torrent management is enabled for this plugin; explicit per-download paths may be ignored"
                .to_string(),
        );
    }
    if !is_localhost_url(&config.webui_url) && roots.is_empty() {
        warnings.push(
            "no remote output roots were discovered; remote import path resolution may require manual path mapping"
                .to_string(),
        );
    }
    let sorting_mode = match (
        preferences.auto_tmm_enabled.unwrap_or(false),
        preferences.queueing_enabled.unwrap_or(false),
    ) {
        (true, true) => Some("auto_tmm+queueing".to_string()),
        (true, false) => Some("auto_tmm".to_string()),
        (false, true) => Some("queueing".to_string()),
        (false, false) => Some("manual".to_string()),
    };

    Ok(PluginDownloadClientStatus {
        version: Some(version),
        is_localhost: Some(is_localhost_url(&config.webui_url)),
        remote_output_roots: roots.into_iter().collect(),
        removes_completed_downloads: Some(false),
        sorting_mode,
        warnings,
    })
}

fn test_connection() -> Result<String, Error> {
    let config = QbittorrentConfig::from_config()?;
    var::remove(COOKIE_VAR_KEY)?;
    get_text(&config, "/app/version")
}

fn validate_auth_configuration(api_key: &str, username: &str, password: &str) -> Result<(), Error> {
    if !api_key.trim().is_empty() {
        return Ok(());
    }
    let has_username = !username.trim().is_empty();
    let has_password = !password.is_empty();
    if has_username != has_password {
        return plugin_error(
            PluginErrorCode::InvalidConfig,
            "qBittorrent requires both the username and password settings, or neither for unauthenticated access",
        )
        .err();
    }
    Ok(())
}

impl QbittorrentConfig {
    fn uses_api_key(&self) -> bool {
        !self.api_key.trim().is_empty()
    }

    fn uses_credentials(&self) -> bool {
        !self.username.trim().is_empty() && !self.password.is_empty()
    }

    fn from_config() -> Result<Self, Error> {
        let base_url = config::get("base_url")
            .map_err(|e| e.context("reading config base_url"))?
            .unwrap_or_default();
        if base_url.trim().is_empty() {
            return plugin_error(
                PluginErrorCode::InvalidConfig,
                "qBittorrent requires the base_url setting",
            )
            .err();
        }

        let api_key = config::get("api_key")
            .map_err(|e| e.context("reading config api_key"))?
            .unwrap_or_default();
        let username = config::get("username")
            .map_err(|e| e.context("reading config username"))?
            .unwrap_or_default();
        let password = config::get("password")
            .map_err(|e| e.context("reading config password"))?
            .unwrap_or_default();
        validate_auth_configuration(&api_key, &username, &password)?;

        let webui_url = normalize_webui_url(&base_url);
        let api_root = format!("{}/api/v2", webui_url.trim_end_matches('/'));
        let routing_mode = match config::get("routing_mode")
            .ok()
            .flatten()
            .unwrap_or_else(|| "category".to_string())
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "tag" => RoutingMode::Tag,
            _ => RoutingMode::Category,
        };
        let static_tags = parse_csv(
            &config::get("static_tags")
                .ok()
                .flatten()
                .unwrap_or_default(),
        );
        let add_title_tags = config_bool("add_title_tags", false);
        let auto_tmm = config_bool("auto_tmm", false);
        let start_paused = config_bool("start_paused", false);
        let force_start = config_bool("force_start", false);
        let skip_checking = config_bool("skip_checking", false);
        let imported_tag = config::get("imported_tag")
            .ok()
            .flatten()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| IMPORTED_TAG_DEFAULT.to_string());
        let explicit_tag_after_import = config::get("tag_after_import").ok().flatten();
        let legacy_post_import_action = config::get("post_import_action").ok().flatten();
        let tag_after_import = resolve_tag_after_import(
            explicit_tag_after_import.as_deref(),
            legacy_post_import_action.as_deref(),
        );

        Ok(Self {
            webui_url,
            api_root,
            api_key,
            username,
            password,
            routing_mode,
            static_tags,
            add_title_tags,
            auto_tmm,
            start_paused,
            force_start,
            skip_checking,
            imported_tag,
            tag_after_import,
        })
    }
}

#[derive(Debug)]
struct AddOptions {
    category: Option<String>,
    tags: Option<String>,
    savepath: Option<String>,
    ratio_limit: Option<f64>,
    seeding_time_limit_minutes: Option<i64>,
    auto_tmm: bool,
    paused: bool,
    stop_condition: Option<String>,
    content_layout: Option<String>,
    skip_checking: bool,
    sequential_download: bool,
    first_last_piece_prio: bool,
    force_start: bool,
}

fn config_fields() -> Vec<ConfigFieldDef> {
    vec![
        ConfigFieldDef {
            key: "api_key".to_string(),
            label: "API Key".to_string(),
            field_type: ConfigFieldType::Password,
            required: false,
            default_value: None,
            value_source: Default::default(),
            host_binding: None,
            role: None,
            options: vec![],
            help_text: Some(
                "Optional qBittorrent 5.2+ API key. When set, Scryer uses Bearer authentication instead of username and password; clear it to return to credential authentication."
                    .to_string(),
            ),
            ..Default::default()
        },
        ConfigFieldDef {
            key: "username".to_string(),
            label: "Username".to_string(),
            field_type: ConfigFieldType::String,
            required: false,
            default_value: None,
            value_source: Default::default(),
            host_binding: None,
            role: None,
            options: vec![],
            help_text: Some(
                "Optional qBittorrent WebUI username used when no API key is configured; leave blank only when auth bypass is enabled"
                    .to_string(),
            ),
            ..Default::default()
        },
        ConfigFieldDef {
            key: "password".to_string(),
            label: "Password".to_string(),
            field_type: ConfigFieldType::Password,
            required: false,
            default_value: None,
            value_source: Default::default(),
            host_binding: None,
            role: None,
            options: vec![],
            help_text: Some(
                "Optional qBittorrent WebUI password used when no API key is configured; leave blank only when auth bypass is enabled"
                    .to_string(),
            ),
            ..Default::default()
        },
        ConfigFieldDef {
            key: "routing_mode".to_string(),
            label: "Isolation Routing".to_string(),
            field_type: ConfigFieldType::Select,
            required: false,
            default_value: Some("category".to_string()),
            value_source: Default::default(),
            host_binding: None,
            role: None,
            options: vec![
                ConfigFieldOption {
                    value: "category".to_string(),
                    label: "Category".to_string(),
                    config_overrides: Default::default(),
                },
                ConfigFieldOption {
                    value: "tag".to_string(),
                    label: "Tag".to_string(),
                    config_overrides: Default::default(),
                },
            ],
            help_text: Some(
                "Apply Scryer isolation values as qBittorrent categories or tags".to_string(),
            ),
            ..Default::default()
        },
        ConfigFieldDef {
            key: "static_tags".to_string(),
            label: "Static Tags".to_string(),
            field_type: ConfigFieldType::Tag,
            required: false,
            default_value: None,
            value_source: Default::default(),
            host_binding: None,
            role: None,
            options: vec![],
            help_text: Some("Comma-separated tags added to every torrent".to_string()),
            ..Default::default()
        },
        ConfigFieldDef {
            key: "add_title_tags".to_string(),
            label: "Add title tags".to_string(),
            field_type: ConfigFieldType::Bool,
            required: false,
            default_value: Some("false".to_string()),
            value_source: Default::default(),
            host_binding: None,
            role: None,
            options: vec![],
            help_text: Some("Copy the title's tags onto each torrent".to_string()),
            ..Default::default()
        },
        ConfigFieldDef {
            key: "auto_tmm".to_string(),
            label: "Automatic Torrent Management".to_string(),
            field_type: ConfigFieldType::Bool,
            required: false,
            default_value: Some("false".to_string()),
            value_source: Default::default(),
            host_binding: None,
            role: None,
            options: vec![],
            help_text: Some(
                "Enable qBittorrent automatic torrent management unless Scryer provided an explicit download directory"
                    .to_string(),
            ),
            ..Default::default()
        },
        ConfigFieldDef {
            key: "start_paused".to_string(),
            label: "Start Paused".to_string(),
            field_type: ConfigFieldType::Bool,
            required: false,
            default_value: Some("false".to_string()),
            value_source: Default::default(),
            host_binding: None,
            role: None,
            options: vec![],
            help_text: Some("Add torrents in a paused state".to_string()),
            ..Default::default()
        },
        ConfigFieldDef {
            key: "force_start".to_string(),
            label: "Force Start".to_string(),
            field_type: ConfigFieldType::Bool,
            required: false,
            default_value: Some("false".to_string()),
            value_source: Default::default(),
            host_binding: None,
            role: None,
            options: vec![],
            help_text: Some("Force-start torrents after adding them".to_string()),
            ..Default::default()
        },
        ConfigFieldDef {
            key: "skip_checking".to_string(),
            label: "Skip Recheck".to_string(),
            field_type: ConfigFieldType::Bool,
            required: false,
            default_value: Some("false".to_string()),
            value_source: Default::default(),
            host_binding: None,
            role: None,
            options: vec![],
            help_text: Some("Skip piece recheck when adding local torrent payloads".to_string()),
            ..Default::default()
        },
        ConfigFieldDef {
            key: "tag_after_import".to_string(),
            label: "Tag after import".to_string(),
            field_type: ConfigFieldType::Bool,
            required: false,
            default_value: Some("true".to_string()),
            value_source: Default::default(),
            host_binding: None,
            role: None,
            options: vec![],
            help_text: Some(
                "Apply the imported tag after Scryer verifies a successful import".to_string(),
            ),
            ..Default::default()
        },
        ConfigFieldDef {
            key: "imported_tag".to_string(),
            label: "Imported tag".to_string(),
            field_type: ConfigFieldType::Tag,
            required: false,
            default_value: Some(IMPORTED_TAG_DEFAULT.to_string()),
            value_source: Default::default(),
            host_binding: None,
            role: None,
            options: vec![],
            help_text: Some("Tag applied after a verified import".to_string()),
            ..Default::default()
        },
    ]
}

fn config_bool_value(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

fn resolve_tag_after_import(explicit: Option<&str>, legacy_action: Option<&str>) -> bool {
    explicit.map(config_bool_value).unwrap_or_else(|| {
        !legacy_action.is_some_and(|action| action.trim().eq_ignore_ascii_case("retain"))
    })
}

fn config_bool(key: &str, default: bool) -> bool {
    config::get(key)
        .ok()
        .flatten()
        .map(|value| config_bool_value(&value))
        .unwrap_or(default)
}

fn normalize_webui_url(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/').to_string();
    if let Some(stripped) = trimmed.strip_suffix("/api/v2") {
        stripped.trim_end_matches('/').to_string()
    } else {
        trimmed
    }
}

fn api_url(config: &QbittorrentConfig, path: &str) -> String {
    format!(
        "{}{}",
        config.api_root.trim_end_matches('/'),
        if path.starts_with('/') { path } else { "/" }
    )
}

fn webui_header_url(config: &QbittorrentConfig) -> &str {
    config.webui_url.as_str()
}

fn extract_cookie(response: &HttpResponse) -> Option<String> {
    response
        .headers()
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case("set-cookie"))
        .and_then(|(_, value)| value.split(';').next())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
}

fn login_response_is_success(body: &str) -> bool {
    body.is_empty() || body.eq_ignore_ascii_case("ok.") || body.eq_ignore_ascii_case("ok")
}

fn login(config: &QbittorrentConfig) -> Result<String, Error> {
    let body = form_encode(&[
        ("username".to_string(), config.username.clone()),
        ("password".to_string(), config.password.clone()),
    ]);
    let request = HttpRequest::new(api_url(config, "/auth/login"))
        .with_method("POST")
        .with_header("Content-Type", "application/x-www-form-urlencoded")
        .with_header("Referer", webui_header_url(config))
        .with_header("Origin", webui_header_url(config))
        .with_header("User-Agent", "scryer-qbittorrent-plugin/0.1");
    let response = http::request::<Vec<u8>>(&request, Some(body.into_bytes()))
        .map_err(|e| e.context("qBittorrent login request failed"))?;
    let answer = answer(&response);
    if answer.status >= 400 {
        return Err(http_failure(
            config,
            "/auth/login",
            retry_after(&response),
            &answer,
        ));
    }
    if !login_response_is_success(answer.text.trim()) {
        return plugin_error(
            codes::INVALID_USERNAME_PASSWORD,
            "qBittorrent rejected the username or password",
        )
        .debug(format_args!(
            "qBittorrent login was refused ({})",
            answer.describe()
        ))
        .err();
    }
    let Some(cookie) = extract_cookie(&response) else {
        return plugin_error(
            codes::INVALID_RESPONSE,
            "qBittorrent accepted the login but returned no session cookie",
        )
        .err();
    };
    var::set(COOKIE_VAR_KEY, cookie.clone())?;
    Ok(cookie)
}

fn request_with_auth(
    config: &QbittorrentConfig,
    method: &str,
    path: &str,
    body: &PayloadBody,
    torrent: Option<&Payload>,
    content_type: Option<&str>,
) -> Result<HttpResponse, Error> {
    let send = |request: &HttpRequest| {
        body.send(request, torrent).map_err(|error| {
            name_refusal(
                error,
                "Scryer could not send the request to qBittorrent; the file may be too large",
            )
        })
    };
    let cookie = if !config.uses_api_key() && config.uses_credentials() {
        Some(match var::get::<String>(COOKIE_VAR_KEY)? {
            Some(cookie) if !cookie.trim().is_empty() => cookie,
            _ => login(config)?,
        })
    } else {
        None
    };

    let request = build_request(config, method, path, cookie.as_deref(), content_type);
    let response = send(&request).map_err(|e| e.context("qBittorrent request failed"))?;

    if should_retry_cookie_auth(config, response.status_code()) {
        var::remove(COOKIE_VAR_KEY)?;
        let cookie = login(config)?;
        let retry = build_request(config, method, path, Some(&cookie), content_type);
        return send(&retry).map_err(|e| e.context("qBittorrent retry failed"));
    }

    Ok(response)
}

fn should_retry_cookie_auth(config: &QbittorrentConfig, status_code: u16) -> bool {
    status_code == 403 && !config.uses_api_key() && config.uses_credentials()
}

fn build_request(
    config: &QbittorrentConfig,
    method: &str,
    path: &str,
    cookie: Option<&str>,
    content_type: Option<&str>,
) -> HttpRequest {
    let mut request = HttpRequest::new(api_url(config, path))
        .with_method(method)
        .with_header("Referer", webui_header_url(config))
        .with_header("Origin", webui_header_url(config))
        .with_header("User-Agent", "scryer-qbittorrent-plugin/0.1")
        .with_header("Accept", "application/json, text/plain;q=0.9, */*;q=0.8");
    if config.uses_api_key() {
        request = request.with_header("Authorization", format!("Bearer {}", config.api_key.trim()));
    }
    if !config.uses_api_key()
        && let Some(cookie) = cookie
    {
        request = request.with_header("Cookie", cookie);
    }
    if let Some(content_type) = content_type {
        request = request.with_header("Content-Type", content_type);
    }
    request
}

fn get_text(config: &QbittorrentConfig, path: &str) -> Result<String, Error> {
    let response = request_with_auth(config, "GET", path, &PayloadBody::new(), None, None)?;
    ensure_success(config, path, &response)?;
    Ok(String::from_utf8_lossy(response.body_bytes())
        .trim()
        .to_string())
}

fn get_json<T: for<'de> Deserialize<'de>>(
    config: &QbittorrentConfig,
    path: &str,
) -> Result<T, Error> {
    let response = request_with_auth(config, "GET", path, &PayloadBody::new(), None, None)?;
    ensure_success(config, path, &response)?;
    let body = response.body_bytes();
    scryer_plugin_pdk::json::from_slice(body).map_err(|error| {
        let code = if looks_like_html(body) {
            codes::ENDPOINT_NOT_FOUND
        } else {
            codes::INVALID_RESPONSE
        };
        plugin_error(
            code,
            "qBittorrent answered with something other than its Web API",
        )
        .debug(format_args!(
            "invalid qBittorrent JSON from {path}: {}",
            answer(&response).unreadable(&error)
        ))
        .into_error()
    })
}

/// A copy of a short answer: a refusal, a login or the reply to an add.
fn answer(response: &HttpResponse) -> Answer {
    Answer::new(response.status_code(), response.headers(), response.body())
}

/// A reverse proxy or another web app at the configured URL answers with a
/// page, not the Web API's JSON.
fn looks_like_html(body: &[u8]) -> bool {
    let start = String::from_utf8_lossy(&body[..body.len().min(256)])
        .trim_start()
        .to_ascii_lowercase();
    start.starts_with("<!doctype html") || start.starts_with("<html")
}

fn post_form(
    config: &QbittorrentConfig,
    path: &str,
    fields: &[(String, String)],
) -> Result<(), Error> {
    let response = request_with_auth(
        config,
        "POST",
        path,
        &PayloadBody::new().bytes(form_encode(fields)),
        None,
        Some("application/x-www-form-urlencoded"),
    )?;
    ensure_success(config, path, &response)
}

const TORRENTS_ADD_PATH: &str = "/torrents/add";

/// What a `/torrents/add` answer means for the grab.
#[derive(Debug, PartialEq, Eq)]
enum AddDisposition {
    /// qBittorrent took the add; the new torrent's hash still has to be found.
    Accepted,
    /// qBittorrent already holds this exact torrent, identified by its hash.
    AlreadyPresent(String),
}

/// qBittorrent 5.x answers an add that added nothing with 409 Conflict, which
/// covers both a torrent it already holds and a source it could not use; 4.x
/// answered the same case with 200 "Fails.". A conflict is adopted only when
/// the grab's own info hash is confirmed present, the way the Transmission
/// plugin treats `torrent-duplicate` (Transmission then re-applies seed limits
/// and queue placement; qBittorrent sets those only inside the add request, so
/// the held torrent is left exactly as it is).
fn add_disposition(
    config: &QbittorrentConfig,
    answer: &Answer,
    expected: Option<&ExpectedIdentity>,
    held_torrent_hash: impl FnOnce(&ExpectedIdentity) -> Result<Option<String>, Error>,
) -> Result<AddDisposition, Error> {
    if answer.status < 400 {
        return Ok(AddDisposition::Accepted);
    }
    if answer.status == 409
        && let Some(expected) = expected
        && let Some(hash) = held_torrent_hash(expected)?
    {
        return Ok(AddDisposition::AlreadyPresent(hash));
    }
    // 400 (bad request), 409 (nothing added) and 415 (not a torrent file) are
    // qBittorrent refusing this add, not failing to answer.
    if matches!(answer.status, 400 | 409 | 415) {
        return plugin_error(
            codes::DOWNLOAD_REJECTED,
            "qBittorrent refused to add the torrent",
        )
        .debug(format_args!(
            "qBittorrent {TORRENTS_ADD_PATH} was refused ({})",
            answer.describe()
        ))
        .err();
    }
    Err(http_failure(config, TORRENTS_ADD_PATH, None, answer))
}

/// The error for a non-success Web API answer, classified by what the status
/// means for this client's authentication.
fn http_failure(
    config: &QbittorrentConfig,
    path: &str,
    retry_after: Option<&str>,
    answer: &Answer,
) -> Error {
    let debug = format!("qBittorrent {path} was refused ({})", answer.describe());
    match answer.status {
        403 if is_ip_ban(&answer.text) => plugin_error(
            codes::ACCOUNT_BANNED,
            "qBittorrent has banned Scryer's address after too many failed logins; fix the \
             credentials, then wait for the ban to lift or restart qBittorrent",
        )
        .debug(debug)
        .into_error(),
        401 | 403 => auth_rejection(config).debug(debug).into_error(),
        404 => plugin_error(
            codes::ENDPOINT_NOT_FOUND,
            "the qBittorrent Web API was not found at the configured URL",
        )
        .debug(debug)
        .into_error(),
        status => match check_http_status(status, retry_after) {
            Err(error) => error.context(debug),
            Ok(()) => Error::msg(debug),
        },
    }
}

/// qBittorrent answers a login from an address it has banned for repeated
/// failed logins with 403 and a sentence saying so. Older releases say "Your
/// IP is banned for too many failed login attempts", newer ones "Your IP
/// address has been banned after too many failed authentication attempts".
/// This is the one place that text is read.
fn is_ip_ban(body: &str) -> bool {
    let body = body.to_ascii_lowercase();
    body.contains("ip") && body.contains("banned")
}

fn retry_after(response: &HttpResponse) -> Option<&str> {
    response
        .headers()
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("retry-after"))
        .map(|(_, value)| value.as_str())
}

/// qBittorrent answers a request it will not authorise with 401 or 403; which
/// credential it rejected follows from how this client is configured.
fn auth_rejection(config: &QbittorrentConfig) -> PluginErrorBuilder {
    if config.uses_api_key() {
        plugin_error(codes::INVALID_API_KEY, "qBittorrent rejected the API key")
    } else if config.uses_credentials() {
        plugin_error(
            codes::INVALID_USERNAME_PASSWORD,
            "qBittorrent rejected the username or password",
        )
    } else {
        plugin_error(
            PluginErrorCode::AuthFailed,
            "qBittorrent requires authentication; set a username and password or an API key",
        )
    }
}

fn ensure_success(
    config: &QbittorrentConfig,
    path: &str,
    response: &HttpResponse,
) -> Result<(), Error> {
    if response.status_code() >= 400 {
        return Err(http_failure(
            config,
            path,
            retry_after(response),
            &answer(response),
        ));
    }
    Ok(())
}

fn list_torrents(
    config: &QbittorrentConfig,
    filter: Option<&str>,
) -> Result<Vec<QbTorrent>, Error> {
    get_json(config, &torrents_info_path(filter, false))
}

fn list_completed_torrents_for_filter(
    config: &QbittorrentConfig,
    filter: Option<&str>,
) -> Result<Vec<QbTorrent>, Error> {
    get_json(config, &torrents_info_path(filter, true))
}

fn torrents_info_path(filter: Option<&str>, completed: bool) -> String {
    let sort = if completed {
        "completion_on"
    } else {
        "added_on"
    };
    let mut path = format!("/torrents/info?sort={sort}&reverse=true");
    if let Some(filter) = filter {
        path.push_str("&filter=");
        path.push_str(&url_encode(filter));
    }
    path
}

fn torrent_by_hash(config: &QbittorrentConfig, hash: &str) -> Result<Option<QbTorrent>, Error> {
    let path = format!("/torrents/info?hashes={}", url_encode(hash));
    let torrents: Vec<QbTorrent> = get_json(config, &path)?;
    Ok(torrents.into_iter().next())
}

/// The hash of the torrent qBittorrent already holds for this identity, from
/// the pre-add listing or, failing that, a lookup by each id it may be under
/// (`hashes=` matches only qBittorrent's torrent id, so a v1 hash finds a
/// v1-only torrent and the truncated v2 hash finds any torrent with v2).
fn held_torrent_hash(
    config: &QbittorrentConfig,
    before: &[QbTorrent],
    expected: &ExpectedIdentity,
) -> Result<Option<String>, Error> {
    if let Some(torrent) = before.iter().find(|torrent| expected.matches(torrent)) {
        return Ok(Some(normalize_hash(&torrent.hash)));
    }
    for id in expected.truncated_v2().iter().chain(expected.v1.iter()) {
        if let Some(torrent) = torrent_by_hash(config, id)?
            && expected.matches(&torrent)
        {
            return Ok(Some(normalize_hash(&torrent.hash)));
        }
    }
    Ok(None)
}

fn resolve_added_hash(
    config: &QbittorrentConfig,
    request: &PluginDownloadClientAddRequest,
    before_hashes: &HashSet<String>,
    expected: Option<ExpectedIdentity>,
) -> Result<String, Error> {
    let expected_names = candidate_names(request);
    for attempt in 0..8 {
        let after = list_torrents(config, Some("all"))?;
        if let Some(hash) =
            added_hash_candidate(&after, before_hashes, &expected_names, expected.as_ref())
        {
            return Ok(hash);
        }
        if attempt < 7 {
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    resolve_unlisted_added_hash(expected)
}

fn resolve_unlisted_added_hash(expected: Option<ExpectedIdentity>) -> Result<String, Error> {
    if let Some(expected_hash) = expected.as_ref().and_then(ExpectedIdentity::fallback_hash) {
        eprintln!(
            "torrent add was accepted but expected info hash {expected_hash} did not appear in qBittorrent's list before the visibility probe timed out; returning the expected hash"
        );
        return Ok(expected_hash);
    }

    plugin_error(
        PluginErrorCode::Temporary,
        "torrent was added to qBittorrent, but the plugin could not resolve its hash; provide an info-hash hint or magnet URI",
    )
    .err()
}

fn candidate_names(request: &PluginDownloadClientAddRequest) -> Vec<String> {
    let mut values = Vec::new();
    if let Some(value) = normalize_non_empty(request.release.release_title.clone()) {
        values.push(value);
    }
    if let Some(value) = normalize_non_empty(request.source.source_title.clone()) {
        values.push(value);
    }
    if let Some(value) = normalize_non_empty(Some(request.title.title_name.clone())) {
        values.push(value);
    }
    values
}

fn added_hash_candidate(
    torrents: &[QbTorrent],
    before_hashes: &HashSet<String>,
    expected_names: &[String],
    expected: Option<&ExpectedIdentity>,
) -> Option<String> {
    // A metainfo/magnet-derived identity is authoritative. Delayed visibility
    // must not replace it with another torrent selected by name or timing.
    // The matched torrent's own hash is qBittorrent's id for it.
    if let Some(expected) = expected {
        return torrents
            .iter()
            .find(|torrent| expected.matches(torrent))
            .map(|torrent| normalize_hash(&torrent.hash));
    }
    discover_hash_candidate(torrents, before_hashes, expected_names)
}

fn discover_hash_candidate(
    torrents: &[QbTorrent],
    before_hashes: &HashSet<String>,
    expected_names: &[String],
) -> Option<String> {
    let expected = expected_names
        .iter()
        .map(|value| normalize_title_match(value))
        .filter(|value| !value.is_empty())
        .collect::<Vec<_>>();

    for torrent in torrents {
        let hash = normalize_hash(&torrent.hash);
        if hash.is_empty() || before_hashes.contains(&hash) {
            continue;
        }
        let torrent_name = normalize_title_match(&torrent.name);
        if expected.contains(&torrent_name) {
            return Some(hash);
        }
    }

    torrents
        .iter()
        .map(|torrent| normalize_hash(&torrent.hash))
        .find(|hash| !hash.is_empty() && !before_hashes.contains(hash))
        .or_else(|| {
            torrents
                .iter()
                .find(|torrent| {
                    let torrent_name = normalize_title_match(&torrent.name);
                    expected.contains(&torrent_name)
                })
                .map(|torrent| normalize_hash(&torrent.hash))
        })
}

fn build_tags(config: &QbittorrentConfig, request: &PluginDownloadClientAddRequest) -> Vec<String> {
    let mut tags = config.static_tags.clone();
    if config.add_title_tags {
        // Copied verbatim, like Sonarr's "Add series tags"; qBittorrent's tag
        // list is comma-separated, so a comma cannot survive inside a tag.
        tags.extend(request.title.tags.iter().map(|tag| tag.replace(',', "")));
    }
    if matches!(config.routing_mode, RoutingMode::Tag)
        && let Some(isolation) = request.routing.isolation_value.as_deref()
    {
        tags.push(sanitize_tag_fragment(isolation));
    }
    dedupe(tags)
}

fn request_paused(config: &QbittorrentConfig, request: &PluginDownloadClientAddRequest) -> bool {
    match request
        .torrent
        .as_ref()
        .and_then(|torrent| torrent.initial_state)
    {
        Some(PluginTorrentInitialState::Paused | PluginTorrentInitialState::Stopped) => true,
        Some(PluginTorrentInitialState::Started) => false,
        Some(PluginTorrentInitialState::Default) | None => config.start_paused,
    }
}

fn request_force_start(
    config: &QbittorrentConfig,
    request: &PluginDownloadClientAddRequest,
) -> bool {
    request
        .torrent
        .as_ref()
        .and_then(|torrent| torrent.force_start)
        .unwrap_or(config.force_start)
}

fn request_skip_checking(
    config: &QbittorrentConfig,
    request: &PluginDownloadClientAddRequest,
) -> bool {
    request
        .torrent
        .as_ref()
        .and_then(|torrent| torrent.skip_checking)
        .unwrap_or(config.skip_checking)
}

fn request_auto_tmm(
    config: &QbittorrentConfig,
    request: &PluginDownloadClientAddRequest,
    fallback: bool,
) -> bool {
    request
        .torrent
        .as_ref()
        .and_then(|torrent| torrent.auto_management)
        .unwrap_or_else(|| {
            if request.routing.download_directory.is_some() {
                false
            } else {
                fallback && config.auto_tmm
            }
        })
}

fn request_sequential_download(request: &PluginDownloadClientAddRequest) -> bool {
    request
        .torrent
        .as_ref()
        .and_then(|torrent| torrent.sequential_download)
        .unwrap_or(false)
}

fn request_first_last_piece_prio(request: &PluginDownloadClientAddRequest) -> bool {
    request
        .torrent
        .as_ref()
        .and_then(|torrent| torrent.first_last_piece_priority)
        .unwrap_or(false)
}

fn request_content_layout(request: &PluginDownloadClientAddRequest) -> Option<String> {
    match request
        .torrent
        .as_ref()
        .and_then(|torrent| torrent.content_layout)
    {
        Some(PluginTorrentContentLayout::Original) => Some("Original".to_string()),
        Some(PluginTorrentContentLayout::Subfolder) => Some("Subfolder".to_string()),
        Some(PluginTorrentContentLayout::NoSubfolder) => Some("NoSubfolder".to_string()),
        Some(PluginTorrentContentLayout::Default) | None => None,
    }
}

fn apply_post_import_isolation(
    config: &QbittorrentConfig,
    hash: &str,
    request: &PluginDownloadClientMarkImportedRequest,
) -> Result<(), Error> {
    let Some(target) = request
        .post_import_isolation
        .iter()
        .find(|entry| {
            matches!(
                (config.routing_mode, entry.mode),
                (RoutingMode::Category, DownloadIsolationMode::Category)
                    | (RoutingMode::Tag, DownloadIsolationMode::Tag)
                    | (RoutingMode::Tag, DownloadIsolationMode::Label)
            )
        })
        .map(|entry| entry.value.trim())
        .filter(|value| !value.is_empty())
    else {
        return Ok(());
    };

    match config.routing_mode {
        RoutingMode::Category => post_form(
            config,
            "/torrents/setCategory",
            &[
                ("hashes".to_string(), hash.to_string()),
                ("category".to_string(), target.to_string()),
            ],
        ),
        RoutingMode::Tag => post_form(
            config,
            "/torrents/addTags",
            &[
                ("hashes".to_string(), hash.to_string()),
                ("tags".to_string(), target.to_string()),
            ],
        ),
    }
}

fn category_for_add(
    config: &QbittorrentConfig,
    request: &PluginDownloadClientAddRequest,
) -> Option<String> {
    if matches!(config.routing_mode, RoutingMode::Category) {
        return normalize_non_empty(request.routing.isolation_value.clone());
    }
    None
}

fn tags_to_csv(tags: &[String]) -> Option<String> {
    if tags.is_empty() {
        None
    } else {
        Some(tags.join(","))
    }
}

fn maybe_push_field(fields: &mut Vec<(String, String)>, key: &str, value: Option<String>) {
    if let Some(value) = value {
        fields.push((key.to_string(), value));
    }
}

fn float_to_string(value: f64) -> String {
    let mut text = format!("{value:.4}");
    while text.contains('.') && text.ends_with('0') {
        text.pop();
    }
    if text.ends_with('.') {
        text.pop();
    }
    text
}

fn seconds_to_minutes(seconds: i64) -> Option<i64> {
    if seconds <= 0 {
        None
    } else {
        Some((seconds + 59) / 60)
    }
}

/// qBittorrent ignores unknown add parameters. Send both names for renamed
/// fields so 4.x, 5.0–5.2 and 5.3+ receive the same options without a version
/// probe: 5.0 renamed `paused` to `stopped`, and 5.3 renamed `skip_checking`
/// to `seedMode`. `forced` is the add parameter; `forceStart` is not.
/// Explicit false values override the server's add defaults too.
fn add_boolean_fields(
    auto_tmm: bool,
    paused: bool,
    skip_checking: bool,
    force_start: bool,
) -> Vec<(String, String)> {
    [
        ("autoTMM", auto_tmm),
        ("paused", paused),
        ("stopped", paused),
        ("skip_checking", skip_checking),
        ("seedMode", skip_checking),
        ("forced", force_start),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_string(), value.to_string()))
    .collect()
}

const MULTIPART_BOUNDARY: &str = "----scryer-qbittorrent-boundary";

/// The boundary for an add: neither the torrent nor a text Scryer was given
/// holds it, so none of them can add a field of its own.
fn add_multipart_boundary(
    file_name: &str,
    options: &AddOptions,
    torrent: &Payload,
) -> Result<String, PayloadError> {
    let texts = [
        Some(file_name),
        options.savepath.as_deref(),
        options.category.as_deref(),
        options.tags.as_deref(),
    ];
    let texts = texts.into_iter().flatten().collect::<Vec<_>>();
    free_boundary(MULTIPART_BOUNDARY, &texts, torrent)
}

/// The whole request body, with a place for the torrent.
fn build_add_multipart_body(boundary: &str, file_name: &str, options: AddOptions) -> PayloadBody {
    let mut body = Vec::new();
    let ratio_limit = options.ratio_limit.map(float_to_string);
    let seeding_time_limit_minutes = options
        .seeding_time_limit_minutes
        .map(|value| value.to_string());

    append_multipart_text(&mut body, boundary, "savepath", options.savepath.as_deref());
    append_multipart_text(&mut body, boundary, "category", options.category.as_deref());
    append_multipart_text(&mut body, boundary, "tags", options.tags.as_deref());
    append_multipart_text(&mut body, boundary, "ratioLimit", ratio_limit.as_deref());
    append_multipart_text(
        &mut body,
        boundary,
        "seedingTimeLimit",
        seeding_time_limit_minutes.as_deref(),
    );
    for (key, value) in add_boolean_fields(
        options.auto_tmm,
        options.paused,
        options.skip_checking,
        options.force_start,
    ) {
        append_multipart_text(&mut body, boundary, &key, Some(&value));
    }
    append_multipart_text(
        &mut body,
        boundary,
        "stopCondition",
        options.stop_condition.as_deref(),
    );
    append_multipart_text(
        &mut body,
        boundary,
        "contentLayout",
        options.content_layout.as_deref(),
    );
    if options.sequential_download {
        append_multipart_text(&mut body, boundary, "sequentialDownload", Some("true"));
    }
    if options.first_last_piece_prio {
        append_multipart_text(&mut body, boundary, "firstLastPiecePrio", Some("true"));
    }

    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        format!(
            "Content-Disposition: form-data; name=\"torrents\"; filename=\"{}\"\r\n",
            quotable(file_name)
        )
        .as_bytes(),
    );
    body.extend_from_slice(b"Content-Type: application/x-bittorrent\r\n\r\n");
    PayloadBody::new()
        .bytes(body)
        .payload()
        .bytes(format!("\r\n--{boundary}--\r\n"))
}

fn append_multipart_text(body: &mut Vec<u8>, boundary: &str, key: &str, value: Option<&str>) {
    if let Some(value) = value.filter(|value| !value.is_empty()) {
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            format!("Content-Disposition: form-data; name=\"{}\"\r\n\r\n", key).as_bytes(),
        );
        body.extend_from_slice(value.as_bytes());
        body.extend_from_slice(b"\r\n");
    }
}

/// `value` without what would end a quoted header value or its line.
fn quotable(value: &str) -> String {
    value.replace(|ch: char| ch == '"' || ch.is_control(), "")
}

fn form_encode(fields: &[(String, String)]) -> String {
    fields
        .iter()
        .map(|(key, value)| format!("{}={}", url_encode(key), url_encode(value)))
        .collect::<Vec<_>>()
        .join("&")
}

fn url_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{:02X}", byte)),
        }
    }
    out
}

/// The info hashes the grab is known to have: a v1 hash (40 hex) and/or a v2
/// hash (64 hex). Once known, it is authoritative after an add.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ExpectedIdentity {
    v1: Option<String>,
    v2: Option<String>,
}

impl ExpectedIdentity {
    fn known(self) -> Option<Self> {
        (self.v1.is_some() || self.v2.is_some()).then_some(self)
    }

    fn fill_from(&mut self, other: ExpectedIdentity) {
        self.v1 = self.v1.take().or(other.v1);
        self.v2 = self.v2.take().or(other.v2);
    }

    fn matches(&self, torrent: &QbTorrent) -> bool {
        let hash = normalize_hash(&torrent.hash);
        let v1_matches = self
            .v1
            .as_deref()
            .is_some_and(|v1| v1 == hash || v1 == normalize_hash(&torrent.infohash_v1));
        // The truncated hash decides only where qBittorrent names no full one:
        // a listed v2 hash has to match whole, and a torrent listed with just a
        // v1 hash has no v2 hash its id could be cut from.
        let listed_v2 = normalize_hash(&torrent.infohash_v2);
        let v2_matches = self.v2.as_deref().is_some_and(|v2| {
            if listed_v2.is_empty() {
                torrent.infohash_v1.is_empty() && v2[..40] == hash
            } else {
                v2 == listed_v2
            }
        });
        v1_matches || v2_matches
    }

    /// The BEP 52 20-byte truncation of the v2 hash. qBittorrent's torrent id
    /// is libtorrent's `info_hash_t::get_best()`: this whenever the torrent
    /// has a v2 hash (hybrid included), otherwise the v1 hash.
    fn truncated_v2(&self) -> Option<String> {
        self.v2.as_ref().map(|v2| v2[..40].to_string())
    }

    /// The id to report when the torrent never showed up in the listing:
    /// the id qBittorrent gives it.
    fn fallback_hash(&self) -> Option<String> {
        self.truncated_v2().or_else(|| self.v1.clone())
    }
}

/// Only well-formed v1/v2 info hashes are kept, since a known identity is
/// authoritative and replaces name/timing discovery after an add.
///
/// What is submitted says which torrent it is. The release's hashes are an
/// indexer's claim about it: they count only where the torrent or the magnet
/// names no hash, and never beside one it does name, which a claim could
/// contradict.
fn derive_expected_identity(
    request: &PluginDownloadClientAddRequest,
    torrent: Option<&Payload>,
) -> Result<Option<ExpectedIdentity>, PayloadError> {
    let submitted = match torrent {
        Some(torrent) => compute_torrent_identity(torrent)?,
        None => submitted_link(request)
            .map(parse_magnet_identity)
            .unwrap_or_default(),
    };
    if let Some(identity) = submitted.known() {
        return Ok(Some(identity));
    }
    let mut identity = ExpectedIdentity {
        v1: [
            &request.release.info_hash_v1,
            &request.release.info_hash_hint,
        ]
        .into_iter()
        .find_map(|value| value.as_deref().and_then(well_formed_v1_hash)),
        v2: request
            .release
            .info_hash_v2
            .as_deref()
            .and_then(well_formed_v2_hash),
    };
    if let Some(magnet) = request.source.magnet_uri.as_deref() {
        identity.fill_from(parse_magnet_identity(magnet));
    }
    Ok(identity.known())
}

fn parse_magnet_identity(uri: &str) -> ExpectedIdentity {
    let mut identity = ExpectedIdentity::default();
    let Some(query) = uri.strip_prefix("magnet:?") else {
        return identity;
    };
    for value in query.split('&').filter_map(|part| part.strip_prefix("xt=")) {
        if let Some(urn) = value.strip_prefix("urn:btih:") {
            let urn = percent_decode(urn);
            if identity.v1.is_none() {
                identity.v1 = well_formed_v1_hash(&urn).or_else(|| decode_base32_btih(urn.trim()));
            }
        } else if let Some(urn) = value.strip_prefix("urn:btmh:") {
            // Only a sha2-256 multihash (0x12, 32 bytes) is a v2 info hash.
            let urn = percent_decode(urn);
            if identity.v2.is_none() {
                identity.v2 = urn
                    .trim()
                    .strip_prefix("1220")
                    .and_then(well_formed_v2_hash);
            }
        }
    }
    identity
}

fn well_formed_v1_hash(value: &str) -> Option<String> {
    well_formed_hex(value, 40)
}

fn well_formed_v2_hash(value: &str) -> Option<String> {
    well_formed_hex(value, 64)
}

fn well_formed_hex(value: &str, len: usize) -> Option<String> {
    let value = value.trim();
    (value.len() == len && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| value.to_ascii_lowercase())
}

/// Decodes the 32-character base32 (RFC 4648) btih form allowed by BEP 9.
fn decode_base32_btih(value: &str) -> Option<String> {
    if value.len() != 32 {
        return None;
    }
    let mut bytes = Vec::with_capacity(20);
    let mut buffer = 0u32;
    let mut bits = 0u32;
    for byte in value.bytes() {
        let digit = match byte.to_ascii_uppercase() {
            upper @ b'A'..=b'Z' => upper - b'A',
            digit @ b'2'..=b'7' => digit - b'2' + 26,
            _ => return None,
        };
        buffer = (buffer << 5) | u32::from(digit);
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            bytes.push((buffer >> bits) as u8);
            buffer &= (1 << bits) - 1;
        }
    }
    Some(to_lower_hex(&bytes))
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0usize;
    while idx < bytes.len() {
        if bytes[idx] == b'%'
            && idx + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[idx + 1..idx + 3])
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            out.push(byte);
            idx += 3;
            continue;
        }
        out.push(bytes[idx]);
        idx += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

/// A v1 hash (SHA-1 of the info dict) exists when the info dict has `pieces`;
/// a v2 hash (SHA-256 of the info dict) when it has `meta version` 2 (BEP 52).
/// A hybrid torrent has both, and a file that is no torrent neither.
fn compute_torrent_identity(torrent: &Payload) -> Result<ExpectedIdentity, PayloadError> {
    let Some(info) = torrent.bencoded_value(&["info"])? else {
        return Ok(ExpectedIdentity::default());
    };
    let mut v1 = torrent
        .bencoded_value(&["info", "pieces"])?
        .map(|_| Sha1::new());
    let mut v2 = has_meta_version_2(torrent)?.then(<Sha256 as sha2::Digest>::new);
    if v1.is_some() || v2.is_some() {
        for chunk in torrent.chunks_in(info) {
            let chunk = chunk?;
            if let Some(hasher) = &mut v1 {
                hasher.update(&chunk);
            }
            if let Some(hasher) = &mut v2 {
                sha2::Digest::update(hasher, &chunk);
            }
        }
    }
    Ok(ExpectedIdentity {
        v1: v1.map(|hasher| to_lower_hex(&hasher.finalize())),
        v2: v2.map(|hasher| to_lower_hex(&sha2::Digest::finalize(hasher))),
    })
}

fn has_meta_version_2(torrent: &Payload) -> Result<bool, PayloadError> {
    const VERSION_2: &[u8] = b"i2e";
    match torrent.bencoded_value(&["info", "meta version"])? {
        Some(version) if version.end - version.start == VERSION_2.len() as u64 => {
            Ok(torrent.read(version.start, VERSION_2.len())? == VERSION_2)
        }
        _ => Ok(false),
    }
}

fn to_lower_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(nibble_to_hex(byte >> 4));
        out.push(nibble_to_hex(byte & 0x0f));
    }
    out
}

fn nibble_to_hex(value: u8) -> char {
    match value {
        0..=9 => (b'0' + value) as char,
        10..=15 => (b'a' + (value - 10)) as char,
        _ => '0',
    }
}

/// Whether the torrent has satisfied a seeding obligation the client itself enforces.
///
/// `Unknown` means qBittorrent exposes no usable limit for this torrent (no per-torrent
/// limit and no enabled global limit, or the value the limit is compared against is not
/// present in the API response). Callers must map `Unknown` to `can_remove: None` so that
/// Scryer-side (Tier B) goal evaluation decides instead of the plugin guessing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SeedLimitState {
    Met,
    Unmet,
    Unknown,
}

fn combine_seed_limit_states(states: &[SeedLimitState]) -> SeedLimitState {
    if states.contains(&SeedLimitState::Met) {
        SeedLimitState::Met
    } else if states.contains(&SeedLimitState::Unmet) {
        SeedLimitState::Unmet
    } else {
        SeedLimitState::Unknown
    }
}

/// Resolves a qBittorrent two-level limit: a per-torrent value `>= 0` wins, `-2` defers to
/// the global value when the matching global toggle is enabled, and `-1` (or a disabled
/// global) means "no limit".
fn resolve_effective_limit<T: PartialOrd + Copy>(
    per_torrent: Option<T>,
    defer_sentinel: T,
    zero: T,
    global_enabled: Option<bool>,
    global_value: Option<T>,
) -> Option<T> {
    match per_torrent {
        Some(value) if value >= zero => Some(value),
        Some(value) if value == defer_sentinel => {
            if global_enabled.unwrap_or(false) {
                global_value
            } else {
                None
            }
        }
        Some(_) => None,
        // Field absent from this qBittorrent build: qBittorrent's own default is "use global".
        None => {
            if global_enabled.unwrap_or(false) {
                global_value
            } else {
                None
            }
        }
    }
}

fn ratio_limit_state(torrent: &QbTorrent, preferences: Option<&QbPreferences>) -> SeedLimitState {
    let Some(limit) = resolve_effective_limit(
        torrent.ratio_limit,
        -2.0_f64,
        0.0_f64,
        preferences.and_then(|prefs| prefs.max_ratio_enabled),
        preferences.and_then(|prefs| prefs.max_ratio),
    ) else {
        return SeedLimitState::Unknown;
    };
    if !limit.is_finite() {
        return SeedLimitState::Unknown;
    }
    match torrent.ratio.filter(|value| value.is_finite()) {
        // qBittorrent's own tolerance (see Sonarr QBittorrent.HasReachedSeedLimit).
        Some(ratio) if limit - ratio <= 0.001 => SeedLimitState::Met,
        Some(_) => SeedLimitState::Unmet,
        None => SeedLimitState::Unknown,
    }
}

fn seeding_time_limit_state(
    torrent: &QbTorrent,
    preferences: Option<&QbPreferences>,
) -> SeedLimitState {
    let Some(limit_minutes) = resolve_effective_limit(
        torrent.seeding_time_limit,
        -2_i64,
        0_i64,
        preferences.and_then(|prefs| prefs.max_seeding_time_enabled),
        preferences.and_then(|prefs| prefs.max_seeding_time),
    ) else {
        return SeedLimitState::Unknown;
    };
    // `seeding_time` is present on the `torrents/info` payload since qBittorrent 4.4; on
    // older builds the axis is simply unknowable from the list call and we refuse to guess
    // rather than fanning out a per-torrent properties request on every poll.
    match torrent.seeding_time {
        Some(seconds) if seconds >= limit_minutes.saturating_mul(60) => SeedLimitState::Met,
        Some(_) => SeedLimitState::Unmet,
        None => SeedLimitState::Unknown,
    }
}

fn inactive_seeding_time_limit_state(
    torrent: &QbTorrent,
    preferences: Option<&QbPreferences>,
    now_unix_seconds: i64,
) -> SeedLimitState {
    let Some(limit_minutes) = resolve_effective_limit(
        torrent.inactive_seeding_time_limit,
        -2_i64,
        0_i64,
        preferences.and_then(|prefs| prefs.max_inactive_seeding_time_enabled),
        preferences.and_then(|prefs| prefs.max_inactive_seeding_time),
    ) else {
        return SeedLimitState::Unknown;
    };
    match torrent.last_activity.filter(|value| *value > 0) {
        Some(last_activity)
            if now_unix_seconds.saturating_sub(last_activity)
                > limit_minutes.saturating_mul(60) =>
        {
            SeedLimitState::Met
        }
        Some(_) => SeedLimitState::Unmet,
        None => SeedLimitState::Unknown,
    }
}

fn seed_limit_state(
    torrent: &QbTorrent,
    preferences: Option<&QbPreferences>,
    now_unix_seconds: i64,
) -> SeedLimitState {
    combine_seed_limit_states(&[
        ratio_limit_state(torrent, preferences),
        seeding_time_limit_state(torrent, preferences),
        inactive_seeding_time_limit_state(torrent, preferences, now_unix_seconds),
    ])
}

/// qBittorrent's "the client stopped this torrent after it finished downloading" states.
/// qBittorrent 5 renamed `pausedUP` to `stoppedUP`; both are accepted.
fn is_finished_seeding_state(state: &str) -> bool {
    matches!(
        state.trim().to_ascii_lowercase().as_str(),
        "pausedup" | "stoppedup"
    )
}

/// Honest `can_remove` for a qBittorrent torrent.
///
/// * `Some(true)` — qBittorrent stopped the torrent after download and one of its own
///   seeding limits is satisfied.
/// * `Some(false)` — the torrent is not finished, or a limit exists and is provably unmet.
/// * `None` — qBittorrent enforces no limit here (or a limit value is unavailable), so the
///   plugin cannot know; Scryer-side goal evaluation must decide.
fn derive_can_remove(
    torrent: &QbTorrent,
    preferences: Option<&QbPreferences>,
    now_unix_seconds: i64,
) -> Option<bool> {
    if !is_completed_state(&torrent.state) {
        return Some(false);
    }
    match seed_limit_state(torrent, preferences, now_unix_seconds) {
        SeedLimitState::Met if is_finished_seeding_state(&torrent.state) => Some(true),
        // Limit satisfied but qBittorrent has not stopped the torrent yet; do not pre-empt it.
        SeedLimitState::Met => None,
        SeedLimitState::Unmet => Some(false),
        SeedLimitState::Unknown => None,
    }
}

fn torrent_to_item_with_preferences(
    torrent: QbTorrent,
    preferences: Option<&QbPreferences>,
) -> PluginDownloadItem {
    let state = map_state(&torrent.state);
    let category = normalize_non_empty(torrent.category.clone());
    let remote_output_path = preferred_content_path(&torrent);
    let content_paths = remote_output_path.clone().into_iter().collect::<Vec<_>>();
    let progress_percent = torrent
        .progress
        .map(|value| (value * 100.0).round().clamp(0.0, 100.0) as u8)
        .or_else(|| {
            if is_completed_state(&torrent.state) {
                Some(100)
            } else {
                None
            }
        });
    let raw_state = normalize_non_empty(Some(torrent.state.clone()));
    let can_remove = derive_can_remove(&torrent, preferences, now_unix_seconds());
    let can_move_files = Some(is_completed_state(&torrent.state));
    PluginDownloadItem {
        client_item_id: normalize_hash(&torrent.hash),
        download_id: None,
        info_hash: Some(normalize_hash(&torrent.hash)),
        title: torrent.name,
        state,
        message: state_message(&torrent.state),
        category,
        remote_output_path,
        torrent: Some(PluginTorrentItem {
            info_hash_v1: Some(normalize_hash(&torrent.hash)),
            info_hash_v2: None,
            client_native_id: Some(torrent.hash.clone()),
            tags: parse_csv(torrent.tags.as_deref().unwrap_or_default()),
            labels: Vec::new(),
            categories: torrent.category.iter().cloned().collect(),
            views: Vec::new(),
            save_path: normalize_non_empty(torrent.save_path.clone()),
            content_paths,
            uploaded_bytes: positive_i64(torrent.uploaded),
            downloaded_bytes: positive_i64(torrent.downloaded),
            upload_rate_bytes_per_second: positive_i64(torrent.upspeed),
            download_rate_bytes_per_second: positive_i64(torrent.dlspeed),
            seed_ratio: torrent
                .ratio
                .filter(|value| value.is_finite() && *value >= 0.0),
            seed_time_seconds: positive_i64(torrent.seeding_time),
            metadata_only: Some(false),
            is_encrypted: None,
            is_private: torrent.private,
            raw_status: raw_state.clone(),
            status_reason: state_message(&torrent.state),
        }),
        total_size_bytes: torrent.total_size.or(torrent.size),
        remaining_size_bytes: torrent.amount_left,
        eta_seconds: positive_i64(torrent.eta),
        progress_percent,
        can_move_files,
        can_remove,
        removed: Some(false),
        raw_state,
        completed_at: unix_to_rfc3339(torrent.completion_on),
        added_at: unix_to_rfc3339(torrent.added_on),
        http: None,
    }
}

fn torrent_to_completed_download(torrent: QbTorrent) -> Option<PluginCompletedDownload> {
    let hash = normalize_hash(&torrent.hash);
    if hash.is_empty() {
        return None;
    }
    let dest_dir = derive_completed_dest_dir(&torrent)?;
    let content_paths = preferred_content_path(&torrent)
        .into_iter()
        .collect::<Vec<_>>();
    let output_kind = match content_paths.first() {
        Some(path) if path_looks_like_file(path) => PluginDownloadOutputKind::File,
        Some(_) => PluginDownloadOutputKind::Directory,
        None => PluginDownloadOutputKind::Unknown,
    };
    Some(PluginCompletedDownload {
        client_item_id: hash.clone(),
        download_id: None,
        info_hash: Some(hash),
        name: torrent.name.clone(),
        release_name: None,
        dest_dir,
        category: normalize_non_empty(torrent.category.clone()),
        output_kind: Some(output_kind),
        content_paths,
        size_bytes: torrent.total_size.or(torrent.size),
        completed_at: unix_to_rfc3339(torrent.completion_on),
        // Client labels are not identity evidence. The host restores title/facet
        // metadata from its durable submission and tracked download records.
        parameters: Vec::new(),
        subtitle_paths: Vec::new(),
    })
}

/// Tags earlier plugin versions wrote on their own: `scryer-title-<uuid>`,
/// prefixed title tags (`scryer-tag-*`) and category-routing markers.
fn is_legacy_title_tag(tag: &str) -> bool {
    if tag.starts_with("scryer-tag-") || tag.starts_with("scryer:routing-category:") {
        return true;
    }
    let Some(id) = tag.strip_prefix("scryer-title-") else {
        return false;
    };
    id.len() == 36
        && id.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

fn legacy_title_tags_to_remove(
    tags: Vec<String>,
    config: &QbittorrentConfig,
    scope: Option<&PluginDownloadFeedbackScope>,
) -> Vec<String> {
    tags.into_iter()
        .filter(|tag| {
            is_legacy_title_tag(tag)
                // Explicit operator labels/routing values override our legacy convention.
                && !config.static_tags.iter().any(|value| value.eq_ignore_ascii_case(tag))
                && !config.imported_tag.eq_ignore_ascii_case(tag)
                && !scope.is_some_and(|scope| scope.categories.iter().any(|value| value.eq_ignore_ascii_case(tag)))
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn migrate_legacy_title_tags(
    config: &QbittorrentConfig,
    scope: Option<&PluginDownloadFeedbackScope>,
    now: i64,
) -> Result<(), Error> {
    // State survives component invocations, not necessarily host restarts. The
    // migration is idempotent and revisits tags left by older plugin instances.
    let key = format!("qbittorrent.title-tag-migration.v2:{}", config.api_root);
    if var::get::<i64>(&key)?.is_some_and(|next| now < next) {
        return Ok(());
    }
    // Throttle failures as well as successes; never mark a failed pass complete.
    var::set(&key, now.saturating_add(60))?;
    let tags: Vec<String> = get_json(config, "/torrents/tags")?;
    let candidates = legacy_title_tags_to_remove(tags, config, scope);
    // Bound the work added to a poll even for a very large historical backlog.
    // Successful deletions disappear from the next inventory; partial progress
    // and failed batches are both safe to retry.
    for batch in candidates.chunks(100).take(3) {
        // This removes definitions, including attachments to live torrents. No
        // torrent or payload is removed, and none of these tags is read as identity.
        post_form(
            config,
            "/torrents/deleteTags",
            &[("tags".to_string(), batch.join(","))],
        )?;
    }
    if candidates.len() <= 300 {
        var::set(&key, now.saturating_add(3600))?;
    }
    if !candidates.is_empty() {
        eprintln!(
            "event=qbittorrent_title_tag_migration removed={} remaining={}",
            candidates.len().min(300),
            candidates.len().saturating_sub(300)
        );
    }
    Ok(())
}

fn parse_csv(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
        .collect()
}

fn dedupe(values: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for value in values {
        let normalized = value.trim().to_ascii_lowercase();
        if !normalized.is_empty() && seen.insert(normalized) {
            out.push(value.trim().to_string());
        }
    }
    out
}

fn sanitize_tag_fragment(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, ':' | '-' | '_' | '.') {
            out.push(ch.to_ascii_lowercase());
        } else if ch.is_whitespace() || matches!(ch, '/' | '\\') {
            out.push('-');
        }
    }
    out.trim_matches('-').to_string()
}

fn normalize_non_empty(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn normalize_hash(value: &str) -> String {
    value
        .trim()
        .chars()
        .filter(|ch| ch.is_ascii_hexdigit())
        .collect::<String>()
        .to_ascii_lowercase()
}

fn normalize_title_match(value: &str) -> String {
    value
        .chars()
        .flat_map(char::to_lowercase)
        .map(|ch| if ch.is_alphanumeric() { ch } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn derive_torrent_filename(source_title: Option<&str>, title_name: &str) -> String {
    let candidate = source_title
        .and_then(|value| normalize_non_empty(Some(value.to_string())))
        .unwrap_or_else(|| title_name.to_string());
    if candidate.to_ascii_lowercase().ends_with(".torrent") {
        candidate
    } else {
        format!("{candidate}.torrent")
    }
}

fn derive_completed_dest_dir(torrent: &QbTorrent) -> Option<String> {
    let content_path = normalize_non_empty(torrent.content_path.clone());
    let save_path = normalize_non_empty(torrent.save_path.clone());
    match (content_path, save_path) {
        (Some(content_path), Some(save_path)) if content_path == save_path => None,
        (Some(content_path), _) => Some(content_path),
        (None, save_path) => save_path,
    }
}

/// Detect whether a qBittorrent content_path points to a single file (as
/// opposed to a directory created for a multi-file torrent).
///
/// Scene release names like `Show.S01E02.2160p.WEB.h265-GROUP` are full of
/// dots but are directories, so we check for a *known media file extension*
/// rather than just "contains a dot".
fn path_looks_like_file(path: &str) -> bool {
    const FILE_EXTENSIONS: &[&str] = &[
        // video
        "mkv", "mp4", "avi", "wmv", "mov", "m4v", "ts", "m2ts", "webm", "flv", "ogv",
        // archive
        "rar", "zip", "7z", // audio (for music torrents)
        "flac", "mp3", "ogg", "wav", "aac", "m4a", // subtitle
        "srt", "ass", "ssa", "sub", "idx", "sup",
        // other single-file types qBittorrent may report
        "iso", "img", "nzb", "torrent",
    ];
    let trimmed = path.trim_end_matches('/');
    let last_segment = match trimmed.rsplit('/').next() {
        Some(s) => s,
        None => return false,
    };
    // Extract extension after the *last* dot
    let ext = match last_segment.rsplit('.').next() {
        Some(e) => e,
        None => return false,
    };
    // Must actually have a dot (rsplit returns the whole string if no dot)
    if ext == last_segment {
        return false;
    }
    FILE_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str())
}

fn preferred_content_path(torrent: &QbTorrent) -> Option<String> {
    normalize_non_empty(torrent.content_path.clone())
        .or_else(|| normalize_non_empty(torrent.save_path.clone()))
}

fn positive_i64(value: Option<i64>) -> Option<i64> {
    value.filter(|value| *value >= 0)
}

fn unix_to_rfc3339(value: Option<i64>) -> Option<String> {
    let value = value?;
    if value <= 0 {
        return None;
    }
    Some(format_unix_timestamp(value))
}

fn format_unix_timestamp(value: i64) -> String {
    chrono_like_rfc3339(value)
}

fn chrono_like_rfc3339(timestamp: i64) -> String {
    // qBittorrent timestamps are unix seconds.
    // Keep this implementation dependency-free for the plugin crate.
    let secs = timestamp;
    let days = secs.div_euclid(86_400);
    let seconds_of_day = secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = seconds_of_day / 3600;
    let minute = (seconds_of_day % 3600) / 60;
    let second = seconds_of_day % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

fn civil_from_days(days_since_epoch: i64) -> (i64, i64, i64) {
    let z = days_since_epoch + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (year, m, d)
}

fn map_state(state: &str) -> DownloadItemState {
    match state.trim().to_ascii_lowercase().as_str() {
        "queueddl" => DownloadItemState::Queued,
        // qBittorrent 5 renamed `pausedDL` to `stoppedDL`.
        "pauseddl" | "stoppeddl" => DownloadItemState::Paused,
        "metadl" | "forcedmetadl" | "stalleddl" | "forceddl" | "downloading" | "allocating" => {
            DownloadItemState::Downloading
        }
        "checkingup" | "checkingdl" | "checkingresumedata" => DownloadItemState::Verifying,
        "moving" => DownloadItemState::ImportPending,
        // qBittorrent 5 renamed `pausedUP` to `stoppedUP`.
        "pausedup" | "stoppedup" | "queuedup" | "stalledup" | "uploading" | "forcedup" => {
            DownloadItemState::Completed
        }
        // qBittorrent uses these states for recoverable client-side conditions.
        // Keep the torrent visible for operator diagnosis instead of triggering
        // Scryer's failed-download cleanup flow.
        "error" | "missingfiles" => DownloadItemState::Warning,
        // `unknown` is qBittorrent's own "I could not determine this torrent's
        // state" answer, and anything unmatched is a state a newer qBittorrent
        // added. Neither is evidence of a failure, and neither should become a
        // queue row that is never cleaned up: keep polling, like Sonarr's
        // `default: // new status in API? default to downloading`
        // (Download/Clients/QBittorrent/QBittorrent.cs:350-355). `state_message`
        // carries the state string so the operator still sees what happened.
        _ => DownloadItemState::Downloading,
    }
}

fn now_unix_seconds() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or_default()
}

fn state_message(state: &str) -> Option<String> {
    let normalized = state.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "missingfiles" => Some("qBittorrent reports missing files".to_string()),
        "error" => Some("qBittorrent reports a torrent error".to_string()),
        "moving" => Some("qBittorrent is moving torrent files".to_string()),
        // Mirrors the state arms that `map_state` recognises; anything else is
        // an unknown or newly added qBittorrent state, reported as Downloading
        // with the raw state so the operator can see it.
        "queueddl" | "pauseddl" | "stoppeddl" | "metadl" | "forcedmetadl" | "stalleddl"
        | "forceddl" | "downloading" | "allocating" | "checkingup" | "checkingdl"
        | "checkingresumedata" | "pausedup" | "stoppedup" | "queuedup" | "stalledup"
        | "uploading" | "forcedup" => None,
        "" => Some("qBittorrent reported no torrent state".to_string()),
        other => Some(format!("Unknown qBittorrent download state: {other}")),
    }
}

fn is_completed_state(state: &str) -> bool {
    matches!(
        state.trim().to_ascii_lowercase().as_str(),
        "pausedup" | "stoppedup" | "queuedup" | "stalledup" | "uploading" | "forcedup"
    )
}

fn create_tag_if_missing(config: &QbittorrentConfig, tag: &str) -> Result<(), Error> {
    if tag.trim().is_empty() {
        return Ok(());
    }
    post_form(
        config,
        "/torrents/createTags",
        &[("tags".to_string(), tag.to_string())],
    )
}

fn is_localhost_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    lower.contains("://localhost") || lower.contains("://127.0.0.1") || lower.contains("://[::1]")
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use scryer_plugin_pdk::payload::BodyPart;

    fn answer(status: u16, body: &str) -> Answer {
        Answer::new(status, &BTreeMap::new(), body.as_bytes().to_vec())
    }

    #[test]
    fn descriptor_is_download_client() {
        let value = serde_json::to_value(build_descriptor()).unwrap();
        assert_eq!(value["provider"]["kind"], "download_client");
        assert_eq!(value["provider"]["provider_type"], "qbittorrent");
        assert_eq!(value["provider"]["accepted_inputs"][0], "magnet_uri");
        assert_eq!(
            value["provider"]["capabilities"]["torrent"]["supported_sources"][1],
            "torrent_url"
        );
        assert_eq!(
            value["provider"]["capabilities"]["torrent"]["supports_post_import_isolation"],
            true
        );
        assert_eq!(
            value["provider"]["capabilities"]["category_scoped_feedback"],
            true
        );
        assert_eq!(
            value["provider"]["capabilities"]["mark_imported_non_destructive"],
            true
        );
    }

    #[test]
    fn a_category_scope_matches_without_regard_to_case() {
        let scope = PluginDownloadFeedbackScope {
            categories: vec!["Movies".to_string(), "TV / Anime".to_string()],
        };
        assert!(feedback_scope_allows(&scope, Some("movies")));
        assert!(!feedback_scope_allows(&scope, Some("music")));
    }

    #[test]
    fn tag_scoped_feedback_requires_a_matching_tag() {
        let scope = PluginDownloadFeedbackScope {
            categories: vec!["Movies".to_owned(), "TV / Anime".to_owned()],
        };

        assert!(feedback_scope_allows_tags(
            &scope,
            Some("scryer-origin,movies,other-tag")
        ));
        assert!(feedback_scope_allows_tags(&scope, Some("tv---anime")));
        assert!(!feedback_scope_allows_tags(&scope, Some("music,other-tag")));
        assert!(!feedback_scope_allows_tags(&scope, None));
        assert!(feedback_scope_allows_tags(
            &PluginDownloadFeedbackScope::default(),
            Some("music")
        ));
    }

    #[test]
    fn category_scoped_feedback_matches_the_torrent_category_only() {
        let config = test_config();
        let movies = PluginDownloadFeedbackScope {
            categories: vec!["Movies".to_owned()],
        };
        let television = PluginDownloadFeedbackScope {
            categories: vec!["Television".to_owned()],
        };
        let torrent = QbTorrent {
            category: Some("movies".to_owned()),
            tags: Some(format!("{IMPORTED_TAG_DEFAULT},user-label")),
            ..QbTorrent::default()
        };
        assert!(torrent_matches_feedback_scope(&config, &movies, &torrent));
        assert!(!torrent_matches_feedback_scope(
            &config,
            &television,
            &torrent
        ));

        // A routing marker left by an older plugin version no longer widens the scope.
        let elsewhere = QbTorrent {
            category: Some("scryer-imported".to_owned()),
            tags: Some("scryer:routing-category:movies".to_owned()),
            ..QbTorrent::default()
        };
        assert!(!torrent_matches_feedback_scope(
            &config, &movies, &elsewhere
        ));
    }

    #[test]
    fn category_routing_add_writes_no_scryer_tags() {
        let mut request = test_add_request(DownloadInputKind::MagnetUri);
        request.title.tags = vec!["favorites".to_string()];

        assert!(build_tags(&test_config(), &request).is_empty());
    }

    #[test]
    fn v11_add_request_fields_deserialize() {
        let json = r#"{
            "source":{
                "kind":"torrent_bytes",
                "torrent_bytes_base64":"dG9ycmVudA==",
                "torrent_url":"https://tracker.example/release.torrent",
                "torrent_file_name":"release.torrent",
                "torrent_content_type":"application/x-bittorrent"
            },
            "release":{
                "release_title":"Example",
                "info_hash_hint":"abcdef0123456789abcdef0123456789abcdef01",
                "info_hash_v1":"abcdef0123456789abcdef0123456789abcdef01"
            },
            "title":{
                "title_name":"Example",
                "media_facet":"series",
                "tags":[]
            },
            "routing":{
                "isolation_value":"series",
                "isolation":[{"mode":"category","value":"series"}],
                "post_import_isolation":[{"mode":"tag","value":"imported"}]
            },
            "torrent":{
                "source_preference":["torrent_bytes","torrent_url"],
                "sequential_download":true,
                "first_last_piece_priority":true,
                "content_layout":"subfolder",
                "skip_checking":true
            }
        }"#;

        let request: PluginDownloadClientAddRequest = serde_json::from_str(json).unwrap();
        assert_eq!(request.source.kind, DownloadInputKind::TorrentBytes);
        assert_eq!(
            request
                .torrent
                .as_ref()
                .and_then(|torrent| torrent.content_layout),
            Some(PluginTorrentContentLayout::Subfolder)
        );
        assert_eq!(request.routing.post_import_isolation.len(), 1);
    }

    #[test]
    fn magnet_hash_is_extracted() {
        let identity = parse_magnet_identity(
            "magnet:?xt=urn:btih:ABCDEF1234567890ABCDEF1234567890ABCDEF12&dn=Example",
        );
        assert_eq!(
            identity,
            v1_only("abcdef1234567890abcdef1234567890abcdef12")
        );
    }

    #[test]
    fn percent_decoder_handles_hex_sequences() {
        assert_eq!(percent_decode("Hello%20World"), "Hello World");
    }

    #[test]
    fn torrent_info_hash_is_computed_from_info_dict() {
        let torrent = b"d8:announce14:http://tracker4:infod6:lengthi12345e4:name8:test.txt12:piece lengthi262144e6:pieces20:12345678901234567890ee";
        let identity = compute_torrent_identity(&payload(torrent)).unwrap();
        assert_eq!(identity.v1.map(|hash| hash.len()), Some(40));
    }

    #[test]
    fn state_mapping_handles_completed_and_warning_states() {
        assert_eq!(map_state("pausedUP"), DownloadItemState::Completed);
        assert_eq!(map_state("moving"), DownloadItemState::ImportPending);
        assert_eq!(map_state("missingFiles"), DownloadItemState::Warning);
    }

    #[test]
    fn completed_dest_dir_uses_content_path_for_single_file() {
        let torrent = QbTorrent {
            name: "Movie".to_string(),
            save_path: Some("/downloads/movies".to_string()),
            content_path: Some("/downloads/movies/Movie.mkv".to_string()),
            ..QbTorrent::default()
        };
        assert_eq!(
            derive_completed_dest_dir(&torrent).as_deref(),
            Some("/downloads/movies/Movie.mkv")
        );
    }

    #[test]
    fn completed_dest_dir_falls_back_to_save_path_without_content_path() {
        let torrent = QbTorrent {
            name: "Movie".to_string(),
            save_path: Some("/downloads/movies".to_string()),
            content_path: None,
            ..QbTorrent::default()
        };
        assert_eq!(
            derive_completed_dest_dir(&torrent).as_deref(),
            Some("/downloads/movies")
        );
    }

    #[test]
    fn completed_dest_dir_rejects_content_path_equal_to_shared_save_path() {
        let torrent = QbTorrent {
            hash: "shared-root-pack".to_string(),
            name: "Show Season 1".to_string(),
            save_path: Some("/downloads/series".to_string()),
            content_path: Some("/downloads/series".to_string()),
            ..QbTorrent::default()
        };

        assert_eq!(derive_completed_dest_dir(&torrent), None);
        assert!(torrent_to_completed_download(torrent).is_none());
    }

    #[test]
    fn completed_dest_dir_uses_content_path_for_directory_torrent() {
        let torrent = QbTorrent {
            name: "Series".to_string(),
            save_path: Some("/downloads/tv".to_string()),
            content_path: Some("/downloads/tv/Series Season 01".to_string()),
            ..QbTorrent::default()
        };
        assert_eq!(
            derive_completed_dest_dir(&torrent).as_deref(),
            Some("/downloads/tv/Series Season 01")
        );
    }

    #[test]
    fn completed_dest_dir_uses_content_path_for_decypharr_release_folder() {
        let torrent = QbTorrent {
            name: "Harry.Potter.and.the.Prisoner.of.Azkaban.2004.BluRay.1080p.AV1.Opus-nAV1gator"
                .to_string(),
            save_path: Some("/mnt/symlinks/radarr".to_string()),
            content_path: Some(
                "/mnt/symlinks/radarr/Harry.Potter.and.the.Prisoner.of.Azkaban.2004.BluRay.1080p.AV1.Opus-nAV1gator"
                    .to_string(),
            ),
            ..QbTorrent::default()
        };
        assert_eq!(
            derive_completed_dest_dir(&torrent).as_deref(),
            Some(
                "/mnt/symlinks/radarr/Harry.Potter.and.the.Prisoner.of.Azkaban.2004.BluRay.1080p.AV1.Opus-nAV1gator"
            )
        );
    }

    fn feedback_torrent(hash: &str, completion_on: i64) -> QbTorrent {
        QbTorrent {
            hash: hash.to_string(),
            name: hash.to_string(),
            state: "pausedUP".to_string(),
            save_path: Some("/downloads".to_string()),
            content_path: Some(format!("/downloads/{hash}.mkv")),
            completion_on: Some(completion_on),
            ..QbTorrent::default()
        }
    }

    #[test]
    fn completed_queries_sort_by_completion_time() {
        assert_eq!(
            torrents_info_path(Some("completed"), true),
            "/torrents/info?sort=completion_on&reverse=true&filter=completed"
        );
        assert_eq!(
            torrents_info_path(Some("all"), false),
            "/torrents/info?sort=added_on&reverse=true&filter=all"
        );
    }

    #[test]
    fn completed_order_is_newest_first_and_deduplicates_hashes() {
        let mut tagged = feedback_torrent("aaaa", 100);
        tagged.tags = Some(IMPORTED_TAG_DEFAULT.to_string());
        let mut torrents = vec![
            tagged,
            feedback_torrent("bbbb", 90),
            feedback_torrent("BBBB", 80),
            QbTorrent {
                hash: "cccc".to_string(),
                name: "cccc".to_string(),
                state: "pausedUP".to_string(),
                save_path: Some("/downloads".to_string()),
                content_path: Some("/downloads/cccc.mkv".to_string()),
                ..QbTorrent::default()
            },
        ];

        sort_and_dedupe_completed_torrents(&mut torrents);

        // The imported-tagged torrent keeps its completion-time position instead of being demoted.
        assert_eq!(
            torrents
                .iter()
                .map(|torrent| normalize_hash(&torrent.hash))
                .collect::<Vec<_>>(),
            vec!["aaaa", "bbbb", "cccc"]
        );
    }

    #[test]
    fn recent_limit_is_applied_after_completed_conversion() {
        let mut torrents = vec![
            feedback_torrent("bbbb", 9),
            QbTorrent {
                hash: "cccc".to_string(),
                state: "pausedUP".to_string(),
                completion_on: Some(10),
                ..QbTorrent::default()
            },
        ];
        sort_and_dedupe_completed_torrents(&mut torrents);

        let (downloads, converted_count) =
            convert_completed_torrents(torrents, IMPORTED_TAG_DEFAULT, Some(1));

        assert_eq!(converted_count, 1);
        assert_eq!(downloads.len(), 1);
        assert_eq!(downloads[0].client_item_id, "bbbb");
    }

    #[test]
    fn imported_tag_never_reorders_or_drops_a_500_torrent_backlog() {
        let backlog = |imported: &HashSet<String>| {
            let mut torrents = (0..500)
                .map(|index| {
                    let mut torrent = feedback_torrent(&format!("{index:040x}"), 10_000 - index);
                    if imported.contains(&normalize_hash(&torrent.hash)) {
                        torrent.tags = Some(IMPORTED_TAG_DEFAULT.to_string());
                    }
                    torrent
                })
                .collect::<Vec<_>>();
            sort_and_dedupe_completed_torrents(&mut torrents);
            torrents
        };
        let hashes = |torrents: &[QbTorrent]| {
            torrents
                .iter()
                .map(|torrent| normalize_hash(&torrent.hash))
                .collect::<Vec<_>>()
        };

        let baseline = hashes(&backlog(&HashSet::new()));
        let first_batch = baseline.iter().take(300).cloned().collect::<HashSet<_>>();
        assert_eq!(first_batch.len(), 300);

        // Tagging 300 of the 500 as imported changes neither membership nor order: the client
        // still holds every one of them, so the listing still reports every one of them.
        let tagged = backlog(&first_batch);
        assert_eq!(hashes(&tagged), baseline);
        let (downloads, _) = convert_completed_torrents(tagged, IMPORTED_TAG_DEFAULT, None);
        assert_eq!(downloads.len(), 500);

        // A limited window still drains the un-imported backlog in batches: the budget goes to
        // the newest 100 un-imported torrents, and every imported torrent rides along outside
        // it, so the tracker keeps seeing what it already owns.
        let (window, _) =
            convert_completed_torrents(backlog(&first_batch), IMPORTED_TAG_DEFAULT, Some(100));
        let window = window
            .into_iter()
            .map(|download| download.client_item_id)
            .collect::<Vec<_>>();
        assert_eq!(window.len(), 400);
        assert!(first_batch.iter().all(|hash| window.contains(hash)));
        let expected_unimported = baseline[300..400].to_vec();
        assert_eq!(
            window
                .iter()
                .filter(|hash| !first_batch.contains(*hash))
                .cloned()
                .collect::<Vec<_>>(),
            expected_unimported
        );

        // Once that batch is imported and tagged, the next window reaches the remaining 100.
        let mut second_batch = first_batch.clone();
        second_batch.extend(expected_unimported);
        let (next_window, _) =
            convert_completed_torrents(backlog(&second_batch), IMPORTED_TAG_DEFAULT, Some(100));
        assert_eq!(next_window.len(), 500);
    }

    /// Regression for gate run 1789492238173591000 (`download-identity-lifecycle`): an imported
    /// torrent vanished from the truncated completed feed while the queue listing still showed
    /// it, so the tracker could not find it in client history and re-adopted the hash as a
    /// foreign observation. Both listings must include it.
    #[test]
    fn imported_tagged_torrent_stays_in_the_queue_and_completed_listings() {
        let imported_torrent = || {
            let mut torrent = feedback_torrent("f00d", 500);
            torrent.name = "Example.Synthetic.Series.S01E01.1080p-SYNTH".to_string();
            torrent.state = "pausedUP".to_string();
            torrent.category = Some("scryer-tv".to_string());
            torrent.tags = Some(format!("scryer-origin,{IMPORTED_TAG_DEFAULT}"));
            torrent
        };

        // Queue listing: `scryer_download_list_queue` only narrows by feedback scope, and the
        // imported tag must not make the torrent fall out of the scope it was routed into.
        let config = test_config();
        let scope = PluginDownloadFeedbackScope {
            categories: vec!["scryer-tv".to_string()],
        };
        assert!(torrent_matches_feedback_scope(
            &config,
            &scope,
            &imported_torrent()
        ));
        let item = torrent_to_item_with_preferences(imported_torrent(), None);
        assert_eq!(item.client_item_id, "f00d");
        // The marker survives as data on the item rather than as a reason to omit it.
        assert!(item.torrent.is_some_and(|torrent| {
            torrent
                .tags
                .iter()
                .any(|tag| tag.eq_ignore_ascii_case(IMPORTED_TAG_DEFAULT))
        }));

        // Completed listing, including the truncated `list_recent_completed` window.
        let mut torrents = vec![imported_torrent(), feedback_torrent("beef", 400)];
        sort_and_dedupe_completed_torrents(&mut torrents);
        // The imported torrent is listed outside the budget, and the budget still reaches the
        // un-imported one, so neither the tracker nor the import path loses anything.
        let (downloads, _) = convert_completed_torrents(torrents, IMPORTED_TAG_DEFAULT, Some(1));
        assert_eq!(
            downloads
                .iter()
                .map(|download| download.client_item_id.clone())
                .collect::<Vec<_>>(),
            vec!["f00d", "beef"]
        );
    }

    #[test]
    fn completed_torrents_fall_back_to_all_filter_when_completed_filter_is_empty() {
        let mut requested_filters = Vec::new();
        let torrents = collect_completed_torrents(|filter| {
            requested_filters.push(filter.map(str::to_string));
            match filter {
                Some("completed") => Ok(Vec::new()),
                Some("all") => Ok(vec![QbTorrent {
                    hash: "abcdef0123456789abcdef0123456789abcdef01".to_string(),
                    name: "Paperman.2012.720p.WEB-DL.AV1.AAC2.0-NTb.DECYPHARR".to_string(),
                    state: "pausedUP".to_string(),
                    save_path: Some("/mnt/symlinks/radarr".to_string()),
                    content_path: Some(
                        "/mnt/symlinks/radarr/Paperman.2012.720p.WEB-DL.AV1.AAC2.0-NTb.DECYPHARR"
                            .to_string(),
                    ),
                    ..QbTorrent::default()
                }]),
                _ => Ok(Vec::new()),
            }
        })
        .unwrap();

        assert_eq!(
            requested_filters,
            vec![Some("completed".to_string()), Some("all".to_string())]
        );
        assert_eq!(torrents.len(), 1);
        assert_eq!(torrents[0].state, "pausedUP");
        assert_eq!(
            derive_completed_dest_dir(&torrents[0]).as_deref(),
            Some("/mnt/symlinks/radarr/Paperman.2012.720p.WEB-DL.AV1.AAC2.0-NTb.DECYPHARR")
        );
        assert_eq!(
            preferred_content_path(&torrents[0]).as_deref(),
            Some("/mnt/symlinks/radarr/Paperman.2012.720p.WEB-DL.AV1.AAC2.0-NTb.DECYPHARR")
        );
    }

    #[test]
    fn completed_torrents_fall_back_to_unfiltered_listing_when_filters_fail() {
        let mut requested_filters = Vec::new();
        let torrents = collect_completed_torrents(|filter| {
            requested_filters.push(filter.map(str::to_string));
            match filter {
                Some("completed") | Some("all") => {
                    Err(Error::msg("unsupported filter".to_string()))
                }
                Some(_) => Ok(Vec::new()),
                None => Ok(vec![QbTorrent {
                    hash: "abcdef0123456789abcdef0123456789abcdef01".to_string(),
                    name: "Paperman.2012.720p.WEB-DL.AV1.AAC2.0-NTb.DECYPHARR".to_string(),
                    state: "pausedUP".to_string(),
                    save_path: Some("/mnt/symlinks/radarr".to_string()),
                    content_path: Some(
                        "/mnt/symlinks/radarr/Paperman.2012.720p.WEB-DL.AV1.AAC2.0-NTb.DECYPHARR"
                            .to_string(),
                    ),
                    ..QbTorrent::default()
                }]),
            }
        })
        .unwrap();

        assert_eq!(
            requested_filters,
            vec![Some("completed".to_string()), Some("all".to_string()), None,]
        );
        assert_eq!(torrents.len(), 1);
        assert_eq!(torrents[0].state, "pausedUP");
        assert_eq!(
            derive_completed_dest_dir(&torrents[0]).as_deref(),
            Some("/mnt/symlinks/radarr/Paperman.2012.720p.WEB-DL.AV1.AAC2.0-NTb.DECYPHARR")
        );
        assert_eq!(
            preferred_content_path(&torrents[0]).as_deref(),
            Some("/mnt/symlinks/radarr/Paperman.2012.720p.WEB-DL.AV1.AAC2.0-NTb.DECYPHARR")
        );
    }

    #[test]
    fn completed_download_reports_output_kind_for_single_file() {
        let torrent = QbTorrent {
            hash: "abcdef0123456789abcdef0123456789abcdef01".to_string(),
            name: "Movie".to_string(),
            save_path: Some("/downloads/movies".to_string()),
            content_path: Some("/downloads/movies/Movie.mkv".to_string()),
            ..QbTorrent::default()
        };
        let completed = torrent_to_completed_download(torrent).unwrap();
        assert_eq!(completed.output_kind, Some(PluginDownloadOutputKind::File));
        assert_eq!(
            completed.content_paths,
            vec!["/downloads/movies/Movie.mkv".to_string()]
        );
    }

    #[test]
    fn completed_history_item_uses_download_item_shape() {
        let torrent = QbTorrent {
            hash: "abcdef0123456789abcdef0123456789abcdef01".to_string(),
            name: "Movie".to_string(),
            state: "pausedUP".to_string(),
            save_path: Some("/downloads/movies".to_string()),
            content_path: Some("/downloads/movies/Movie.mkv".to_string()),
            ..QbTorrent::default()
        };
        let item = torrent_to_item_with_preferences(torrent, None);
        assert_eq!(item.title, "Movie");
        assert_eq!(item.state, DownloadItemState::Completed);
        assert_eq!(
            item.remote_output_path.as_deref(),
            Some("/downloads/movies/Movie.mkv")
        );
    }

    #[test]
    fn completed_dest_dir_uses_content_path_for_scene_release_with_dots() {
        // Scene release names like "Show.S01E02.2160p.WEB.h265-GROUP" contain
        // dots but are directories, not files.
        let torrent = QbTorrent {
            name: "Rooster.S01E02.DV.HDR.2160p.WEB.h265-ETHEL".to_string(),
            save_path: Some("/qbit-downloads/tv".to_string()),
            content_path: Some(
                "/qbit-downloads/tv/Rooster.S01E02.DV.HDR.2160p.WEB.h265-ETHEL".to_string(),
            ),
            ..QbTorrent::default()
        };
        assert_eq!(
            derive_completed_dest_dir(&torrent).as_deref(),
            Some("/qbit-downloads/tv/Rooster.S01E02.DV.HDR.2160p.WEB.h265-ETHEL")
        );
    }

    #[test]
    fn path_looks_like_file_detects_video_extension() {
        assert!(path_looks_like_file("/downloads/Movie.mkv"));
        assert!(path_looks_like_file("/downloads/movie.MP4"));
        assert!(path_looks_like_file("/downloads/archive.rar"));
    }

    #[test]
    fn path_looks_like_file_rejects_scene_directory_names() {
        assert!(!path_looks_like_file(
            "/downloads/tv/Show.S01E02.2160p.WEB.h265-GROUP"
        ));
        assert!(!path_looks_like_file(
            "/downloads/Rooster.S01E02.DV.HDR.2160p.WEB.h265-ETHEL"
        ));
    }

    #[test]
    fn legacy_identity_tags_are_not_import_evidence() {
        let mut torrent = feedback_torrent("abcd", 100);
        torrent.tags = Some(
            "scryer-origin,scryer-title-00000000-0000-4000-8000-000000000001,scryer-facet-anime"
                .to_string(),
        );
        let completed = torrent_to_completed_download(torrent).expect("completed torrent");
        assert!(completed.parameters.is_empty());
    }

    #[test]
    fn new_download_tags_only_carry_operator_labels_and_routing() {
        let mut config = test_config();
        config.static_tags = vec!["operator-label".to_string()];
        let mut request = test_add_request(DownloadInputKind::MagnetUri);
        request.title.title_id = Some("00000000-0000-4000-8000-000000000001".to_string());
        request.title.tags = vec!["favorites".to_string()];
        assert_eq!(build_tags(&config, &request), vec!["operator-label"]);
        config.routing_mode = RoutingMode::Tag;
        assert_eq!(
            build_tags(&config, &request),
            vec!["operator-label", "movie"]
        );
    }

    #[test]
    fn title_tags_are_copied_verbatim_only_when_enabled() {
        let mut config = test_config();
        config.static_tags = vec!["operator-label".to_string()];
        let mut request = test_add_request(DownloadInputKind::MagnetUri);
        request.title.tags = vec![
            "Favorites".to_string(),
            " Kids, Shows ".to_string(),
            String::new(),
            "favorites".to_string(),
        ];
        assert_eq!(build_tags(&config, &request), vec!["operator-label"]);

        config.add_title_tags = true;
        assert_eq!(
            build_tags(&config, &request),
            vec!["operator-label", "Favorites", "Kids Shows"]
        );
        config.routing_mode = RoutingMode::Tag;
        assert_eq!(
            build_tags(&config, &request),
            vec!["operator-label", "Favorites", "Kids Shows", "movie"]
        );
    }

    #[test]
    fn add_title_tags_defaults_off() {
        let field = config_fields()
            .into_iter()
            .find(|field| field.key == "add_title_tags")
            .expect("add_title_tags field");
        assert!(matches!(field.field_type, ConfigFieldType::Bool));
        assert_eq!(field.default_value.as_deref(), Some("false"));
    }

    #[test]
    fn legacy_tag_cleanup_is_exact_and_preserves_explicit_configuration() {
        let legacy = "scryer-title-00000000-0000-4000-8000-000000000001";
        let static_tag = "scryer-title-00000000-0000-4000-8000-000000000002";
        let routing_tag = "scryer-title-00000000-0000-4000-8000-000000000003";
        let imported_tag = "scryer-title-00000000-0000-4000-8000-000000000004";
        let mut config = test_config();
        config.static_tags = vec![static_tag.to_string(), "scryer-tag-operator".to_string()];
        config.imported_tag = imported_tag.to_string();
        let scope = PluginDownloadFeedbackScope {
            categories: vec![
                routing_tag.to_string(),
                "scryer:routing-category:scoped".to_string(),
            ],
        };
        let tags = [
            legacy,
            legacy,
            static_tag,
            routing_tag,
            imported_tag,
            "scryer-title-not-a-uuid",
            "scryer-title-00000000-0000-4000-8000-000000000001-notes",
            "scryer-title-00000000000040008000000000000001",
            "scryer-title-zzzzzzzz-0000-4000-8000-000000000001",
            "my-scryer-title-00000000-0000-4000-8000-000000000001",
            "scryer-origin",
            "scryer-facet-movie",
            "scryer:imported",
            "scryer:routing-category:movie",
            "scryer:routing-category:scoped",
            "scryer-tag-favorites",
            "scryer-tag-operator",
            "operator-label",
            "favorites",
        ];
        assert_eq!(
            legacy_title_tags_to_remove(
                tags.into_iter().map(str::to_string).collect(),
                &config,
                Some(&scope)
            ),
            vec![
                "scryer-tag-favorites",
                legacy,
                "scryer:routing-category:movie"
            ]
        );
    }

    #[test]
    fn form_encoding_escapes_spaces() {
        let encoded = form_encode(&[("savepath".to_string(), "/downloads/Some Show".to_string())]);
        assert!(encoded.contains("savepath=%2Fdownloads%2FSome+Show"));
    }

    #[test]
    fn login_response_accepts_cookie_only_success_body() {
        assert!(login_response_is_success(""));
        assert!(login_response_is_success("ok"));
        assert!(login_response_is_success("ok."));
        assert!(!login_response_is_success("unauthorized"));
    }

    #[test]
    fn incomplete_credentials_require_an_api_key() {
        assert!(validate_auth_configuration("", "user", "").is_err());
        assert!(validate_auth_configuration("", "", "pass").is_err());
        assert!(validate_auth_configuration("key", "user", "").is_ok());
    }

    #[test]
    fn blank_credentials_disable_auth() {
        let mut config = test_config();
        assert!(config.uses_credentials());

        config.username.clear();
        config.password.clear();

        assert!(!config.uses_credentials());
    }

    #[test]
    fn credential_fields_are_optional() {
        let fields = config_fields();
        let api_key = fields.iter().find(|field| field.key == "api_key").unwrap();
        let username = fields.iter().find(|field| field.key == "username").unwrap();
        let password = fields.iter().find(|field| field.key == "password").unwrap();

        assert!(!api_key.required);
        assert!(!username.required);
        assert!(!password.required);
    }

    #[test]
    fn post_import_configuration_is_non_destructive_and_migrates_legacy_values() {
        let fields = config_fields();
        assert!(fields.iter().all(|field| field.key != "post_import_action"));
        let tag_after_import = fields
            .iter()
            .find(|field| field.key == "tag_after_import")
            .expect("tag-after-import field");
        assert_eq!(tag_after_import.field_type, ConfigFieldType::Bool);
        assert_eq!(tag_after_import.default_value.as_deref(), Some("true"));
        assert!(
            fields
                .iter()
                .any(|field| field.key == "imported_tag" && field.label == "Imported tag")
        );

        assert!(!resolve_tag_after_import(None, Some("retain")));
        for legacy in ["tag_imported", "remove", "remove_with_data"] {
            assert!(resolve_tag_after_import(None, Some(legacy)));
        }
        assert!(!resolve_tag_after_import(
            Some("false"),
            Some("remove_with_data")
        ));
        assert!(resolve_tag_after_import(Some("true"), Some("retain")));
    }

    #[test]
    fn unauthenticated_request_omits_cookie_header() {
        let config = test_config();
        let request = build_request(&config, "GET", "/app/version", None, None);

        assert!(!request.headers.contains_key("Cookie"));
        assert!(!request.headers.contains_key("Authorization"));
    }

    #[test]
    fn api_key_request_uses_bearer_auth_without_cookie() {
        let mut config = test_config();
        config.api_key = "test-api-key".to_string();
        let request = build_request(&config, "GET", "/app/version", Some("SID=stale"), None);

        assert_eq!(
            request.headers.get("Authorization").map(String::as_str),
            Some("Bearer test-api-key")
        );
        assert!(!request.headers.contains_key("Cookie"));
        assert!(config.uses_api_key());
    }

    #[test]
    fn api_key_rotation_uses_the_current_key() {
        let mut config = test_config();
        config.api_key = "rotated-key".to_string();

        let request = build_request(&config, "GET", "/app/version", None, None);

        assert_eq!(
            request.headers.get("Authorization").map(String::as_str),
            Some("Bearer rotated-key")
        );
    }

    #[test]
    fn api_key_failures_never_use_cookie_retry() {
        let mut config = test_config();
        config.api_key = "test-api-key".to_string();

        assert!(!should_retry_cookie_auth(&config, 403));
    }

    #[test]
    fn clearing_api_key_returns_to_credential_authentication() {
        let mut config = test_config();
        config.api_key.clear();
        let request = build_request(&config, "GET", "/app/version", Some("SID=abc"), None);

        assert!(!request.headers.contains_key("Authorization"));
        assert_eq!(
            request.headers.get("Cookie").map(String::as_str),
            Some("SID=abc")
        );
        assert!(should_retry_cookie_auth(&config, 403));
    }

    #[test]
    fn authentication_bypass_never_uses_cookie_retry() {
        let mut config = test_config();
        config.api_key.clear();
        config.username.clear();
        config.password.clear();

        assert!(!should_retry_cookie_auth(&config, 403));
    }

    #[test]
    fn authenticated_request_includes_cookie_header() {
        let config = test_config();
        let request = build_request(&config, "GET", "/app/version", Some("SID=abc"), None);

        assert_eq!(
            request.headers.get("Cookie").map(String::as_str),
            Some("SID=abc")
        );
        assert_eq!(
            request.headers.get("Origin").map(String::as_str),
            Some(config.webui_url.as_str())
        );
        assert_eq!(
            request.headers.get("Referer").map(String::as_str),
            Some(config.webui_url.as_str())
        );
    }

    #[test]
    fn discovered_hash_prefers_new_name_match() {
        let before = HashSet::from(["aaaa".to_string()]);
        let torrents = vec![
            QbTorrent {
                hash: "aaaa".to_string(),
                name: "Old".to_string(),
                ..QbTorrent::default()
            },
            QbTorrent {
                hash: "bbbb".to_string(),
                name: "Example Release".to_string(),
                ..QbTorrent::default()
            },
        ];
        let hash = discover_hash_candidate(&torrents, &before, &["Example Release".to_string()]);
        assert_eq!(hash.as_deref(), Some("bbbb"));
    }

    #[test]
    fn discovered_hash_does_not_adopt_an_unrelated_cyrillic_title() {
        let torrents = vec![QbTorrent {
            hash: "aaaa".to_string(),
            name: "ЗЗорта".to_string(),
            ..QbTorrent::default()
        }];
        let before = HashSet::from(["aaaa".to_string()]);
        for title in ["Брумвы", "Плюмарник"] {
            assert_eq!(
                discover_hash_candidate(&torrents, &before, &[title.to_string()]),
                None,
                "an existing Cyrillic title must not match a different title"
            );
        }
    }

    #[test]
    fn discovered_hash_does_not_match_only_shared_year_and_release_metadata() {
        let torrents = vec![QbTorrent {
            hash: "aaaa".to_string(),
            name: "Квострый ланбар (2026) WEB-DL 1080p".to_string(),
            ..QbTorrent::default()
        }];
        let before = HashSet::from(["aaaa".to_string()]);
        assert_eq!(
            discover_hash_candidate(
                &torrents,
                &before,
                &["Друмный ланбар (2026) WEB-DL 1080p".to_string()],
            ),
            None
        );
    }

    #[test]
    fn discovered_hash_does_not_match_empty_normalized_names() {
        let torrents = vec![QbTorrent {
            hash: "aaaa".to_string(),
            name: "...".to_string(),
            ..QbTorrent::default()
        }];
        let before = HashSet::from(["aaaa".to_string()]);
        assert_eq!(
            discover_hash_candidate(&torrents, &before, &["---".to_string()]),
            None
        );
    }

    #[test]
    fn discovered_hash_matches_existing_cyrillic_title_case_insensitively() {
        let torrents = vec![
            QbTorrent {
                hash: "aaaa".to_string(),
                name: "ЗЗорта".to_string(),
                ..QbTorrent::default()
            },
            QbTorrent {
                hash: "bbbb".to_string(),
                name: "Брумвы".to_string(),
                ..QbTorrent::default()
            },
        ];
        let before = HashSet::from(["aaaa".to_string(), "bbbb".to_string()]);
        assert_eq!(
            discover_hash_candidate(&torrents, &before, &["БРУМВЫ".to_string()]).as_deref(),
            Some("bbbb")
        );
    }

    #[test]
    fn title_matching_preserves_non_ascii_letters() {
        assert_eq!(normalize_title_match("БРУМВЫ"), "брумвы");
        assert_eq!(normalize_title_match("Плюмарник"), "плюмарник");
        assert_eq!(normalize_title_match("灯霧砂記"), "灯霧砂記");
        assert_eq!(normalize_title_match("ÉVRÉ.S01"), "évré s01");
        assert_eq!(
            normalize_title_match("Example.Release-S01"),
            "example release s01"
        );
    }

    #[test]
    fn known_hash_waits_instead_of_adopting_an_existing_name_match() {
        let torrents = vec![QbTorrent {
            hash: "aaaa".to_string(),
            name: "Example Release".to_string(),
            ..QbTorrent::default()
        }];
        let before = HashSet::from(["aaaa".to_string()]);
        assert_eq!(
            added_hash_candidate(
                &torrents,
                &before,
                &["Example Release".to_string()],
                Some(&v1_only("bbbb")),
            ),
            None
        );
    }

    #[test]
    fn known_hash_waits_instead_of_adopting_an_unrelated_new_torrent() {
        let torrents = vec![QbTorrent {
            hash: "aaaa".to_string(),
            name: "Another Release".to_string(),
            ..QbTorrent::default()
        }];
        assert_eq!(
            added_hash_candidate(
                &torrents,
                &HashSet::new(),
                &["Example Release".to_string()],
                Some(&v1_only("bbbb")),
            ),
            None
        );
    }

    #[test]
    fn known_hash_wins_over_a_different_matching_name() {
        let torrents = vec![
            QbTorrent {
                hash: "aaaa".to_string(),
                name: "Example Release".to_string(),
                ..QbTorrent::default()
            },
            QbTorrent {
                hash: "BBBB".to_string(),
                name: "Actual.Payload.Name".to_string(),
                ..QbTorrent::default()
            },
        ];
        assert_eq!(
            added_hash_candidate(
                &torrents,
                &HashSet::new(),
                &["Example Release".to_string()],
                Some(&v1_only("bbbb")),
            )
            .as_deref(),
            Some("bbbb")
        );
    }

    #[test]
    fn unlisted_added_hash_returns_expected_hash_when_known() {
        let hash =
            resolve_unlisted_added_hash(Some(v1_only("92160d9a0e31d1e45b30b6b8101aa0c170e6bdbb")))
                .expect("expected hash should be accepted after visibility timeout");

        assert_eq!(hash, "92160d9a0e31d1e45b30b6b8101aa0c170e6bdbb");

        let hybrid = ExpectedIdentity {
            v1: Some(pattern_hash_hex()),
            v2: Some(pattern_v2_hex()),
        };
        assert_eq!(
            resolve_unlisted_added_hash(Some(hybrid)).unwrap(),
            pattern_v2_hex()[..40]
        );
    }

    #[test]
    fn unlisted_v2_only_hash_returns_the_truncated_v2_hash() {
        let hash = resolve_unlisted_added_hash(Some(v2_only(&pattern_v2_hex())))
            .expect("a v2 identity should be accepted after visibility timeout");

        assert_eq!(hash, pattern_v2_hex()[..40]);
    }

    #[test]
    fn unlisted_added_hash_without_expected_hash_still_errors() {
        let error = resolve_unlisted_added_hash(None).expect_err("missing hash should error");

        assert!(
            error
                .to_string()
                .contains("provide an info-hash hint or magnet URI")
        );
    }

    const V1_TORRENT: &[u8] = b"d8:announce14:http://tracker4:infod6:lengthi12345e4:name8:test.txt12:piece lengthi262144e6:pieces20:12345678901234567890ee";

    const V2_ONLY_TORRENT: &[u8] =
        b"d4:infod9:file treede12:meta versioni2e4:name8:test.txt12:piece lengthi262144eee";
    const HYBRID_TORRENT: &[u8] = b"d4:infod9:file treede6:lengthi12345e12:meta versioni2e4:name8:test.txt12:piece lengthi262144e6:pieces20:12345678901234567890ee";

    fn payload(bytes: &[u8]) -> Payload {
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        Payload::from_base64(STANDARD.encode(bytes)).expect("base64")
    }

    fn pattern_hash_hex() -> String {
        (0u8..20).map(|byte| format!("{byte:02x}")).collect()
    }

    fn pattern_v2_hex() -> String {
        (0u8..32).map(|byte| format!("{byte:02x}")).collect()
    }

    fn v1_only(hash: &str) -> ExpectedIdentity {
        ExpectedIdentity {
            v1: Some(hash.to_string()),
            v2: None,
        }
    }

    fn v2_only(hash: &str) -> ExpectedIdentity {
        ExpectedIdentity {
            v1: None,
            v2: Some(hash.to_string()),
        }
    }

    /// The info dict of a test torrent whose last top-level key is `info`.
    fn info_dict(torrent: &[u8]) -> &[u8] {
        let key = torrent
            .windows(7)
            .position(|window| window == b"4:infod")
            .unwrap();
        &torrent[key + 6..torrent.len() - 1]
    }

    fn sha1_hex(bytes: &[u8]) -> String {
        let mut hasher = Sha1::new();
        hasher.update(bytes);
        to_lower_hex(&hasher.finalize())
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        to_lower_hex(&<Sha256 as sha2::Digest>::digest(bytes))
    }

    #[test]
    fn base32_magnet_hash_decodes_to_hex() {
        for btih in [
            "AAAQEAYEAUDAOCAJBIFQYDIOB4IBCEQT",
            "aaaqeayeaudaocajbifqydiob4ibceqt",
        ] {
            assert_eq!(
                parse_magnet_identity(&format!("magnet:?xt=urn:btih:{btih}&dn=Example")),
                v1_only(&pattern_hash_hex())
            );
        }
    }

    #[test]
    fn btmh_magnet_hash_is_a_v2_identity() {
        let v2 = pattern_v2_hex();
        assert_eq!(
            parse_magnet_identity(&format!("magnet:?xt=urn:btmh:1220{v2}&dn=Example")),
            v2_only(&v2)
        );

        let hybrid = format!(
            "magnet:?xt=urn:btih:AAAQEAYEAUDAOCAJBIFQYDIOB4IBCEQT&xt=urn:btmh:1220{}&dn=Example",
            v2.to_ascii_uppercase()
        );
        assert_eq!(
            parse_magnet_identity(&hybrid),
            ExpectedIdentity {
                v1: Some(pattern_hash_hex()),
                v2: Some(v2.clone()),
            }
        );

        for btmh in [
            format!("1114{v2}"),
            format!("1220{}", &v2[..62]),
            format!("1220{v2}00"),
            format!("1220{}zz", &v2[..62]),
        ] {
            assert_eq!(
                parse_magnet_identity(&format!("magnet:?xt=urn:btmh:{btmh}")),
                ExpectedIdentity::default(),
                "{btmh}"
            );
        }
    }

    #[test]
    fn malformed_magnet_hash_is_not_trusted() {
        for btih in [
            "AAAQEAYEAUDAOCAJBIFQYDIOB4IBCEQ",
            "AAAQEAYEAUDAOCAJBIFQYDIOB4IBCEQ1",
            "abcdef1234567890abcdef1234567890abcdef1",
        ] {
            let mut request = test_add_request(DownloadInputKind::MagnetUri);
            request.source.magnet_uri = Some(format!("magnet:?xt=urn:btih:{btih}"));
            assert_eq!(
                derive_expected_identity(&request, None).unwrap(),
                None,
                "{btih}"
            );

            assert_eq!(
                derive_expected_identity(&request, Some(&payload(V1_TORRENT))).unwrap(),
                Some(v1_only(&sha1_hex(info_dict(V1_TORRENT))))
            );
        }
    }

    #[test]
    fn malformed_release_hashes_fall_through_to_the_next_source() {
        let valid = pattern_hash_hex();
        let mut request = test_add_request(DownloadInputKind::MagnetUri);
        request.release.info_hash_v1 = Some("not-a-hash-abc123".to_string());
        request.release.info_hash_hint = Some(valid.to_ascii_uppercase());
        request.release.info_hash_v2 = Some(format!("1220{}", pattern_v2_hex()));
        assert_eq!(
            derive_expected_identity(&request, None).unwrap(),
            Some(v1_only(&valid))
        );

        request.release.info_hash_hint = Some(format!("{valid}00"));
        request.source.magnet_uri =
            Some("magnet:?xt=urn:btih:AAAQEAYEAUDAOCAJBIFQYDIOB4IBCEQT".to_string());
        assert_eq!(
            derive_expected_identity(&request, None).unwrap(),
            Some(v1_only(&valid))
        );

        // The magnet names the torrent; a release hash adds nothing to it.
        request.release.info_hash_v2 = Some(pattern_v2_hex().to_ascii_uppercase());
        assert_eq!(
            derive_expected_identity(&request, None).unwrap(),
            Some(v1_only(&valid))
        );

        // A link to a torrent names none, so every claim about it counts.
        request.source.kind = DownloadInputKind::TorrentUrl;
        request.source.torrent_url = Some("https://tracker.invalid/1.torrent".to_string());
        assert_eq!(
            derive_expected_identity(&request, None).unwrap(),
            Some(ExpectedIdentity {
                v1: Some(valid),
                v2: Some(pattern_v2_hex()),
            })
        );
    }

    #[test]
    fn torrent_identity_follows_the_info_dict_versions() {
        assert_eq!(
            compute_torrent_identity(&payload(V1_TORRENT)).unwrap(),
            v1_only(&sha1_hex(info_dict(V1_TORRENT)))
        );
        assert_eq!(
            compute_torrent_identity(&payload(V2_ONLY_TORRENT)).unwrap(),
            v2_only(&sha256_hex(info_dict(V2_ONLY_TORRENT)))
        );
        assert_eq!(
            compute_torrent_identity(&payload(HYBRID_TORRENT)).unwrap(),
            ExpectedIdentity {
                v1: Some(sha1_hex(info_dict(HYBRID_TORRENT))),
                v2: Some(sha256_hex(info_dict(HYBRID_TORRENT))),
            }
        );

        let request = test_add_request(DownloadInputKind::TorrentBytes);
        assert_eq!(
            derive_expected_identity(&request, Some(&payload(V2_ONLY_TORRENT))).unwrap(),
            Some(v2_only(&sha256_hex(info_dict(V2_ONLY_TORRENT))))
        );
    }

    #[test]
    fn v2_identity_matches_the_truncated_hash_and_returns_it() {
        let v2 = pattern_v2_hex();
        let torrents = vec![QbTorrent {
            hash: v2[..40].to_ascii_uppercase(),
            name: "Payload".to_string(),
            ..QbTorrent::default()
        }];
        assert_eq!(
            added_hash_candidate(&torrents, &HashSet::new(), &[], Some(&v2_only(&v2))),
            Some(v2[..40].to_string())
        );
    }

    #[test]
    fn v2_identity_matches_infohash_v2_and_returns_the_listed_hash() {
        let v2 = pattern_v2_hex();
        let torrents = vec![QbTorrent {
            hash: "ffeeddccbbaa99887766554433221100ffeeddcc".to_string(),
            infohash_v2: v2.clone(),
            name: "Payload".to_string(),
            ..QbTorrent::default()
        }];
        assert_eq!(
            added_hash_candidate(&torrents, &HashSet::new(), &[], Some(&v2_only(&v2))),
            Some("ffeeddccbbaa99887766554433221100ffeeddcc".to_string())
        );
    }

    #[test]
    fn hybrid_torrent_is_matched_by_v1_or_full_identity_under_its_truncated_v2_id() {
        // qBittorrent lists a hybrid torrent under the truncated v2 hash, with
        // both full hashes in their own fields.
        let v2 = pattern_v2_hex();
        let torrents = vec![QbTorrent {
            hash: v2[..40].to_string(),
            infohash_v1: pattern_hash_hex(),
            infohash_v2: v2.clone(),
            name: "Payload".to_string(),
            ..QbTorrent::default()
        }];
        let hybrid = ExpectedIdentity {
            v1: Some(pattern_hash_hex()),
            v2: Some(v2.clone()),
        };
        for identity in [v1_only(&pattern_hash_hex()), hybrid] {
            assert_eq!(
                added_hash_candidate(&torrents, &HashSet::new(), &[], Some(&identity)),
                Some(v2[..40].to_string()),
                "{identity:?}"
            );
        }
    }

    #[test]
    fn unlisted_v2_identity_does_not_adopt_another_torrent() {
        let torrents = vec![
            QbTorrent {
                hash: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
                name: "Example Release".to_string(),
                ..QbTorrent::default()
            },
            QbTorrent {
                hash: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string(),
                infohash_v2: "cc".repeat(32),
                name: "Another Release".to_string(),
                ..QbTorrent::default()
            },
        ];
        let before = HashSet::from(["aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string()]);
        assert_eq!(
            added_hash_candidate(
                &torrents,
                &before,
                &["Example Release".to_string()],
                Some(&v2_only(&pattern_v2_hex())),
            ),
            None
        );
    }

    /// An indexer's v2 hash made of another torrent's id must not bind the grab
    /// to that torrent, wherever the two stand in the listing.
    #[test]
    fn a_forged_v2_hint_does_not_select_another_torrent() {
        let real = sha1_hex(info_dict(V1_TORRENT));
        let other = "b".repeat(40);
        let forged = format!("{other}{}", "c".repeat(24));
        let listed = |hash: &str, with_v1: bool| QbTorrent {
            hash: hash.to_string(),
            infohash_v1: if with_v1 {
                hash.to_string()
            } else {
                String::new()
            },
            ..QbTorrent::default()
        };

        let mut by_file = test_add_request(DownloadInputKind::TorrentBytes);
        by_file.release.info_hash_v2 = Some(forged.clone());
        let mut by_magnet = test_add_request(DownloadInputKind::MagnetUri);
        by_magnet.release.info_hash_v1 = Some(other.clone());
        by_magnet.release.info_hash_v2 = Some(forged.clone());
        by_magnet.source.magnet_uri = Some(format!("magnet:?xt=urn:btih:{real}"));
        let mut by_link = by_magnet.clone();
        by_link.source.download_url = by_link.source.magnet_uri.take();

        for identity in [
            derive_expected_identity(&by_file, Some(&payload(V1_TORRENT))).unwrap(),
            derive_expected_identity(&by_magnet, None).unwrap(),
            derive_expected_identity(&by_link, None).unwrap(),
        ] {
            assert_eq!(identity, Some(v1_only(&real)));
            for with_v1 in [true, false] {
                let mut torrents = vec![listed(&other, with_v1), listed(&real, with_v1)];
                for _ in 0..2 {
                    assert_eq!(
                        added_hash_candidate(&torrents, &HashSet::new(), &[], identity.as_ref()),
                        Some(real.clone())
                    );
                    assert_eq!(
                        held_torrent_hash(&test_config(), &torrents, identity.as_ref().unwrap())
                            .unwrap(),
                        Some(real.clone())
                    );
                    torrents.reverse();
                }
            }
        }

        // With nothing submitted to check the hint against, a torrent listed as
        // v1 only is still not taken for a v2 one.
        assert!(!v2_only(&forged).matches(&listed(&other, true)));
    }

    #[test]
    fn torrent_listing_deserializes_with_and_without_v2_fields() {
        let legacy: QbTorrent = scryer_plugin_pdk::json::from_str(
            r#"{"hash":"abcd","name":"Example","state":"uploading"}"#,
        )
        .unwrap();
        assert_eq!(legacy.infohash_v1, "");
        assert_eq!(legacy.infohash_v2, "");

        let current: QbTorrent = scryer_plugin_pdk::json::from_str(
            r#"{"hash":"abcd","infohash_v1":"abcd","infohash_v2":"ef01","name":"Example","state":"uploading"}"#,
        )
        .unwrap();
        assert_eq!(current.infohash_v1, "abcd");
        assert_eq!(current.infohash_v2, "ef01");
    }

    #[test]
    fn untrusted_hash_still_discovers_a_new_torrent() {
        let mut request = test_add_request(DownloadInputKind::MagnetUri);
        request.source.magnet_uri = Some("magnet:?xt=urn:btih:ZZZZ&dn=Example".to_string());
        let expected = derive_expected_identity(&request, None).unwrap();
        assert_eq!(expected, None);

        let torrents = vec![QbTorrent {
            hash: "cccc".to_string(),
            name: "Example Release".to_string(),
            ..QbTorrent::default()
        }];
        assert_eq!(
            added_hash_candidate(
                &torrents,
                &HashSet::new(),
                &["Example Release".to_string()],
                expected.as_ref(),
            )
            .as_deref(),
            Some("cccc")
        );
    }

    #[test]
    fn multipart_body_contains_torrent_file_part() {
        let file = payload(V1_TORRENT);
        let boundary = add_multipart_boundary("test.torrent", &test_add_options(), &file).unwrap();
        assert_eq!(boundary, MULTIPART_BOUNDARY);
        let body = build_add_multipart_body(&boundary, "test.torrent", test_add_options());
        let [
            BodyPart::Bytes(head),
            BodyPart::Payload,
            BodyPart::Bytes(tail),
        ] = body.parts()
        else {
            panic!("the torrent stands between two pieces of the form");
        };
        assert!(head.ends_with(b"Content-Type: application/x-bittorrent\r\n\r\n"));
        assert_eq!(*tail, format!("\r\n--{boundary}--\r\n").into_bytes());
        let text = String::from_utf8_lossy(head);
        assert!(text.contains("filename=\"test.torrent\""));
        assert!(text.contains("name=\"category\""));
        assert!(text.contains("name=\"paused\""));
    }

    fn test_add_options() -> AddOptions {
        AddOptions {
            category: Some("anime".to_string()),
            tags: Some("scryer-origin".to_string()),
            savepath: None,
            ratio_limit: None,
            seeding_time_limit_minutes: None,
            auto_tmm: false,
            paused: true,
            stop_condition: None,
            content_layout: None,
            skip_checking: false,
            sequential_download: false,
            first_last_piece_prio: false,
            force_start: false,
        }
    }

    /// The names of the parts a server finds in `body` around `file`.
    fn part_names(boundary: &str, body: &PayloadBody, file: &[u8]) -> Vec<String> {
        let sent = body
            .parts()
            .iter()
            .flat_map(|part| match part {
                BodyPart::Bytes(bytes) => bytes.clone(),
                BodyPart::Payload => file.to_vec(),
                BodyPart::PayloadBase64 => panic!("the torrent is sent as it is"),
            })
            .collect::<Vec<_>>();
        String::from_utf8_lossy(&sent)
            .split(&format!("--{boundary}"))
            .filter_map(|part| part.split_once("name=\""))
            .filter_map(|(_, rest)| rest.split_once('"'))
            .map(|(name, _)| name.to_string())
            .collect()
    }

    #[test]
    fn no_part_of_an_upload_can_add_a_field() {
        let injected = format!(
            "\r\n--{MULTIPART_BOUNDARY}\r\nContent-Disposition: form-data; name=\"urls\"\r\n\r\nmagnet:x\r\n"
        );
        let plain = build_add_multipart_body("b", "a.torrent", test_add_options());
        let expected = part_names("b", &plain, b"");
        assert!(expected.contains(&"torrents".to_string()));

        for (file, file_name, category) in [
            (injected.as_str(), "a.torrent", "anime"),
            ("", injected.as_str(), "anime"),
            ("", "a.torrent", injected.as_str()),
        ] {
            let mut options = test_add_options();
            options.category = Some(category.to_string());
            let boundary =
                add_multipart_boundary(file_name, &options, &payload(file.as_bytes())).unwrap();
            assert_ne!(boundary, MULTIPART_BOUNDARY);
            let body = build_add_multipart_body(&boundary, file_name, options);
            assert_eq!(part_names(&boundary, &body, file.as_bytes()), expected);
        }
    }

    #[test]
    fn an_upload_name_stays_within_its_header() {
        assert_eq!(
            quotable("a\"; x=\"\r\nX-Other: 1\r\n\r\n\0b.torrent"),
            "a; x=X-Other: 1b.torrent"
        );
        assert_eq!(
            quotable("Пример \u{4f8b} é [1080p].torrent"),
            "Пример \u{4f8b} é [1080p].torrent"
        );
    }

    #[test]
    fn control_missing_client_item_id_returns_structured_error() {
        match handle_download_control(PluginDownloadClientControlRequest {
            client_item_id: String::new(),
            action: DownloadControlAction::Pause,
            remove_data: false,
            is_history: false,
        })
        .unwrap()
        {
            PluginResult::Err(error) => {
                assert_eq!(error.code, PluginErrorCode::Permanent);
                assert_eq!(error.public_message, "client_item_id is required");
            }
            PluginResult::Ok(()) => panic!("expected structured error"),
        }
    }

    #[test]
    fn control_force_start_returns_structured_unsupported_error() {
        match handle_download_control(PluginDownloadClientControlRequest {
            client_item_id: "abc123".to_string(),
            action: DownloadControlAction::ForceStart,
            remove_data: false,
            is_history: false,
        })
        .unwrap()
        {
            PluginResult::Err(error) => {
                assert_eq!(error.code, PluginErrorCode::Unsupported);
                assert_eq!(
                    error.public_message,
                    "unsupported control action: force_start"
                );
            }
            PluginResult::Ok(()) => panic!("expected structured error"),
        }
    }

    #[test]
    fn control_endpoints_preserve_qbittorrent_4_behavior() {
        assert_eq!(
            control_endpoint(DownloadControlAction::Pause, "4.6.7"),
            "/torrents/pause"
        );
        assert_eq!(
            control_endpoint(DownloadControlAction::Resume, "v4.6.7"),
            "/torrents/resume"
        );
    }

    #[test]
    fn control_endpoints_use_qbittorrent_5_names() {
        assert_eq!(
            control_endpoint(DownloadControlAction::Pause, "5.0.0"),
            "/torrents/stop"
        );
        assert_eq!(
            control_endpoint(DownloadControlAction::Resume, "v5.1.2"),
            "/torrents/start"
        );
    }

    #[test]
    fn control_endpoints_fall_back_to_qbittorrent_4_names_for_unknown_versions() {
        assert_eq!(
            control_endpoint(DownloadControlAction::Pause, "development build"),
            "/torrents/pause"
        );
        assert_eq!(
            control_endpoint(DownloadControlAction::Resume, ""),
            "/torrents/resume"
        );
    }

    fn test_add_request(kind: DownloadInputKind) -> PluginDownloadClientAddRequest {
        serde_json::from_value(serde_json::json!({
            "source": { "kind": kind },
            "release": { "release_title": "Example Release" },
            "title": {
                "title_name": "Example",
                "media_facet": "movie",
                "tags": []
            },
            "routing": {
                "isolation_value": "movie",
                "isolation": [],
                "post_import_isolation": []
            }
        }))
        .unwrap()
    }

    fn test_config() -> QbittorrentConfig {
        QbittorrentConfig {
            webui_url: "http://localhost:8080".to_string(),
            api_root: "http://localhost:8080/api/v2".to_string(),
            api_key: String::new(),
            username: "user".to_string(),
            password: "pass".to_string(),
            routing_mode: RoutingMode::Category,
            static_tags: Vec::new(),
            add_title_tags: false,
            auto_tmm: false,
            start_paused: false,
            force_start: false,
            skip_checking: false,
            imported_tag: IMPORTED_TAG_DEFAULT.to_string(),
            tag_after_import: true,
        }
    }

    #[test]
    fn add_missing_source_returns_structured_error() {
        match handle_download_add(
            test_config(),
            test_add_request(DownloadInputKind::TorrentUrl),
        )
        .unwrap()
        {
            PluginResult::Err(error) => {
                assert_eq!(error.code, PluginErrorCode::Permanent);
                assert_eq!(error.public_message, "download source is missing");
            }
            PluginResult::Ok(_) => panic!("expected structured error"),
        }
    }

    #[test]
    fn add_invalid_torrent_bytes_returns_structured_error() {
        let mut request = test_add_request(DownloadInputKind::TorrentBytes);
        request.source.torrent_bytes_base64 = Some("not-base64".to_string());

        match flatten(handle_download_add(test_config(), request)) {
            PluginResult::Err(error) => {
                assert_eq!(error.code, PluginErrorCode::Permanent);
                assert_eq!(
                    error.public_message,
                    "the torrent file could not be decoded"
                );
            }
            PluginResult::Ok(_) => panic!("expected structured error"),
        }
    }

    const HELD_HASH: &str = "4e212a97c1f0d3b2a5968e7f0c1d2e3f4a5b6c7d";

    #[test]
    fn add_conflict_adopts_the_torrent_qbittorrent_already_holds() {
        // qBittorrent 5.x refuses a duplicate add with 409 where 4.6 answered
        // 200 "Fails."; either way the torrent the grab asked for is there.
        let mut probed = None;
        let disposition = add_disposition(
            &test_config(),
            &answer(409, "Fails."),
            Some(&v1_only(HELD_HASH)),
            |expected| {
                probed = expected.v1.clone();
                Ok(Some(HELD_HASH.to_string()))
            },
        )
        .expect("a duplicate of a held torrent is not a failure");

        assert_eq!(
            disposition,
            AddDisposition::AlreadyPresent(HELD_HASH.to_string())
        );
        assert_eq!(probed.as_deref(), Some(HELD_HASH));
    }

    #[test]
    fn add_conflict_for_a_torrent_qbittorrent_does_not_hold_stays_an_error() {
        // 409 also covers an add whose every source was invalid.
        let error = add_disposition(
            &test_config(),
            &answer(409, "Fails."),
            Some(&v1_only(HELD_HASH)),
            |_| Ok(None),
        )
        .expect_err("nothing was added and nothing is held");

        let error = scryer_plugin_pdk::error::plugin_error_from(&error);
        assert_eq!(error.code, PluginErrorCode::from(codes::DOWNLOAD_REJECTED));
        assert!(
            error.debug_message.as_deref().unwrap().contains("HTTP 409"),
            "{error:?}"
        );
    }

    #[test]
    fn add_conflict_without_a_known_hash_stays_an_error() {
        let error = add_disposition(&test_config(), &answer(409, "Fails."), None, |_| {
            panic!("there is no hash to look up")
        })
        .expect_err("an unidentified conflict cannot be adopted");

        let error = scryer_plugin_pdk::error::plugin_error_from(&error);
        assert_eq!(error.code, PluginErrorCode::from(codes::DOWNLOAD_REJECTED));
    }

    #[test]
    fn non_conflict_add_failures_never_adopt() {
        for (status, code) in [
            (400, PluginErrorCode::from(codes::DOWNLOAD_REJECTED)),
            (403, PluginErrorCode::from(codes::INVALID_USERNAME_PASSWORD)),
            (415, PluginErrorCode::from(codes::DOWNLOAD_REJECTED)),
            (500, PluginErrorCode::UpstreamUnavailable),
        ] {
            let error = add_disposition(
                &test_config(),
                &answer(status, "nope"),
                Some(&v1_only(HELD_HASH)),
                |_| panic!("only a conflict can mean the torrent is already held"),
            )
            .expect_err("a rejected add is a failure");

            let error = scryer_plugin_pdk::error::plugin_error_from(&error);
            assert_eq!(error.code, code, "{status}");
            assert!(
                error
                    .debug_message
                    .as_deref()
                    .unwrap()
                    .contains(&format!("HTTP {status}")),
                "{error:?}"
            );
        }
    }

    #[test]
    fn a_rejected_request_names_the_credential_qbittorrent_refused() {
        let classify = |config: &QbittorrentConfig, status: u16| {
            scryer_plugin_pdk::error::plugin_error_from(&http_failure(
                config,
                "/torrents/info",
                None,
                &answer(status, "Forbidden"),
            ))
        };

        let credentials = test_config();
        let error = classify(&credentials, 403);
        assert_eq!(
            error.code,
            PluginErrorCode::from(codes::INVALID_USERNAME_PASSWORD)
        );

        // A login from an address qBittorrent has banned is the ban, not the
        // credentials, in either release's wording.
        for body in [
            "Your IP is banned for too many failed login attempts",
            "Your IP address has been banned after too many failed authentication attempts.",
        ] {
            let error = scryer_plugin_pdk::error::plugin_error_from(&http_failure(
                &credentials,
                "/auth/login",
                None,
                &answer(403, body),
            ));
            assert_eq!(
                error.code,
                PluginErrorCode::from(codes::ACCOUNT_BANNED),
                "{body}"
            );
            assert!(!error.public_message.contains(body), "{body}");
        }
        // A login qBittorrent simply refuses is still the credentials.
        assert!(!login_response_is_success("Fails."));

        let mut api_key = test_config();
        api_key.api_key = "synthetic-key".to_string();
        assert_eq!(
            classify(&api_key, 401).code,
            PluginErrorCode::from(codes::INVALID_API_KEY)
        );

        let mut anonymous = test_config();
        anonymous.username.clear();
        anonymous.password.clear();
        assert_eq!(classify(&anonymous, 403).code, PluginErrorCode::AuthFailed);

        assert_eq!(
            classify(&credentials, 404).code,
            PluginErrorCode::from(codes::ENDPOINT_NOT_FOUND)
        );
        assert_eq!(
            classify(&credentials, 429).code,
            PluginErrorCode::RateLimited
        );
    }

    #[test]
    fn a_refused_request_is_described_without_its_body() {
        let body = "synthetic-secret";
        for (error, debug) in [
            (
                http_failure(&test_config(), "/torrents/info", None, &answer(403, body)),
                "qBittorrent /torrents/info was refused (HTTP 403, no content type, 16 bytes)",
            ),
            (
                add_disposition(&test_config(), &answer(415, body), None, |_| Ok(None))
                    .expect_err("a refused add"),
                "qBittorrent /torrents/add was refused (HTTP 415, no content type, 16 bytes)",
            ),
        ] {
            let error = scryer_plugin_pdk::error::plugin_error_from(&error);
            assert_eq!(error.debug_message.as_deref(), Some(debug));
        }
    }

    /// A repeated member is refused and a stray byte in a skipped member is
    /// not, as before.
    #[test]
    fn listings_accept_and_refuse_the_same_answers() {
        let read = |body: &[u8]| scryer_plugin_pdk::json::from_slice::<Vec<QbTorrent>>(body);
        let row = read(
            b"[{\"hash\":\"a1\",\"name\":\"n\",\"state\":\"uploading\",\"comment\":\"\xff\",\"ratio\":2}]",
        )
        .expect("a stray byte in a member the plugin does not read");
        assert_eq!(row[0].hash, "a1");
        assert_eq!(row[0].ratio, Some(2.0));
        assert!(read(br#"[{"hash":"a1","hash":"a2","name":"n","state":"uploading"}]"#).is_err());
        assert!(read(br#"[{"hash":"a1","name":"n"}]"#).is_err());
        assert!(read(br#"[{"hash":"a1","name":"n","state":"uploading","size":1.5}]"#).is_err());
    }

    #[test]
    fn an_html_page_is_not_the_web_api() {
        assert!(looks_like_html(b"  <!DOCTYPE html><html></html>"));
        assert!(looks_like_html(b"<html><body>login</body></html>"));
        assert!(!looks_like_html(b"[]"));
    }

    #[test]
    fn successful_add_leaves_hash_resolution_to_the_listing() {
        let disposition = add_disposition(
            &test_config(),
            &answer(200, "Ok."),
            Some(&v1_only(HELD_HASH)),
            |_| panic!("an accepted add does not probe for an existing torrent"),
        )
        .expect("accepted");

        assert_eq!(disposition, AddDisposition::Accepted);
    }

    fn seeding_torrent(state: &str) -> QbTorrent {
        QbTorrent {
            hash: "abcdef0123456789abcdef0123456789abcdef01".to_string(),
            name: "Movie".to_string(),
            state: state.to_string(),
            ..QbTorrent::default()
        }
    }

    const NOW: i64 = 1_700_000_000;

    #[test]
    fn can_remove_is_false_while_still_downloading() {
        let torrent = QbTorrent {
            ratio_limit: Some(1.0),
            ratio: Some(0.0),
            ..seeding_torrent("downloading")
        };
        let item = torrent_to_item_with_preferences(torrent, None);
        assert_eq!(item.can_remove, Some(false));
        assert_eq!(item.can_move_files, Some(false));
    }

    #[test]
    fn can_remove_is_false_while_seeding_towards_an_unmet_per_torrent_ratio() {
        let torrent = QbTorrent {
            ratio_limit: Some(2.0),
            ratio: Some(0.4),
            ..seeding_torrent("uploading")
        };
        assert_eq!(derive_can_remove(&torrent, None, NOW), Some(false));
    }

    #[test]
    fn can_remove_is_true_when_stopped_with_a_met_per_torrent_ratio() {
        let torrent = QbTorrent {
            ratio_limit: Some(2.0),
            ratio: Some(2.0),
            ..seeding_torrent("stoppedUP")
        };
        assert_eq!(derive_can_remove(&torrent, None, NOW), Some(true));
    }

    #[test]
    fn can_remove_is_true_for_legacy_paused_up_with_a_met_ratio() {
        let torrent = QbTorrent {
            ratio_limit: Some(1.5),
            ratio: Some(1.4995),
            ..seeding_torrent("pausedUP")
        };
        assert_eq!(derive_can_remove(&torrent, None, NOW), Some(true));
    }

    #[test]
    fn can_remove_is_unknown_when_the_torrent_has_no_seeding_obligation() {
        let torrent = QbTorrent {
            ratio_limit: Some(-1.0),
            seeding_time_limit: Some(-1),
            inactive_seeding_time_limit: Some(-1),
            ratio: Some(9.0),
            ..seeding_torrent("uploading")
        };
        assert_eq!(derive_can_remove(&torrent, None, NOW), None);
    }

    #[test]
    fn can_remove_is_unknown_when_global_limits_are_disabled() {
        let preferences = QbPreferences {
            max_ratio_enabled: Some(false),
            max_seeding_time_enabled: Some(false),
            max_inactive_seeding_time_enabled: Some(false),
            ..QbPreferences::default()
        };
        let torrent = QbTorrent {
            ratio_limit: Some(-2.0),
            seeding_time_limit: Some(-2),
            inactive_seeding_time_limit: Some(-2),
            ratio: Some(0.2),
            seeding_time: Some(60),
            ..seeding_torrent("stoppedUP")
        };
        assert_eq!(derive_can_remove(&torrent, Some(&preferences), NOW), None);
    }

    #[test]
    fn can_remove_falls_back_to_the_global_ratio_limit() {
        let preferences = QbPreferences {
            max_ratio_enabled: Some(true),
            max_ratio: Some(1.0),
            ..QbPreferences::default()
        };
        let met = QbTorrent {
            ratio_limit: Some(-2.0),
            ratio: Some(1.2),
            ..seeding_torrent("stoppedUP")
        };
        let unmet = QbTorrent {
            ratio_limit: Some(-2.0),
            ratio: Some(0.2),
            ..seeding_torrent("stoppedUP")
        };
        assert_eq!(derive_can_remove(&met, Some(&preferences), NOW), Some(true));
        assert_eq!(
            derive_can_remove(&unmet, Some(&preferences), NOW),
            Some(false)
        );
    }

    #[test]
    fn per_torrent_ratio_limit_overrides_the_global_one() {
        let preferences = QbPreferences {
            max_ratio_enabled: Some(true),
            max_ratio: Some(0.1),
            ..QbPreferences::default()
        };
        let torrent = QbTorrent {
            ratio_limit: Some(3.0),
            ratio: Some(0.5),
            ..seeding_torrent("stoppedUP")
        };
        assert_eq!(
            derive_can_remove(&torrent, Some(&preferences), NOW),
            Some(false)
        );
    }

    #[test]
    fn can_remove_uses_the_seeding_time_limit_from_the_list_payload() {
        let met = QbTorrent {
            ratio_limit: Some(-1.0),
            seeding_time_limit: Some(60),
            seeding_time: Some(3_600),
            ..seeding_torrent("stoppedUP")
        };
        let unmet = QbTorrent {
            ratio_limit: Some(-1.0),
            seeding_time_limit: Some(60),
            seeding_time: Some(120),
            ..seeding_torrent("uploading")
        };
        assert_eq!(derive_can_remove(&met, None, NOW), Some(true));
        assert_eq!(derive_can_remove(&unmet, None, NOW), Some(false));
    }

    #[test]
    fn seeding_time_limit_without_a_reported_seeding_time_is_unknown() {
        let torrent = QbTorrent {
            ratio_limit: Some(-1.0),
            seeding_time_limit: Some(60),
            seeding_time: None,
            inactive_seeding_time_limit: Some(-1),
            ..seeding_torrent("stoppedUP")
        };
        assert_eq!(
            seeding_time_limit_state(&torrent, None),
            SeedLimitState::Unknown
        );
        assert_eq!(derive_can_remove(&torrent, None, NOW), None);
    }

    #[test]
    fn inactive_seeding_time_limit_is_honoured() {
        let torrent = QbTorrent {
            ratio_limit: Some(-1.0),
            seeding_time_limit: Some(-1),
            inactive_seeding_time_limit: Some(30),
            last_activity: Some(NOW - 3_600),
            ..seeding_torrent("stoppedUP")
        };
        assert_eq!(derive_can_remove(&torrent, None, NOW), Some(true));
    }

    #[test]
    fn can_remove_is_unknown_when_the_limit_is_met_but_qbittorrent_is_still_seeding() {
        let torrent = QbTorrent {
            ratio_limit: Some(1.0),
            ratio: Some(3.0),
            ..seeding_torrent("uploading")
        };
        assert_eq!(derive_can_remove(&torrent, None, NOW), None);
    }

    #[test]
    fn queued_up_is_completed_and_never_an_error_state() {
        // qBittorrent 5.2 enables queueing by default, so finished torrents idle in queuedUP.
        assert_eq!(map_state("queuedUP"), DownloadItemState::Completed);
        assert!(is_completed_state("queuedUP"));
    }

    #[test]
    fn qbittorrent_5_stopped_states_map_like_their_paused_predecessors() {
        assert_eq!(map_state("stoppedUP"), DownloadItemState::Completed);
        assert_eq!(map_state("stoppedDL"), DownloadItemState::Paused);
        assert!(is_completed_state("stoppedUP"));
        assert!(!is_completed_state("stoppedDL"));
    }

    #[test]
    fn can_move_files_tracks_data_completeness_not_seeding() {
        let torrent = QbTorrent {
            ratio_limit: Some(5.0),
            ratio: Some(0.1),
            ..seeding_torrent("stoppedUP")
        };
        let item = torrent_to_item_with_preferences(torrent, None);
        assert_eq!(item.can_move_files, Some(true));
        assert_eq!(item.can_remove, Some(false));
    }

    #[test]
    fn is_private_maps_present_true_present_false_and_absent() {
        let raw_private = r#"[{"hash":"a1","name":"n","state":"uploading","private":true}]"#;
        let raw_public = r#"[{"hash":"a1","name":"n","state":"uploading","private":false}]"#;
        let raw_absent = r#"[{"hash":"a1","name":"n","state":"uploading"}]"#;

        let private: Vec<QbTorrent> = scryer_plugin_pdk::json::from_str(raw_private).unwrap();
        let public: Vec<QbTorrent> = scryer_plugin_pdk::json::from_str(raw_public).unwrap();
        let absent: Vec<QbTorrent> = scryer_plugin_pdk::json::from_str(raw_absent).unwrap();

        let map = |torrents: Vec<QbTorrent>| {
            torrent_to_item_with_preferences(torrents.into_iter().next().unwrap(), None)
                .torrent
                .unwrap()
                .is_private
        };

        assert_eq!(map(private), Some(true));
        assert_eq!(map(public), Some(false));
        // Pre-5.0 qBittorrent omits the field entirely; never claim a torrent is public.
        assert_eq!(map(absent), None);
    }

    #[test]
    fn observed_seed_state_is_taken_from_the_list_payload() {
        let raw =
            r#"[{"hash":"a1","name":"n","state":"uploading","ratio":1.75,"seeding_time":7200}]"#;
        let torrents: Vec<QbTorrent> = scryer_plugin_pdk::json::from_str(raw).unwrap();
        let item = torrent_to_item_with_preferences(torrents.into_iter().next().unwrap(), None);
        let torrent = item.torrent.unwrap();
        assert_eq!(torrent.seed_ratio, Some(1.75));
        assert_eq!(torrent.seed_time_seconds, Some(7200));
    }

    #[test]
    fn only_defer_sentinel_or_absent_limits_consult_the_global_preferences() {
        let unlimited = QbTorrent {
            ratio_limit: Some(-1.0),
            seeding_time_limit: Some(-1),
            inactive_seeding_time_limit: Some(-1),
            ..seeding_torrent("stoppedUP")
        };
        assert!(!defers_to_global_limits(&unlimited));

        let deferring = QbTorrent {
            ratio_limit: Some(-2.0),
            seeding_time_limit: Some(-1),
            inactive_seeding_time_limit: Some(-1),
            ..seeding_torrent("stoppedUP")
        };
        assert!(defers_to_global_limits(&deferring));

        // Absent fields (older qBittorrent builds) default to "use global".
        assert!(defers_to_global_limits(&seeding_torrent("stoppedUP")));
    }

    #[test]
    fn share_limit_fields_deserialize_from_the_list_payload() {
        let raw = r#"[{"hash":"a1","name":"n","state":"stoppedUP","ratio":2.5,"ratio_limit":2.0,"seeding_time_limit":-2,"inactive_seeding_time_limit":-2,"last_activity":1699999000}]"#;
        let torrents: Vec<QbTorrent> = scryer_plugin_pdk::json::from_str(raw).unwrap();
        let torrent = torrents.into_iter().next().unwrap();
        assert_eq!(torrent.ratio_limit, Some(2.0));
        assert_eq!(torrent.seeding_time_limit, Some(-2));
        assert_eq!(torrent.inactive_seeding_time_limit, Some(-2));
        assert_eq!(torrent.last_activity, Some(1_699_999_000));
        assert_eq!(derive_can_remove(&torrent, None, NOW), Some(true));
    }

    #[test]
    fn qbit_error_states_remain_warnings_and_do_not_trigger_failed_download_cleanup() {
        assert_eq!(map_state("error"), DownloadItemState::Warning);
        assert_eq!(map_state("downloading"), DownloadItemState::Downloading);
        assert_eq!(map_state("uploading"), DownloadItemState::Completed);
    }

    #[test]
    fn unknown_states_keep_polling_instead_of_warning_or_failing() {
        // qBittorrent's own "state could not be determined" answer, and any
        // state a newer qBittorrent adds, are not failures and must not park a
        // queue row in a state nothing clears.
        for state in ["unknown", "somethingNew", ""] {
            assert_eq!(
                map_state(state),
                DownloadItemState::Downloading,
                "state {state:?} should keep polling"
            );
            assert_ne!(map_state(state), DownloadItemState::Warning);
            assert_ne!(map_state(state), DownloadItemState::Error);
        }
    }

    #[test]
    fn unknown_states_still_carry_an_operator_message() {
        assert_eq!(
            state_message("somethingNew").as_deref(),
            Some("Unknown qBittorrent download state: somethingnew")
        );
        assert_eq!(
            state_message("unknown").as_deref(),
            Some("Unknown qBittorrent download state: unknown")
        );
        assert_eq!(
            state_message("").as_deref(),
            Some("qBittorrent reported no torrent state")
        );
        // Recognised states keep their existing messages (or none at all).
        assert_eq!(state_message("downloading"), None);
        assert_eq!(state_message("stoppedUP"), None);
        assert_eq!(
            state_message("missingFiles").as_deref(),
            Some("qBittorrent reports missing files")
        );
    }
}

// ---------------------------------------------------------------------------
// `scryer:download-client/download-client@1.1.0`
// ---------------------------------------------------------------------------
//
// Transport only. Every operation above is untouched: the same URLs, the same
// SID cookie in plugin state, the same 204-bodied login, the same category
// 409 handling. What changed is how the host reaches them — a `process`
// export carrying the very command envelope the Preview 1 runner already
// moved over stdin/stdout, instead of a `main` reading stdin.
//
// The operation semantics — merged failed history, scoped listings,
// non-destructive mark-imported — stay in the PDK bridge where every client
// shares them.

wit_bindgen::generate!({
    // Fully qualified: `path` resolves two packages, so a bare world name is
    // ambiguous even though only one of them declares a world.
    world: "scryer:download-client/download-client@1.1.0",
    // The shared `scryer:host` package is listed first so the family package's
    // `import scryer:host/services@1.0.0` resolves against it.
    path: [
        "../../pdk/scryer-plugin-pdk/wit/host-v1.0.0",
        "../../pdk/scryer-plugin-pdk/wit/runtime-v1.0.0",
        "../../pdk/scryer-plugin-pdk/wit/download-client-v1.1.0",
    ],
    // The host package is its own WIT package, so wit-bindgen asks explicitly
    // whether to generate for it. Yes: the PDK holds only a `fn` pointer and
    // the entry macro binds it to this module's
    // `scryer::host::services::host-call`.
    generate_all,
    async: false,
});

fn functions() -> DownloadClientFunctions {
    DownloadClientFunctions {
        add: |request| {
            flatten(
                QbittorrentConfig::from_config()
                    .and_then(|config| handle_download_add(config, request)),
            )
        },
        list_queue: || to_plugin_result(list_queue(None)),
        list_history: || {
            to_plugin_result(
                QbittorrentConfig::from_config()
                    .and_then(|config| completed_history_items(&config)),
            )
        },
        list_completed: || {
            to_plugin_result(
                QbittorrentConfig::from_config()
                    .and_then(|config| completed_downloads(&config, None)),
            )
        },
        list_recent_completed: Some(|request| {
            to_plugin_result(
                QbittorrentConfig::from_config()
                    .and_then(|config| completed_downloads(&config, Some(request.limit))),
            )
        }),
        scoped: Some(ScopedDownloadListings {
            list_queue: |request| {
                to_plugin_result(list_queue(Some(&request.scope)).map(scoped_response))
            },
            list_completed: |request| {
                to_plugin_result(scoped_completed_downloads(&request.scope, None))
            },
            list_recent_completed: |request| {
                to_plugin_result(scoped_completed_downloads(
                    &request.scope,
                    Some(request.limit),
                ))
            },
        }),
        control: |request| flatten(handle_download_control(request)),
        mark_imported: |request| to_plugin_result(mark_imported(request)),
        mark_imported_non_destructive: Some(|request| to_plugin_result(mark_imported(request))),
        status: || to_plugin_result(status()),
        test_connection: || to_plugin_result(test_connection()),
    }
}

fn handle_download_client_command(
    command: PluginDownloadClientCommand,
) -> PluginDownloadClientCommandResult {
    bridge_download_client_command(&functions(), command)
}

scryer_plugin_pdk::scryer_download_client_v1_1_component_main!(
    descriptor = build_descriptor,
    handler = handle_download_client_command,
);
